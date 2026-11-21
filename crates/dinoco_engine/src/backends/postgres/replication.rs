//! Logical replication for `dinoco::watch`.
//!
//! A minimal client of PostgreSQL's streaming replication protocol: it opens a
//! `replication=database` connection, creates a temporary slot, streams the
//! `pgoutput` changes of one table's publication in binary format, and reports
//! its progress so the server can recycle WAL. `tokio-postgres` cannot speak
//! the COPY BOTH sub-protocol replication uses, so the connection is driven
//! here on top of `postgres-protocol`.
//!
//! Values arrive in the binary wire format, the one `FromSql` decodes, so a
//! watched row is decoded by exactly the code that decodes query results.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use chrono::{DateTime, NaiveDateTime, Utc};
use futures_util::future::{Either, select};
use postgres_protocol::authentication::md5_hash;
use postgres_protocol::authentication::sasl::{ChannelBinding, SCRAM_SHA_256, ScramSha256};
use postgres_protocol::message::frontend;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_postgres::Config;
use tokio_postgres::config::{ChannelBinding as ChannelBindingMode, Host, SslMode};
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::types::{FromSqlOwned, Kind, Type};

use super::tls::{self, TlsMode};
use crate::{WatchSetupError, WatchedChange, watch_publication_name};

/// How often progress is reported while the stream is idle or a handler
/// runs: well inside the server's default `wal_sender_timeout` (60 seconds).
const FEEDBACK_INTERVAL: Duration = Duration::from_secs(10);
/// Microseconds between the Unix epoch and PostgreSQL's (2000-01-01).
const POSTGRES_EPOCH_MICROS: i64 = 946_684_800_000_000;
/// `pgoutput` sends values in binary only since PostgreSQL 14.
const MINIMUM_SERVER_VERSION: i64 = 140_000;

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// An `ErrorResponse` sent by the server.
#[derive(Debug, Clone)]
pub struct ReplicationServerError {
    code: String,
    message: String,
    detail: Option<String>,
    hint: Option<String>,
}

