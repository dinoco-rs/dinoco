//! Binlog streaming for `dinoco::watch` on MySQL.
//!
//! The connection registers as a replica and reads the row events of one
//! table from the current binlog position on. Each row is turned into the
//! `Row` a query of the table would have returned (column names, values in
//! the same form), so it is decoded by the model's own `from_mysql_row_owned`.

use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, Datelike, Timelike};
use futures_util::StreamExt;
use mysql_async::binlog::events::{EventData, RowsEventData};
use mysql_async::binlog::row::BinlogRow;
use mysql_async::prelude::Queryable;
use mysql_async::{BinlogStream, BinlogStreamRequest, Conn, Opts, Row, Value};
use mysql_common::constants::ColumnType;
use mysql_common::packets::Column;

use crate::{WatchSetupError, WatchedChange};

/// How a column's binlog value differs from what a query returns.
#[derive(Debug, Clone, PartialEq)]
enum ColumnKind {
    Plain,
    /// `TIMESTAMP`: the binlog holds Unix seconds, queries return the wall
    /// clock of the session time zone.
    Timestamp,
    /// `ENUM`: the binlog holds the 1-based index of the value.
    Enum(Vec<String>),
}

/// The columns of the watched table, in order.
#[derive(Debug)]
struct Layout {
    columns: Arc<[Column]>,
    kinds: Vec<ColumnKind>,
}

impl Layout {
    async fn load(conn: &mut Conn, database: &str, table: &str) -> anyhow::Result<Self> {
        let rows: Vec<(String, String, String)> = conn
            .exec(
                "SELECT COLUMN_NAME, DATA_TYPE, COLUMN_TYPE FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
                (database, table),
            )
            .await?;
        if rows.is_empty() {
            return Err(WatchSetupError(format!(
                "table `{table}` does not exist in `{database}`, or the replication user cannot read it; run \
                 `dinoco migrate run`, which grants it SELECT on every watched table"
            ))
            .into());
        }

        let mut columns = Vec::with_capacity(rows.len());
        let mut kinds = Vec::with_capacity(rows.len());
        for (name, data_type, column_type) in rows {
            columns.push(Column::new(ColumnType::MYSQL_TYPE_VAR_STRING).with_name(name.as_bytes()));
            kinds.push(match data_type.to_ascii_lowercase().as_str() {
                "timestamp" => ColumnKind::Timestamp,
                "enum" => ColumnKind::Enum(parse_enum_values(&column_type)),
                _ => ColumnKind::Plain,
            });
        }
        Ok(Self { columns: columns.into(), kinds })
    }

    /// The query row of a binlog row.
    fn row(&self, mut row: BinlogRow, offset: i64) -> anyhow::Result<Row> {
        if row.len() != self.kinds.len() {
            bail!("the binlog row has {} columns, the table {}", row.len(), self.kinds.len());
        }
        let mut values = Vec::with_capacity(self.kinds.len());
        for (index, kind) in self.kinds.iter().enumerate() {
            let value = row.take(index).ok_or_else(|| {
                anyhow::Error::new(WatchSetupError(
                    "the binlog row lacks columns; MySQL must run with binlog_row_image = FULL".to_owned(),
                ))
            })?;
            let value = Value::try_from(value).map_err(|error| anyhow!("unreadable binlog value: {error}"))?;
            values.push(convert(kind, value, offset)?);
        }
        Ok(mysql_common::row::new_row(values, Arc::clone(&self.columns)))
    }
}

fn convert(kind: &ColumnKind, value: Value, offset: i64) -> anyhow::Result<Value> {
    Ok(match (kind, value) {
        (ColumnKind::Timestamp, Value::Bytes(text)) => {
            let text = std::str::from_utf8(&text).context("malformed binlog TIMESTAMP")?;
            let (seconds, micros) = match text.split_once('.') {
                Some((seconds, micros)) => (seconds, micros.parse::<u32>().context("malformed binlog TIMESTAMP")?),
                None => (text, 0),
            };
            timestamp(seconds.parse::<i64>().context("malformed binlog TIMESTAMP")?, micros, offset)?
        }
        (ColumnKind::Timestamp, Value::Int(seconds)) => timestamp(seconds, 0, offset)?,
        (ColumnKind::Enum(values), Value::Int(index)) => {
            let value = match usize::try_from(index).ok().and_then(|index| index.checked_sub(1)) {
                Some(index) => values.get(index).context("binlog ENUM index out of range")?.as_bytes().to_vec(),
                // 0 is the empty string MySQL stores for invalid values.
                None => Vec::new(),
            };
            Value::Bytes(value)
        }
        (_, value) => value,
    })
}

