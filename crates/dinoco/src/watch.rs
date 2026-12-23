//! `dinoco::watch`: streams the changes of a model from the database log.
//!
//! Changes are read with change data capture from the PostgreSQL WAL (logical
//! replication) or the MySQL binlog, never from Dinoco's own methods, so rows
//! written by any client, SQL console or other service are seen too.

use std::future::{Future, Ready, ready};
use std::marker::PhantomData;

use dinoco_engine::{Backend, DatabaseError, DinocoWatch};
#[cfg(any(feature = "postgres", feature = "mysql"))]
use dinoco_engine::{WatchSetupError, WatchedChange};
use futures_util::FutureExt;
use futures_util::future::Map;

#[cfg(any(feature = "postgres", feature = "mysql"))]
use crate::DatabaseClient;
use crate::{DinocoClient, Route};

/// A change to a watched model, read from the database log once its
/// transaction committed.
#[derive(Debug, Clone, PartialEq)]
pub enum WatchEvent<M> {
    /// A row was inserted.
    Created(M),
    /// A row was updated: `before` is the row as it was, `after` as it is now.
    Updated { before: M, after: M },
    /// A row was deleted; the model is the row as it was.
    Deleted(M),
}

/// Why [`Watch::observer`] stopped.
#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    /// The client's database has no change log Dinoco can read (SQLite).
    #[error("watching changes is not supported on {0}; use PostgreSQL or MySQL")]
    Unsupported(&'static str),

    /// The database or the replication user is not set up to stream the
    /// model's table. `reason` says what to change; `dinoco migrate run` sets
    /// up everything that is not a server setting.
    #[error("the database is not set up to stream `{table}`: {reason}")]
    NotConfigured { table: &'static str, reason: String },

    /// A streamed row could not be decoded into the model, usually because
    /// the table changed and the models were not regenerated.
    #[error(
        "a change of `{table}` could not be decoded into its model; regenerate the models with `dinoco models generate`"
    )]
    Decode { table: &'static str },

    /// The change stream failed or the connection was lost.
    #[error("change stream error: {0}")]
    Database(#[source] DatabaseError),

    /// The `on_event` handler returned an error. The change it was handling
    /// was not confirmed to the database.
    #[error("watch handler failed: {0}")]
    Handler(#[source] anyhow::Error),
}

/// What an `on_event` handler may return: nothing, or a `Result` whose
/// error stops the watch.
pub trait WatchResult {
    fn into_watch_result(self) -> anyhow::Result<()>;
}

impl WatchResult for () {
    fn into_watch_result(self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl<E: Into<anyhow::Error>> WatchResult for Result<(), E> {
    fn into_watch_result(self) -> anyhow::Result<()> {
        self.map_err(Into::into)
    }
}

/// Marks handlers that return a [`WatchResult`] directly.
#[doc(hidden)]
pub struct SyncHandler;

/// Marks handlers that return a future of a [`WatchResult`].
#[doc(hidden)]
pub struct AsyncHandler;

/// The return value of an `on_event` handler: a [`WatchResult`], or a future
/// of one (`|event| async move { ... }`). `Marker` tells the two apart; it is
/// always inferred.
pub trait WatchOutput<Marker> {
    type Future: Future<Output = anyhow::Result<()>>;

    fn into_watch_future(self) -> Self::Future;
}

impl<T: WatchResult> WatchOutput<SyncHandler> for T {
    type Future = Ready<anyhow::Result<()>>;

    fn into_watch_future(self) -> Self::Future {
        ready(self.into_watch_result())
    }
}

impl<Fut> WatchOutput<AsyncHandler> for Fut
where
    Fut: Future,
    Fut::Output: WatchResult,
{
    type Future = Map<Fut, fn(Fut::Output) -> anyhow::Result<()>>;

    fn into_watch_future(self) -> Self::Future {
        self.map(WatchResult::into_watch_result as fn(Fut::Output) -> anyhow::Result<()>)
    }
}

/// The handler of a [`Watch`] that [`on_event`](Watch::on_event) has not set yet.
#[doc(hidden)]
pub struct NoHandler;

/// A watch of `M`'s changes, built by [`watch`].
#[must_use = "a watch does nothing until `.observer(&client).await` runs it"]
pub struct Watch<M, F = fn(&M) -> bool, H = NoHandler> {
    filter: F,
    handler: H,
    model: PhantomData<fn() -> M>,
}

/// Starts a watch of the changes of `M`, a model whose schema model declares
/// `@@with_watch_changes`.
///
/// ```ignore
/// use dinoco::{WatchEvent, watch};
///
/// watch::<Account>()
///     .filter(|account| account.active)
///     .on_event(|event| match event {
///         WatchEvent::Created(account) => println!("created {}", account.id),
///         WatchEvent::Updated { before, after } => println!("{} -> {}", before.email, after.email),
///         WatchEvent::Deleted(account) => println!("deleted {}", account.id),
///     })
///     .observer(&client)
///     .await?;
/// ```
///
/// Handlers may also be async (`|event| async move { ... }`) and return a
/// `Result`, whose error stops the watch.
pub fn watch<M: DinocoWatch>() -> Watch<M> {
    Watch { filter: every_row::<M>, handler: NoHandler, model: PhantomData }
}

fn every_row<M>(_: &M) -> bool {
    true
}

impl<M: DinocoWatch, F, H> Watch<M, F, H> {
    /// Delivers only the changes of rows `filter` returns `true` for.
    /// Creations and deletions are checked against their row; an update is
    /// delivered when the row passes the filter before **or** after it, so a
    /// row that stops (or starts) passing still arrives as `Updated`, with
    /// both versions to compare.
    pub fn filter<F2>(self, filter: F2) -> Watch<M, F2, H>
    where
        F2: FnMut(&M) -> bool,
    {
        Watch { filter, handler: self.handler, model: PhantomData }
    }

    /// Sets the function each change is handed to, in commit order. The next
    /// change is read once it returns (or its future completes).
    pub fn on_event<H2, R, Marker>(self, handler: H2) -> Watch<M, F, H2>
    where
        H2: FnMut(WatchEvent<M>) -> R,
        R: WatchOutput<Marker>,
    {
        Watch { filter: self.filter, handler, model: PhantomData }
    }

    /// Connects to the database's change log and hands every change made
    /// from now on to the handler, until the connection fails or the handler
    /// returns an error. Drop the future (for example in `tokio::select!`) to
    /// stop watching.
    ///
    /// The watch reads the database of `M` (the first of a model several
    /// databases declare). It connects with that database's
    /// `replication_url`, or with its primary URL when none is set. Each
    /// running watch holds one connection; on PostgreSQL it also holds a
    /// temporary replication slot, dropped with the connection.
    pub async fn observer<R, Marker>(self, client: &DinocoClient) -> Result<(), WatchError>
    where
        F: FnMut(&M) -> bool,
        H: FnMut(WatchEvent<M>) -> R,
        R: WatchOutput<Marker>,
    {
        // Each loop holds a connection, its buffers and a handler's future
        // for as long as the watch runs; boxed, once per watch, they stay out
        // of the future of whoever awaits the watch.
        let database = client
            .route(Route::of::<M>(false))
            .map_err(|error| WatchError::NotConfigured { table: M::TABLE_NAME, reason: error.to_string() })?
            .database;
        match database.backend() {
            #[cfg(feature = "postgres")]
            Backend::Postgres(_) | Backend::PgBouncer(_) => {
                Box::pin(observe_postgres(stream_url::<M>(database)?, self.filter, self.handler)).await
            }
            #[cfg(feature = "mysql")]
            Backend::Mysql(_) => Box::pin(observe_mysql(stream_url::<M>(database)?, self.filter, self.handler)).await,
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(_) => Err(WatchError::Unsupported("SQLite")),
        }
    }
}

/// The URL a watch of `M` connects with.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn stream_url<M: DinocoWatch>(database: &DatabaseClient) -> Result<&str, WatchError> {
    if let Some(url) = database.replication_url() {
        return Ok(url);
    }
    match database.backend() {
        #[cfg(feature = "postgres")]
        Backend::Postgres(adapter) => Ok(&adapter.url),
        #[cfg(feature = "postgres")]
        Backend::PgBouncer(_) => Err(WatchError::NotConfigured {
            table: M::TABLE_NAME,
            reason: "PgBouncer cannot carry replication connections; set the database's replication_url to a \
                     direct URL"
                .to_owned(),
        }),
        #[cfg(feature = "mysql")]
        Backend::Mysql(adapter) => Ok(&adapter.url),
        #[cfg(feature = "sqlite")]
        Backend::Sqlite(_) => Err(WatchError::Unsupported("SQLite")),
    }
}

/// The event `change` becomes once decoded and filtered.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn event<M, Row>(
    change: WatchedChange<Row>,
    mut decode: impl FnMut(Row) -> Option<M>,
    filter: &mut impl FnMut(&M) -> bool,
    table: &'static str,
) -> Result<Option<WatchEvent<M>>, WatchError> {
    let mut decode = |row| decode(row).ok_or(WatchError::Decode { table });
    Ok(match change {
        WatchedChange::Insert(row) => {
            let row = decode(row)?;
            filter(&row).then_some(WatchEvent::Created(row))
        }
        WatchedChange::Update { before, after } => {
            let (before, after) = (decode(before)?, decode(after)?);
            (filter(&before) || filter(&after)).then_some(WatchEvent::Updated { before, after })
        }
        WatchedChange::Delete(row) => {
            let row = decode(row)?;
            filter(&row).then_some(WatchEvent::Deleted(row))
        }
    })
}

/// Classifies a change stream failure.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn stream_error(table: &'static str, error: anyhow::Error) -> WatchError {
    if let Some(setup) = error.downcast_ref::<WatchSetupError>() {
        return WatchError::NotConfigured { table, reason: setup.0.clone() };
    }
    #[cfg(feature = "postgres")]
    if let Some(server) = error.downcast_ref::<dinoco_engine::ReplicationServerError>()
        && server.code() == "42501"
    {
        return WatchError::NotConfigured {
            table,
            reason: format!(
                "{}; the replication user needs the REPLICATION attribute, which `dinoco migrate run` grants",
                server.message()
            ),
        };
    }
    #[cfg(feature = "mysql")]
    if let Some(dinoco_engine::mysql_async::Error::Server(server)) =
        error.downcast_ref::<dinoco_engine::mysql_async::Error>()
        && server.code == 1227
    {
        return WatchError::NotConfigured {
            table,
            reason: format!(
                "{}; the replication user needs REPLICATION SLAVE and REPLICATION CLIENT, which `dinoco migrate run` \
                 grants",
                server.message
            ),
        };
    }
    WatchError::Database(DatabaseError::new(error))
}

#[cfg(feature = "postgres")]
async fn observe_postgres<M, F, H, R, Marker>(url: &str, mut filter: F, mut handler: H) -> Result<(), WatchError>
where
    M: DinocoWatch,
    F: FnMut(&M) -> bool,
    H: FnMut(WatchEvent<M>) -> R,
    R: WatchOutput<Marker>,
{
    let table = M::TABLE_NAME;
    let mut stream =
        dinoco_engine::PostgresChangeStream::connect(url, table).await.map_err(|error| stream_error(table, error))?;

    loop {
        let change = stream.next().await.map_err(|error| stream_error(table, error))?;
        let Some(event) = event(change, |row| M::from_postgres_watch_row(&row), &mut filter, table)? else {
            continue;
        };
        stream
            .drive(handler(event).into_watch_future())
            .await
            .map_err(|error| stream_error(table, error))?
            .map_err(WatchError::Handler)?;
    }
}

#[cfg(feature = "mysql")]
async fn observe_mysql<M, F, H, R, Marker>(url: &str, mut filter: F, mut handler: H) -> Result<(), WatchError>
where
    M: DinocoWatch,
    F: FnMut(&M) -> bool,
    H: FnMut(WatchEvent<M>) -> R,
    R: WatchOutput<Marker>,
{
    let table = M::TABLE_NAME;
    let mut stream =
        dinoco_engine::MysqlChangeStream::connect(url, table).await.map_err(|error| stream_error(table, error))?;

    loop {
        let change = stream.next().await.map_err(|error| stream_error(table, error))?;
        let Some(event) = event(change, <M as dinoco_engine::DinocoMysql>::from_mysql_row_owned, &mut filter, table)?
        else {
            continue;
        };
        handler(event).into_watch_future().await.map_err(WatchError::Handler)?;
    }
}

#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct Row {
        id: i64,
        active: bool,
    }

    fn row(id: i64, active: bool) -> Row {
        Row { id, active }
    }

    fn filtered(change: WatchedChange<Row>) -> Option<WatchEvent<Row>> {
        event(change, Some, &mut |row: &Row| row.active, "rows").unwrap()
    }

    #[test]
    fn filters_creations_and_deletions_by_their_row() {
        assert_eq!(filtered(WatchedChange::Insert(row(1, true))), Some(WatchEvent::Created(row(1, true))));
        assert_eq!(filtered(WatchedChange::Insert(row(1, false))), None);
        assert_eq!(filtered(WatchedChange::Delete(row(1, true))), Some(WatchEvent::Deleted(row(1, true))));
        assert_eq!(filtered(WatchedChange::Delete(row(1, false))), None);
    }

    #[test]
    fn delivers_updates_that_pass_before_or_after() {
        let update = |before, after| WatchedChange::Update { before: row(1, before), after: row(1, after) };
        for (before, after) in [(true, true), (true, false), (false, true)] {
            assert_eq!(
                filtered(update(before, after)),
                Some(WatchEvent::Updated { before: row(1, before), after: row(1, after) })
            );
        }
        assert_eq!(filtered(update(false, false)), None);
    }

    #[test]
    fn reports_rows_that_do_not_decode() {
        let error =
            event(WatchedChange::Insert(row(1, true)), |_| None::<Row>, &mut |_: &Row| true, "rows").unwrap_err();
        assert!(matches!(error, WatchError::Decode { table: "rows" }), "{error:?}");
    }

    #[test]
    fn handler_outputs_convert_to_results() {
        fn run<R: WatchOutput<Marker>, Marker>(output: R) -> anyhow::Result<()> {
            futures_util::FutureExt::now_or_never(output.into_watch_future()).expect("ready")
        }
        assert!(run(()).is_ok());
        assert!(run(Ok::<(), std::io::Error>(())).is_ok());
        assert!(run(Err::<(), _>(anyhow::anyhow!("boom"))).is_err());
        assert!(run(async {}).is_ok());
        assert!(run(async { Err::<(), _>(std::io::Error::other("boom")) }).is_err());
    }
}