impl ReplicationServerError {
    /// The SQLSTATE of the error.
    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ReplicationServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} (SQLSTATE {})", self.message, self.code)?;
        if let Some(detail) = &self.detail {
            write!(formatter, "\nDETAIL: {detail}")?;
        }
        if let Some(hint) = &self.hint {
            write!(formatter, "\nHINT: {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ReplicationServerError {}

/// The backend messages the replication client acts on.
enum Backend {
    Authentication(i32, Bytes),
    Error(ReplicationServerError),
    ReadyForQuery,
    DataRow(Bytes),
    CopyBoth,
    CopyData(Bytes),
    CopyDone,
    Other,
}

struct Connection {
    io: Box<dyn Io>,
    read: BytesMut,
    write: BytesMut,
}

impl Connection {
    fn new(io: Box<dyn Io>) -> Self {
        Self { io, read: BytesMut::with_capacity(8192), write: BytesMut::with_capacity(256) }
    }

    async fn flush(&mut self) -> anyhow::Result<()> {
        self.io.write_all(&self.write).await?;
        self.io.flush().await?;
        self.write.clear();
        Ok(())
    }

    /// The next message. Cancel safe: a read either appends to the buffer or
    /// does nothing, and messages are only taken out of it whole.
    async fn message(&mut self) -> anyhow::Result<Backend> {
        loop {
            if let Some(message) = parse_message(&mut self.read)? {
                return Ok(message);
            }
            if self.read.capacity() - self.read.len() < 4096 {
                self.read.reserve(8192);
            }
            if self.io.read_buf(&mut self.read).await? == 0 {
                bail!("the PostgreSQL server closed the replication connection");
            }
        }
    }

    /// Runs `sql` with the simple query protocol and returns its rows as
    /// text. Logical replication connections accept plain SQL as well as
    /// replication commands.
    async fn simple_query(&mut self, sql: &str) -> anyhow::Result<Vec<Vec<Option<String>>>> {
        frontend::query(sql, &mut self.write)?;
        self.flush().await?;

        let mut rows = Vec::new();
        let mut error = None;
        loop {
            match self.message().await? {
                Backend::DataRow(body) => rows.push(parse_data_row(body)?),
                Backend::Error(server) => error = Some(server),
                Backend::ReadyForQuery => {
                    return match error {
                        Some(error) => Err(error.into()),
                        None => Ok(rows),
                    };
                }
                Backend::CopyBoth | Backend::CopyData(_) => bail!("unexpected replication data for `{sql}`"),
                _ => {}
            }
        }
    }

    /// Sends `START_REPLICATION` and waits for the server to start streaming.
    async fn start_replication(&mut self, command: &str) -> anyhow::Result<()> {
        frontend::query(command, &mut self.write)?;
        self.flush().await?;

        let mut error = None;
        loop {
            match self.message().await? {
                Backend::CopyBoth => return Ok(()),
                Backend::Error(server) => error = Some(server),
                Backend::ReadyForQuery => {
                    return Err(match error {
                        Some(error) => error.into(),
                        None => anyhow!("the server did not start streaming changes"),
                    });
                }
                _ => {}
            }
        }
    }
}

fn parse_message(buf: &mut BytesMut) -> anyhow::Result<Option<Backend>> {
    if buf.len() < 5 {
        return Ok(None);
    }
    let tag = buf[0];
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if len < 4 {
        bail!("invalid message length {len} from the PostgreSQL server");
    }
    if buf.len() < len + 1 {
        buf.reserve(len + 1 - buf.len());
        return Ok(None);
    }

    let mut body = buf.split_to(len + 1).freeze();
    body.advance(5);
    Ok(Some(match tag {
        b'R' => {
            let kind = take_i32(&mut body)?;
            Backend::Authentication(kind, body)
        }
        b'E' => Backend::Error(parse_error(body)?),
        b'Z' => Backend::ReadyForQuery,
        b'D' => Backend::DataRow(body),
        b'W' => Backend::CopyBoth,
        b'd' => Backend::CopyData(body),
        b'c' => Backend::CopyDone,
        _ => Backend::Other,
    }))
}

fn parse_error(mut body: Bytes) -> anyhow::Result<ReplicationServerError> {
    let mut error = ReplicationServerError { code: String::new(), message: String::new(), detail: None, hint: None };
    loop {
        let field = take_u8(&mut body)?;
        if field == 0 {
            return Ok(error);
        }
        let value = take_cstring(&mut body)?;
        match field {
            b'C' => error.code = value,
            b'M' => error.message = value,
            b'D' => error.detail = Some(value),
            b'H' => error.hint = Some(value),
            _ => {}
        }
    }
}

fn parse_data_row(mut body: Bytes) -> anyhow::Result<Vec<Option<String>>> {
    let count = take_i16(&mut body)?.max(0) as usize;
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        let len = take_i32(&mut body)?;
        if len < 0 {
            values.push(None);
            continue;
        }
        let bytes = take_bytes(&mut body, len as usize)?;
        values.push(Some(String::from_utf8(bytes.to_vec()).context("non UTF-8 text from the server")?));
    }
    Ok(values)
}

fn need(buf: &Bytes, len: usize) -> anyhow::Result<()> {
    if buf.remaining() < len {
        bail!("truncated message from the PostgreSQL server");
    }
    Ok(())
}

fn take_u8(buf: &mut Bytes) -> anyhow::Result<u8> {
    need(buf, 1)?;
    Ok(buf.get_u8())
}

fn take_i16(buf: &mut Bytes) -> anyhow::Result<i16> {
    need(buf, 2)?;
    Ok(buf.get_i16())
}

fn take_i32(buf: &mut Bytes) -> anyhow::Result<i32> {
    need(buf, 4)?;
    Ok(buf.get_i32())
}

fn take_u32(buf: &mut Bytes) -> anyhow::Result<u32> {
    need(buf, 4)?;
    Ok(buf.get_u32())
}

fn take_u64(buf: &mut Bytes) -> anyhow::Result<u64> {
    need(buf, 8)?;
    Ok(buf.get_u64())
}

fn take_bytes(buf: &mut Bytes, len: usize) -> anyhow::Result<Bytes> {
    need(buf, len)?;
    Ok(buf.split_to(len))
}

fn take_cstring(buf: &mut Bytes) -> anyhow::Result<String> {
    let end = buf.iter().position(|&byte| byte == 0).context("unterminated string from the PostgreSQL server")?;
    let value = String::from_utf8(buf.split_to(end).to_vec()).context("non UTF-8 text from the server")?;
    buf.advance(1);
    Ok(value)
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// A unique name for this stream's temporary slot.
fn temporary_slot_name() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos());
    hasher.write_u32(std::process::id());
    format!("dinoco_watch_{:016x}", hasher.finish())
}