/// The wall clock a query in the session time zone returns for `seconds`
/// since the Unix epoch; `offset` is that zone's distance from UTC.
fn timestamp(seconds: i64, micros: u32, offset: i64) -> anyhow::Result<Value> {
    // The zero TIMESTAMP reads back as the zero date.
    if seconds == 0 && micros == 0 {
        return Ok(Value::Date(0, 0, 0, 0, 0, 0, 0));
    }
    let instant = DateTime::from_timestamp(seconds + offset, micros * 1_000)
        .context("binlog TIMESTAMP out of range")?
        .naive_utc();
    Ok(Value::Date(
        u16::try_from(instant.year()).context("binlog TIMESTAMP out of range")?,
        instant.month() as u8,
        instant.day() as u8,
        instant.hour() as u8,
        instant.minute() as u8,
        instant.second() as u8,
        instant.nanosecond() / 1_000,
    ))
}

/// The values of an `enum('a','b')` column type, unquoted.
fn parse_enum_values(column_type: &str) -> Vec<String> {
    let Some(inner) =
        column_type.find('(').and_then(|start| column_type.rfind(')').map(|end| &column_type[start + 1..end]))
    else {
        return Vec::new();
    };

    let mut values = Vec::new();
    let mut chars = inner.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\'' {
            continue;
        }
        let mut value = String::new();
        while let Some(character) = chars.next() {
            match character {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    value.push('\'');
                }
                '\'' => break,
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        value.push(escaped);
                    }
                }
                character => value.push(character),
            }
        }
        values.push(value);
    }
    values
}

/// A server id no other replica uses: MySQL disconnects the older of two
/// replicas registered with the same id.
fn replica_server_id() -> u32 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos());
    hasher.write_u32(std::process::id());
    // The upper half of the range, away from the small ids servers use.
    (hasher.finish() as u32) | 0x8000_0000
}

/// The current end of the binary log: `SHOW BINARY LOG STATUS` since MySQL
/// 8.2, `SHOW MASTER STATUS` before (removed in 8.4).
async fn binlog_position(conn: &mut Conn) -> anyhow::Result<(String, u64)> {
    let row: Option<Row> = match conn.query_first("SHOW BINARY LOG STATUS").await {
        Ok(row) => row,
        // 1064: a syntax error, from servers older than 8.2.
        Err(mysql_async::Error::Server(error)) if error.code == 1064 => {
            conn.query_first("SHOW MASTER STATUS").await.context("failed to read the binlog position")?
        }
        Err(error) => return Err(anyhow::Error::new(error).context("failed to read the binlog position")),
    };
    let mut row = row.ok_or_else(|| {
        anyhow::Error::new(WatchSetupError("MySQL has no binary log; enable log_bin to stream changes".to_owned()))
    })?;
    let file = row.take::<String, _>("File").context("the binlog status has no file")?;
    let position = row.take::<u64, _>("Position").context("the binlog status has no position")?;
    Ok((file, position))
}

/// The changes of one table, read from the binlog from the moment the
/// stream connected. Dropping it closes the connection.
pub struct MysqlChangeStream {
    stream: BinlogStream,
    opts: Opts,
    database: String,
    table: String,
    table_id: Option<u64>,
    layout: Layout,
    /// Seconds between the session time zone and UTC.
    offset: i64,
    /// Changes of a rows event that holds more than one row.
    pending: VecDeque<WatchedChange<Row>>,
}

impl MysqlChangeStream {
    /// Connects to `url` as a replica, checks that the server logs full row
    /// images and starts reading the changes of `table` from now on.
    pub async fn connect(url: &str, table: &str) -> anyhow::Result<Self> {
        let opts = Opts::from_url(url).context("Invalid mysql url")?;
        let mut conn = Conn::new(opts.clone()).await?;

        let settings: Option<(i64, String, String, String, Option<String>, i64)> = conn
            .query_first(
                "SELECT @@log_bin, @@binlog_format, @@binlog_row_image, @@binlog_row_value_options, DATABASE(), \
                 TIMESTAMPDIFF(SECOND, UTC_TIMESTAMP(), NOW())",
            )
            .await?;
        let (log_bin, format, image, value_options, database, offset) =
            settings.context("MySQL returned no settings")?;
        if log_bin != 1 {
            return Err(WatchSetupError("MySQL must write a binary log (log_bin) to stream changes".to_owned()).into());
        }
        if !format.eq_ignore_ascii_case("ROW") {
            return Err(WatchSetupError(format!(
                "MySQL must run with binlog_format = ROW to stream changes (it is `{format}`)"
            ))
            .into());
        }
        if !image.eq_ignore_ascii_case("FULL") {
            return Err(WatchSetupError(format!(
                "MySQL must run with binlog_row_image = FULL, so updates and deletes carry every column (it is \
                 `{image}`)"
            ))
            .into());
        }
        if !value_options.is_empty() {
            return Err(WatchSetupError(format!(
                "MySQL must run with an empty binlog_row_value_options, so JSON updates log whole values (it is \
                 `{value_options}`)"
            ))
            .into());
        }
        let database = database.ok_or_else(|| {
            anyhow::Error::new(WatchSetupError("the replication URL must name the database".to_owned()))
        })?;

        let layout = Layout::load(&mut conn, &database, table).await?;
        let (file, position) = binlog_position(&mut conn).await?;
        let request = BinlogStreamRequest::new(replica_server_id()).with_filename(file.as_bytes()).with_pos(position);
        let stream = conn.get_binlog_stream(request).await.context("failed to start reading the binlog")?;

        Ok(Self {
            stream,
            opts,
            database,
            table: table.to_owned(),
            table_id: None,
            layout,
            offset,
            pending: VecDeque::new(),
        })
    }