async fn connect(config: &Config, mode: TlsMode) -> anyhow::Result<Connection> {
    let hosts = config.get_hosts();
    if hosts.is_empty() {
        bail!("the replication URL has no host");
    }
    let ports = config.get_ports();

    let mut last_error = None;
    for (index, host) in hosts.iter().enumerate() {
        let port = ports.get(index).or_else(|| ports.first()).copied().unwrap_or(5432);
        match connect_host(config, mode, host, port).await {
            Ok(connection) => return Ok(connection),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("at least one host was tried"))
}

async fn connect_host(config: &Config, mode: TlsMode, host: &Host, port: u16) -> anyhow::Result<Connection> {
    let io: Box<dyn Io> = match host {
        Host::Tcp(name) => {
            let connecting = tokio::net::TcpStream::connect((name.as_str(), port));
            let stream = match config.get_connect_timeout() {
                Some(timeout) => tokio::time::timeout(*timeout, connecting)
                    .await
                    .with_context(|| format!("timed out connecting to {name}:{port}"))??,
                None => connecting.await.with_context(|| format!("failed to connect to {name}:{port}"))?,
            };
            stream.set_nodelay(true)?;
            negotiate_tls(stream, mode, config.get_ssl_mode(), name).await?
        }
        #[cfg(unix)]
        Host::Unix(path) => {
            let socket = path.join(format!(".s.PGSQL.{port}"));
            Box::new(
                tokio::net::UnixStream::connect(&socket)
                    .await
                    .with_context(|| format!("failed to connect to {}", socket.display()))?,
            )
        }
    };
    Ok(Connection::new(io))
}

/// Upgrades `stream` to TLS the way libpq does for `sslmode`: `prefer` stays
/// in plaintext when the server has no TLS, `require` and the `verify-*`
/// modes fail.
async fn negotiate_tls(
    mut stream: tokio::net::TcpStream,
    mode: TlsMode,
    ssl_mode: SslMode,
    host: &str,
) -> anyhow::Result<Box<dyn Io>> {
    let Some(mut connector) = tls::connector(mode)? else {
        return Ok(Box::new(stream));
    };

    let mut request = BytesMut::with_capacity(8);
    frontend::ssl_request(&mut request);
    stream.write_all(&request).await?;
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer).await?;
    if answer[0] != b'S' {
        if ssl_mode == SslMode::Prefer {
            return Ok(Box::new(stream));
        }
        bail!("the PostgreSQL server does not accept TLS connections, but the replication URL requires TLS");
    }

    let tls = MakeTlsConnect::<tokio::net::TcpStream>::make_tls_connect(&mut connector, host)
        .map_err(|error| anyhow!("failed to configure TLS for {host}: {error}"))?;
    let stream = tls.connect(stream).await.with_context(|| format!("TLS handshake with {host} failed"))?;
    Ok(Box::new(stream))
}

/// The startup packet and authentication of a logical replication
/// connection.
async fn startup(connection: &mut Connection, config: &Config) -> anyhow::Result<()> {
    let user = config.get_user().context("the replication URL has no user")?;
    let database = config.get_dbname().unwrap_or(user);
    let application_name = config.get_application_name().unwrap_or("dinoco_watch");
    if config.get_channel_binding() == ChannelBindingMode::Require {
        bail!("channel_binding=require is not supported by watch connections; remove it from the replication URL");
    }

    let mut parameters = vec![
        ("user", user),
        ("database", database),
        ("replication", "database"),
        ("application_name", application_name),
        ("client_encoding", "UTF8"),
    ];
    if let Some(options) = config.get_options() {
        parameters.push(("options", options));
    }
    frontend::startup_message(parameters, &mut connection.write)?;
    connection.flush().await?;

    let password = || config.get_password().context("the server asked for a password the replication URL lacks");
    let mut scram: Option<ScramSha256> = None;
    loop {
        match connection.message().await? {
            Backend::Authentication(0, _) => {}
            Backend::Authentication(3, _) => {
                frontend::password_message(password()?, &mut connection.write)?;
                connection.flush().await?;
            }
            Backend::Authentication(5, body) => {
                let salt: [u8; 4] =
                    body.get(..4).and_then(|salt| salt.try_into().ok()).context("malformed MD5 salt")?;
                let hash = md5_hash(user.as_bytes(), password()?, salt);
                frontend::password_message(hash.as_bytes(), &mut connection.write)?;
                connection.flush().await?;
            }
            Backend::Authentication(10, body) => {
                if !body.split(|&byte| byte == 0).any(|mechanism| mechanism == SCRAM_SHA_256.as_bytes()) {
                    bail!("the PostgreSQL server offers no SASL mechanism Dinoco supports");
                }
                // Channel binding is not implemented: `n` tells the server
                // the client does not support it, which a server offering
                // SCRAM-SHA-256-PLUS accepts.
                let state = ScramSha256::new(password()?, ChannelBinding::unsupported());
                frontend::sasl_initial_response(SCRAM_SHA_256, state.message(), &mut connection.write)?;
                connection.flush().await?;
                scram = Some(state);
            }
            Backend::Authentication(11, body) => {
                let state = scram.as_mut().context("unexpected SASL continuation")?;
                state.update(&body)?;
                frontend::sasl_response(state.message(), &mut connection.write)?;
                connection.flush().await?;
            }
            Backend::Authentication(12, body) => {
                scram.as_mut().context("unexpected SASL completion")?.finish(&body)?;
            }
            Backend::Authentication(kind, _) => bail!("unsupported PostgreSQL authentication method ({kind})"),
            Backend::Error(error) => return Err(error.into()),
            Backend::ReadyForQuery => return Ok(()),
            _ => {}
        }
    }
}

/// Fails with a [`WatchSetupError`] unless the server and `table` can be
/// streamed: logical WAL, PostgreSQL 14+, the table's publication, and full
/// rows logged for updates and deletes.
async fn check_server(connection: &mut Connection, table: &str, publication: &str) -> anyhow::Result<()> {
    let table_literal = quote_literal(table);
    let sql = format!(
        "SELECT current_setting('wal_level'), current_setting('server_version_num'), \
         (SELECT c.relreplident FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
          WHERE n.nspname = 'public' AND c.relname = {table_literal} AND c.relkind IN ('r', 'p')), \
         EXISTS (SELECT 1 FROM pg_catalog.pg_publication_tables WHERE pubname = {} AND schemaname = 'public' \
          AND tablename = {table_literal})",
        quote_literal(publication)
    );
    let rows = connection.simple_query(&sql).await?;
    let row = rows.into_iter().next().context("the server returned no settings")?;
    let value = |index: usize| row.get(index).cloned().flatten();

    let wal_level = value(0).unwrap_or_default();
    if wal_level != "logical" {
        return Err(WatchSetupError(format!(
            "PostgreSQL must run with wal_level = logical to stream changes (it is `{wal_level}`): run \
             ALTER SYSTEM SET wal_level = logical and restart the server"
        ))
        .into());
    }
    let version = value(1).and_then(|version| version.parse::<i64>().ok()).unwrap_or_default();
    if version < MINIMUM_SERVER_VERSION {
        return Err(WatchSetupError(format!(
            "watching changes requires PostgreSQL 14 or newer (server_version_num is {version})"
        ))
        .into());
    }
    let Some(identity) = value(2) else {
        return Err(WatchSetupError(format!(
            "table `{table}` does not exist in the `public` schema, or the replication user cannot see it; run \
             `dinoco migrate run`"
        ))
        .into());
    };
    if value(3).as_deref() != Some("t") {
        return Err(WatchSetupError(format!(
            "table `{table}` is not published for watching (publication `{publication}`): declare \
             @@with_watch_changes on its model and run `dinoco migrate generate` or `dinoco migrate run`"
        ))
        .into());
    }
    if identity != "f" {
        return Err(WatchSetupError(format!(
            "table `{table}` does not log full rows (REPLICA IDENTITY FULL), so updates and deletes would arrive \
             without their previous values; run `dinoco migrate run` to set it up"
        ))
        .into());
    }
    Ok(())
}

/// A column of a streamed table, as the last `Relation` message described it.
#[derive(Debug)]
struct WatchColumn {
    name: String,
    ty: Type,
}

#[derive(Debug)]
struct WatchRelation {
    name: String,
    columns: Vec<WatchColumn>,
}

#[derive(Debug, Clone)]
enum WatchValue {
    Null,
    /// A TOASTed value the update did not change; filled from the old row.
    Unchanged,
    Binary(Bytes),
    Text(Bytes),
}

/// A row of the logical replication stream, decoded into a model by the code
/// `#[derive(Entity)]` generates for `#[dinoco(watch_changes)]` models.
#[derive(Debug, Clone)]
pub struct PostgresWatchRow {
    relation: Arc<WatchRelation>,
    values: Vec<WatchValue>,
}