    /// The next change of the table.
    pub async fn next(&mut self) -> anyhow::Result<WatchedChange<Row>> {
        loop {
            if let Some(change) = self.pending.pop_front() {
                return Ok(change);
            }

            let event = self.stream.next().await.context("the MySQL server ended the binlog stream")??;
            let Some(data) = event.read_data()? else { continue };
            match data {
                EventData::TableMapEvent(table_map) => {
                    if table_map.database_name() != self.database.as_str() || table_map.table_name() != self.table {
                        continue;
                    }
                    self.table_id = Some(table_map.table_id());
                    // A column was added or dropped since the layout was read.
                    if table_map.columns_count() as usize != self.layout.kinds.len() {
                        let mut conn = Conn::new(self.opts.clone()).await?;
                        self.layout = Layout::load(&mut conn, &self.database, &self.table).await?;
                        conn.disconnect().await.ok();
                    }
                }
                EventData::RowsEvent(rows) if Some(rows.table_id()) == self.table_id => {
                    if matches!(rows, RowsEventData::PartialUpdateRowsEvent(_)) {
                        return Err(WatchSetupError(
                            "MySQL logged a partial JSON update; set binlog_row_value_options to an empty value"
                                .to_owned(),
                        )
                        .into());
                    }
                    let table_map = self.stream.get_tme(rows.table_id()).context("rows event without its table map")?;
                    for row in rows.rows(table_map) {
                        let change = match row? {
                            (None, Some(after)) => WatchedChange::Insert(self.layout.row(after, self.offset)?),
                            (Some(before), Some(after)) => WatchedChange::Update {
                                before: self.layout.row(before, self.offset)?,
                                after: self.layout.row(after, self.offset)?,
                            },
                            (Some(before), None) => WatchedChange::Delete(self.layout.row(before, self.offset)?),
                            (None, None) => continue,
                        };
                        self.pending.push_back(change);
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_enum_column_types() {
        assert_eq!(parse_enum_values("enum('Active','Blocked')"), ["Active", "Blocked"]);
        assert_eq!(parse_enum_values("enum('it''s','a,b','back\\\\slash')"), ["it's", "a,b", "back\\slash"]);
        assert!(parse_enum_values("varchar(10)").is_empty());
    }

    #[test]
    fn converts_enum_indexes_to_values() {
        let kind = ColumnKind::Enum(vec!["Active".to_owned(), "Blocked".to_owned()]);
        assert_eq!(convert(&kind, Value::Int(2), 0).unwrap(), Value::Bytes(b"Blocked".to_vec()));
        assert_eq!(convert(&kind, Value::Int(0), 0).unwrap(), Value::Bytes(Vec::new()));
        assert_eq!(convert(&kind, Value::NULL, 0).unwrap(), Value::NULL);
        assert!(convert(&kind, Value::Int(3), 0).is_err());
    }

    #[test]
    fn converts_timestamps_to_the_session_wall_clock() {
        let kind = ColumnKind::Timestamp;
        // 2026-01-02 03:04:05.123456 UTC.
        let seconds = 1_767_323_045;
        assert_eq!(
            convert(&kind, Value::Bytes(format!("{seconds}.123456").into_bytes()), 0).unwrap(),
            Value::Date(2026, 1, 2, 3, 4, 5, 123_456)
        );
        assert_eq!(
            convert(&kind, Value::Bytes(seconds.to_string().into_bytes()), -3 * 3600).unwrap(),
            Value::Date(2026, 1, 2, 0, 4, 5, 0)
        );
        assert_eq!(convert(&kind, Value::Bytes(b"0".to_vec()), 0).unwrap(), Value::Date(0, 0, 0, 0, 0, 0, 0));
        assert_eq!(convert(&kind, Value::NULL, 0).unwrap(), Value::NULL);
    }

    #[test]
    fn server_ids_stay_clear_of_small_ids() {
        assert!(replica_server_id() >= 0x8000_0000);
    }
}