impl PostgresWatchRow {
    /// Index of the `name` column, expected at `index`.
    #[doc(hidden)]
    #[inline]
    pub fn column(&self, index: usize, name: &str) -> Option<usize> {
        let columns = &self.relation.columns;
        if columns.get(index).is_some_and(|column| column.name == name) {
            return Some(index);
        }
        columns
            .iter()
            .position(|column| column.name == name)
            .or_else(|| columns.iter().position(|column| column.name.eq_ignore_ascii_case(name)))
    }

    /// The value at `index`, decoded like `Row::try_get` decodes a column.
    #[doc(hidden)]
    pub fn get<T: FromSqlOwned>(&self, index: usize) -> Option<T> {
        let ty = &self.relation.columns.get(index)?.ty;
        if !T::accepts(ty) {
            return None;
        }
        T::from_sql_nullable(ty, self.raw(index)?).ok()
    }

    /// A `DateTime<Utc>` from a `TIMESTAMPTZ` column, or from a `TIMESTAMP`
    /// column holding a UTC wall clock value.
    #[doc(hidden)]
    pub fn datetime_at(&self, index: usize) -> Option<DateTime<Utc>> {
        if self.relation.columns.get(index)?.ty == Type::TIMESTAMPTZ {
            self.get::<DateTime<Utc>>(index)
        } else {
            self.get::<NaiveDateTime>(index).map(|value| value.and_utc())
        }
    }

    /// [`datetime_at`](Self::datetime_at) for a nullable column.
    #[doc(hidden)]
    pub fn optional_datetime_at(&self, index: usize) -> Option<Option<DateTime<Utc>>> {
        if self.relation.columns.get(index)?.ty == Type::TIMESTAMPTZ {
            self.get::<Option<DateTime<Utc>>>(index)
        } else {
            self.get::<Option<NaiveDateTime>>(index).map(|value| value.map(|value| value.and_utc()))
        }
    }

    /// The raw value at `index`: `Some(None)` for NULL, `None` when it cannot
    /// be decoded (an unchanged TOAST value that was never filled in, or a
    /// text value of a type whose binary format differs).
    fn raw(&self, index: usize) -> Option<Option<&[u8]>> {
        match self.values.get(index)? {
            WatchValue::Null => Some(None),
            WatchValue::Binary(bytes) => Some(Some(bytes)),
            WatchValue::Text(bytes) if is_text_type(&self.relation.columns[index].ty) => Some(Some(bytes)),
            WatchValue::Text(_) | WatchValue::Unchanged => None,
        }
    }

    /// Fills the TOASTed values an update left unchanged from the row before it.
    fn fill_unchanged(&mut self, before: &Self) {
        for (index, value) in self.values.iter_mut().enumerate() {
            if matches!(value, WatchValue::Unchanged)
                && let Some(previous) = before.values.get(index)
            {
                *value = previous.clone();
            }
        }
    }
}

/// Types whose text and binary formats are the same bytes.
fn is_text_type(ty: &Type) -> bool {
    matches!(ty.kind(), Kind::Enum(_)) || [Type::TEXT, Type::VARCHAR, Type::BPCHAR, Type::NAME].contains(ty)
}

/// The type of a column whose OID PostgreSQL does not build in: Dinoco only
/// creates enums and arrays of enums, so that is what they are taken for.
fn custom_type(oid: u32, namespace: String, name: String) -> Type {
    match name.strip_prefix('_') {
        Some(element) => {
            let element = Type::new(element.to_owned(), 0, Kind::Enum(Vec::new()), namespace.clone());
            Type::new(name, oid, Kind::Array(element), namespace)
        }
        None => Type::new(name, oid, Kind::Enum(Vec::new()), namespace),
    }
}

/// The changes of one table, streamed from a temporary logical replication
/// slot. Dropping it closes the connection, and the server drops the slot.
pub struct PostgresChangeStream {
    connection: Connection,
    table: String,
    relations: HashMap<u32, Arc<WatchRelation>>,
    types: HashMap<u32, Type>,
    in_transaction: bool,
    /// The WAL position reported as processed. It only moves past a
    /// transaction once every change of it was handed out and the next one
    /// was asked for, so a failed handler never confirms its change.
    confirmed: u64,
    last_feedback: Instant,
}

impl PostgresChangeStream {
    /// Connects to `url` in replication mode, checks that `table` can be
    /// streamed and starts streaming its changes from now on.
    pub async fn connect(url: &str, table: &str) -> anyhow::Result<Self> {
        let (config, mode) = tls::parse_url(url)?;
        let mut connection = connect(&config, mode).await?;
        startup(&mut connection, &config).await?;

        let publication = watch_publication_name(table);
        check_server(&mut connection, table, &publication).await?;

        let slot = quote_identifier(&temporary_slot_name());
        connection
            .simple_query(&format!("CREATE_REPLICATION_SLOT {slot} TEMPORARY LOGICAL pgoutput NOEXPORT_SNAPSHOT"))
            .await
            .context("failed to create the replication slot")?;
        connection
            .start_replication(&format!(
                "START_REPLICATION SLOT {slot} LOGICAL 0/0 (proto_version '1', publication_names {}, binary 'true')",
                quote_literal(&quote_identifier(&publication))
            ))
            .await
            .context("failed to start streaming changes")?;

        Ok(Self {
            connection,
            table: table.to_owned(),
            relations: HashMap::new(),
            types: HashMap::new(),
            in_transaction: false,
            confirmed: 0,
            last_feedback: Instant::now(),
        })
    }

    /// The next change of the table. Calling it again means the previous
    /// change was handled: once a transaction's last change was handled, its
    /// WAL is confirmed to the server.
    pub async fn next(&mut self) -> anyhow::Result<WatchedChange<PostgresWatchRow>> {
        loop {
            if self.last_feedback.elapsed() >= FEEDBACK_INTERVAL {
                self.send_feedback().await?;
            }
            let message = match tokio::time::timeout(FEEDBACK_INTERVAL, self.connection.message()).await {
                Ok(message) => message?,
                Err(_) => continue,
            };

            match message {
                Backend::CopyData(mut data) => match take_u8(&mut data)? {
                    b'w' => {
                        // Start and end of the WAL data, and the server clock.
                        take_bytes(&mut data, 24)?;
                        if let Some(change) = self.decode(data)? {
                            return Ok(change);
                        }
                    }
                    b'k' => {
                        let end = take_u64(&mut data)?;
                        take_bytes(&mut data, 8)?;
                        let reply_requested = take_u8(&mut data)? == 1;
                        // Everything before `end` was sent, so between
                        // transactions the WAL up to it can be recycled
                        // even when none of it touched this table.
                        if !self.in_transaction {
                            self.confirmed = self.confirmed.max(end);
                        }
                        if reply_requested {
                            self.send_feedback().await?;
                        }
                    }
                    _ => {}
                },
                Backend::CopyDone => bail!("the PostgreSQL server ended the replication stream"),
                Backend::Error(error) => return Err(error.into()),
                _ => {}
            }
        }
    }

    /// Awaits `future` (a handler) while keeping the connection alive with
    /// progress reports, so a slow handler does not hit `wal_sender_timeout`.
    pub async fn drive<F: Future>(&mut self, future: F) -> anyhow::Result<F::Output> {
        let mut future = std::pin::pin!(future);
        loop {
            let wait = FEEDBACK_INTERVAL.saturating_sub(self.last_feedback.elapsed());
            let sleep = std::pin::pin!(tokio::time::sleep(wait));
            match select(future.as_mut(), sleep).await {
                Either::Left((output, _)) => return Ok(output),
                Either::Right(_) => self.send_feedback().await?,
            }
        }
    }

    /// Reports the confirmed position as written, flushed and applied.
    async fn send_feedback(&mut self) -> anyhow::Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_micros() as i64;
        let mut update = BytesMut::with_capacity(34);
        update.put_u8(b'r');
        update.put_u64(self.confirmed);
        update.put_u64(self.confirmed);
        update.put_u64(self.confirmed);
        update.put_i64(now - POSTGRES_EPOCH_MICROS);
        update.put_u8(0);
        frontend::CopyData::new(update.freeze())?.write(&mut self.connection.write);
        self.connection.flush().await?;
        self.last_feedback = Instant::now();
        Ok(())
    }

    /// Decodes one `pgoutput` message, returning the row change it carries.
    fn decode(&mut self, mut data: Bytes) -> anyhow::Result<Option<WatchedChange<PostgresWatchRow>>> {
        match take_u8(&mut data)? {
            b'B' => self.in_transaction = true,
            b'C' => {
                // Flags and commit position, then the end of the commit.
                take_bytes(&mut data, 9)?;
                let end = take_u64(&mut data)?;
                self.in_transaction = false;
                self.confirmed = self.confirmed.max(end);
            }
            b'Y' => {
                let oid = take_u32(&mut data)?;
                let namespace = take_cstring(&mut data)?;
                let name = take_cstring(&mut data)?;
                self.types.insert(oid, custom_type(oid, namespace, name));
            }
            b'R' => {
                let id = take_u32(&mut data)?;
                let _namespace = take_cstring(&mut data)?;
                let name = take_cstring(&mut data)?;
                let _replica_identity = take_u8(&mut data)?;
                let count = take_i16(&mut data)?.max(0) as usize;
                let mut columns = Vec::with_capacity(count);
                for _ in 0..count {
                    let _flags = take_u8(&mut data)?;
                    let name = take_cstring(&mut data)?;
                    let oid = take_u32(&mut data)?;
                    let _type_modifier = take_i32(&mut data)?;
                    let ty = Type::from_oid(oid)
                        .or_else(|| self.types.get(&oid).cloned())
                        .unwrap_or_else(|| Type::new(oid.to_string(), oid, Kind::Pseudo, "pg_catalog".to_owned()));
                    columns.push(WatchColumn { name, ty });
                }
                self.relations.insert(id, Arc::new(WatchRelation { name, columns }));
            }
            b'I' => {
                let Some(relation) = self.relation(take_u32(&mut data)?)? else { return Ok(None) };
                expect_tag(&mut data, b'N')?;
                return Ok(Some(WatchedChange::Insert(tuple(&mut data, &relation)?)));
            }
            b'U' => {
                let Some(relation) = self.relation(take_u32(&mut data)?)? else { return Ok(None) };
                let mut tag = take_u8(&mut data)?;
                let before = match tag {
                    b'O' => {
                        let before = tuple(&mut data, &relation)?;
                        tag = take_u8(&mut data)?;
                        before
                    }
                    _ => return Err(self.partial_rows()),
                };
                if tag != b'N' {
                    bail!("malformed update message from the PostgreSQL server");
                }
                let mut after = tuple(&mut data, &relation)?;
                after.fill_unchanged(&before);
                return Ok(Some(WatchedChange::Update { before, after }));
            }
            b'D' => {
                let Some(relation) = self.relation(take_u32(&mut data)?)? else { return Ok(None) };
                if take_u8(&mut data)? != b'O' {
                    return Err(self.partial_rows());
                }
                return Ok(Some(WatchedChange::Delete(tuple(&mut data, &relation)?)));
            }
            // Origin, truncate (not published) and logical messages.
            _ => {}
        }
        Ok(None)
    }

    /// The relation `id`, or `None` when it is not the watched table.
    fn relation(&self, id: u32) -> anyhow::Result<Option<Arc<WatchRelation>>> {
        let relation = self.relations.get(&id).context("change for a relation the server never described")?;
        Ok((relation.name == self.table).then(|| Arc::clone(relation)))
    }

    fn partial_rows(&self) -> anyhow::Error {
        WatchSetupError(format!(
            "table `{}` stopped logging full rows (REPLICA IDENTITY FULL); run `dinoco migrate run` to set it up again",
            self.table
        ))
        .into()
    }
}

fn expect_tag(data: &mut Bytes, expected: u8) -> anyhow::Result<()> {
    if take_u8(data)? != expected {
        bail!("malformed change message from the PostgreSQL server");
    }
    Ok(())
}

fn tuple(data: &mut Bytes, relation: &Arc<WatchRelation>) -> anyhow::Result<PostgresWatchRow> {
    let count = take_i16(data)?.max(0) as usize;
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        values.push(match take_u8(data)? {
            b'n' => WatchValue::Null,
            b'u' => WatchValue::Unchanged,
            kind @ (b'b' | b't') => {
                let len = usize::try_from(take_i32(data)?).context("negative value length")?;
                let bytes = take_bytes(data, len)?;
                if kind == b'b' { WatchValue::Binary(bytes) } else { WatchValue::Text(bytes) }
            }
            other => bail!("unknown value kind `{}` from the PostgreSQL server", other as char),
        });
    }
    Ok(PostgresWatchRow { relation: Arc::clone(relation), values })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relation(columns: &[(&str, Type)]) -> Arc<WatchRelation> {
        Arc::new(WatchRelation {
            name: "accounts".to_owned(),
            columns: columns
                .iter()
                .map(|(name, ty)| WatchColumn { name: (*name).to_owned(), ty: ty.clone() })
                .collect(),
        })
    }

    #[test]
    fn decodes_binary_values_like_query_rows() {
        let relation = relation(&[("id", Type::INT8), ("name", Type::TEXT), ("active", Type::BOOL)]);
        let mut data = BytesMut::new();
        data.put_i16(3);
        data.put_u8(b'b');
        data.put_i32(8);
        data.put_i64(42);
        data.put_u8(b'b');
        data.put_i32(3);
        data.put_slice(b"Ana");
        data.put_u8(b'n');
        let row = tuple(&mut data.freeze(), &relation).unwrap();

        assert_eq!(row.get::<i64>(row.column(0, "id").unwrap()), Some(42));
        assert_eq!(row.get::<String>(row.column(1, "name").unwrap()), Some("Ana".to_owned()));
        assert_eq!(row.get::<Option<bool>>(2), Some(None));
        // A NULL does not decode into a required field, and a value never
        // decodes into a type its column does not accept.
        assert_eq!(row.get::<bool>(2), None);
        assert_eq!(row.get::<String>(0), None);
        assert_eq!(row.column(9, "name"), Some(1));
        assert_eq!(row.column(0, "missing"), None);
    }

    #[test]
    fn fills_unchanged_values_from_the_previous_row() {
        let relation = relation(&[("id", Type::INT8), ("bio", Type::TEXT)]);
        let before = PostgresWatchRow {
            relation: Arc::clone(&relation),
            values: vec![
                WatchValue::Binary(Bytes::copy_from_slice(&1i64.to_be_bytes())),
                WatchValue::Text("old".into()),
            ],
        };
        let mut after = PostgresWatchRow {
            relation,
            values: vec![WatchValue::Binary(Bytes::copy_from_slice(&2i64.to_be_bytes())), WatchValue::Unchanged],
        };
        assert_eq!(after.get::<String>(1), None);
        after.fill_unchanged(&before);
        assert_eq!(after.get::<i64>(0), Some(2));
        assert_eq!(after.get::<String>(1), Some("old".to_owned()));
    }

    #[test]
    fn decodes_timestamps_of_both_column_types() {
        let relation = relation(&[("at", Type::TIMESTAMP), ("zoned", Type::TIMESTAMPTZ)]);
        // One second after PostgreSQL's epoch, in microseconds.
        let micros = 1_000_000i64.to_be_bytes();
        let row = PostgresWatchRow {
            relation,
            values: vec![WatchValue::Binary(Bytes::copy_from_slice(&micros)), WatchValue::Null],
        };
        let expected = DateTime::parse_from_rfc3339("2000-01-01T00:00:01Z").unwrap().with_timezone(&Utc);
        assert_eq!(row.datetime_at(0), Some(expected));
        assert_eq!(row.optional_datetime_at(1), Some(None));
        assert_eq!(row.datetime_at(1), None);
    }

    #[test]
    fn custom_types_are_enums_and_enum_arrays() {
        let status = custom_type(16_400, "public".to_owned(), "Status".to_owned());
        assert!(matches!(status.kind(), Kind::Enum(_)));
        let list = custom_type(16_401, "public".to_owned(), "_Status".to_owned());
        match list.kind() {
            Kind::Array(element) => {
                assert_eq!(element.name(), "Status");
                assert!(matches!(element.kind(), Kind::Enum(_)));
            }
            kind => panic!("expected an array, got {kind:?}"),
        }
    }

    #[test]
    fn parses_server_errors() {
        let mut body = BytesMut::new();
        for (field, value) in
            [(b'S', "ERROR"), (b'C', "55000"), (b'M', "logical decoding requires wal_level >= logical")]
        {
            body.put_u8(field);
            body.put_slice(value.as_bytes());
            body.put_u8(0);
        }
        body.put_u8(0);
        let error = parse_error(body.freeze()).unwrap();
        assert_eq!(error.code(), "55000");
        assert_eq!(error.to_string(), "logical decoding requires wal_level >= logical (SQLSTATE 55000)");
    }

    #[test]
    fn frames_messages_split_across_reads() {
        let mut buf = BytesMut::new();
        buf.put_u8(b'd');
        buf.put_u32(4 + 3);
        buf.put_slice(b"ab");
        assert!(parse_message(&mut buf).unwrap().is_none());
        buf.put_u8(b'c');
        buf.put_u8(b'Z');
        buf.put_u32(5);
        buf.put_u8(b'I');
        match parse_message(&mut buf).unwrap() {
            Some(Backend::CopyData(data)) => assert_eq!(&data[..], b"abc"),
            _ => panic!("expected copy data"),
        }
        assert!(matches!(parse_message(&mut buf).unwrap(), Some(Backend::ReadyForQuery)));
        assert!(buf.is_empty());
    }
}
