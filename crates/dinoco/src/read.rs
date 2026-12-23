use std::sync::Arc;

use dinoco_engine::{
    AggregateQuery, CountQuery, DinocoRowModel, DinocoValue, ExistsQuery, FindQuery, ManyToManyRelationCountQuery,
    ManyToManyRelationQuery, RelationAggregateQuery, RelationCountQuery, RelationOccurrenceQuery, TransactionCommand,
    TransactionExecutor, is_connection_error,
};
use futures_util::future::Either;

use crate::client::RoutedDatabase;
use crate::{
    DinocoClient, Observer, Route, RowCountKind, TransactionContext, observe_rows, transaction_executor,
    transaction_target,
};

/// Where a read builder (`find_first`, `find_many`, `count`, `exists`) runs:
/// `&client`, which may route to a read replica, or the `tx` handed to a
/// transaction closure, which reads on the transaction's own connection to
/// the model's database and sees its writes.
///
/// Transaction reads are awaited boxed, so the far more common client reads
/// do not carry the transaction channel's state in their futures.
pub trait ReadExecutor: Send + Sync {
    /// The connection a read of `route` runs on.
    #[doc(hidden)]
    fn read_target(&self, route: Route, read_primary: bool) -> anyhow::Result<ReadTarget<'_>>;

    /// The connection alone, for the reads that report to no hook.
    #[doc(hidden)]
    fn read_source(&self, route: Route, read_primary: bool) -> anyhow::Result<ReadSource<'_>> {
        self.read_target(route, read_primary).map(|target| target.source)
    }

    /// How many databases a read of `route` tries in turn, each with
    /// `route.nth(attempt)`: more than one for a model several databases
    /// declare, read through the client. A transaction reads its own.
    #[doc(hidden)]
    fn read_attempts(&self, route: Route) -> usize {
        route.attempts()
    }
}

/// The rows of `query`, with the connection that found them, for its
/// includes to load on.
///
/// A model several databases declare is looked up in each in turn, until
/// one has rows; the search is boxed so the common read carries none of it.
pub(crate) fn find_rows<'c, C, T>(
    client: &'c C,
    route: Route,
    read_primary: bool,
    query: FindQuery,
) -> impl Future<Output = anyhow::Result<(ReadTarget<'c>, Vec<T>)>> + 'c
where
    C: ReadExecutor + ?Sized,
    T: DinocoRowModel,
{
    let attempts = client.read_attempts(route);
    if attempts <= 1 {
        return Either::Left(async move {
            let target = client.read_target(route, read_primary)?;
            let rows = target.query::<T>(query).await?;
            Ok((target, rows))
        });
    }

    Either::Right(Box::pin(find_rows_in_turn(client, route, read_primary, query, attempts)))
}

/// [`find_rows`] over each database of a shared model. A database the client
/// doesn't connect to, or can't reach, is skipped: its error comes back only
/// when no database answered. With no rows anywhere, the first answer (empty)
/// is the result.
async fn find_rows_in_turn<'c, C, T>(
    client: &'c C,
    route: Route,
    read_primary: bool,
    query: FindQuery,
    attempts: usize,
) -> anyhow::Result<(ReadTarget<'c>, Vec<T>)>
where
    C: ReadExecutor + ?Sized,
    T: DinocoRowModel,
{
    let mut empty = None;
    let mut failure = None;
    for attempt in 0..attempts {
        let target = match client.read_target(route.nth(attempt), read_primary) {
            Ok(target) => target,
            Err(error) => {
                failure.get_or_insert(error);
                continue;
            }
        };
        match target.query::<T>(query.clone()).await {
            Ok(rows) if !rows.is_empty() => return Ok((target, rows)),
            Ok(rows) => {
                empty.get_or_insert((target, rows));
            }
            Err(error) if is_connection_error(&error) => {
                failure.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }

    match (empty, failure) {
        (Some(found), _) => Ok(found),
        (None, Some(error)) => Err(error),
        (None, None) => unreachable!("a shared model has at least two databases"),
    }
}

#[doc(hidden)]
pub struct ReadTarget<'a> {
    source: ReadSource<'a>,
    observer: Option<Observer>,
}

/// The connection a read runs on. `count` and `exists` report to no hook, so
/// they read through this alone, which keeps the observer out of their
/// futures and skips building it. Cloning it copies a reference or the
/// transaction's channel handle.
#[doc(hidden)]
#[derive(Clone)]
pub struct ReadSource<'a>(ReadConnection<'a>);

#[derive(Clone)]
enum ReadConnection<'a> {
    Client { routed: RoutedDatabase<'a>, read_primary: bool },
    Transaction(TransactionExecutor),
}

// Each read returns the future of its round trip (wrapped to report it to a
// hook, if any) instead of awaiting it, so the caller's future holds that one
// directly: an `async fn` here would keep another copy of the query beside it.
// The connection is picked as each read is built.
impl ReadTarget<'_> {
    pub(crate) fn query<M>(&self, query: FindQuery) -> impl Future<Output = anyhow::Result<Vec<M>>> + Send
    where
        M: DinocoRowModel,
    {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Find,
            query.from,
            query,
            |compiler, query| compiler.compile_find_query(query),
            |query| match &self.source.0 {
                ReadConnection::Client { routed, read_primary } => {
                    let read_primary = *read_primary;
                    Either::Left(
                        routed.run(query, move |database, query| database.read_backend(read_primary).query::<M>(query)),
                    )
                }
                ReadConnection::Transaction(executor) => {
                    Either::Right(Box::pin(executor.execute(TransactionCommand::find_many::<M>(query))))
                }
            },
            Vec::len,
        )
    }

    /// Reported to `on_find` like any other read, with one row per group.
    pub(crate) fn aggregate<M>(&self, query: AggregateQuery) -> impl Future<Output = anyhow::Result<Vec<M>>> + Send
    where
        M: DinocoRowModel,
    {
        let zone = query.group.and_then(|group| group.key.time_zone());
        let rows =
            observe_rows(
                self.observer.as_ref(),
                RowCountKind::Find,
                query.source.from,
                query,
                |compiler, query| compiler.compile_aggregate_query(query),
                |query| match &self.source.0 {
                    ReadConnection::Client { routed, read_primary } => {
                        let read_primary = *read_primary;
                        Either::Left(routed.run(query, move |database, query| {
                            database.read_backend(read_primary).aggregate::<M>(query)
                        }))
                    }
                    ReadConnection::Transaction(executor) => {
                        Either::Right(Box::pin(executor.execute(TransactionCommand::aggregate::<M>(query))))
                    }
                },
                Vec::len,
            );

        match zone {
            None => Either::Left(rows),
            // Rare: boxed, time zone check included, to keep it out of every
            // aggregate's future.
            Some(zone) => Either::Right(Box::pin(async move {
                self.require_time_zone(zone).await?;
                rows.await
            })),
        }
    }

    /// Fails when the database cannot compute dates in `zone`, instead of
    /// grouping every row under a `NULL` key: MySQL needs its time zone tables.
    async fn require_time_zone(&self, zone: dinoco_engine::chrono_tz::Tz) -> anyhow::Result<()> {
        let supported = match &self.source.0 {
            ReadConnection::Client { routed, read_primary } => {
                routed.database.read_backend(*read_primary).time_zone_supported(zone).await?
            }
            ReadConnection::Transaction(executor) if executor.is_mysql() => {
                executor.execute::<i64>(TransactionCommand::mysql_time_zone_check(zone)).await? != 0
            }
            ReadConnection::Transaction(_) => true,
        };
        if !supported {
            anyhow::bail!(
                "MySQL has no time zone data for `{}`: load its time zone tables with `mysql_tzinfo_to_sql` \
                 (https://dev.mysql.com/doc/refman/8.4/en/time-zone-support.html)",
                zone.name()
            );
        }
        Ok(())
    }

    /// `keys` are the parent keys, bound before the query's own values.
    pub(crate) fn query_relation_occurrences<M>(
        &self,
        query: RelationOccurrenceQuery,
        keys: Vec<DinocoValue>,
    ) -> impl Future<Output = anyhow::Result<Vec<M>>> + Send
    where
        M: DinocoRowModel,
    {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Find,
            query.query.from,
            (query, keys),
            |compiler, (query, keys)| compiler.compile_relation_occurrence_query_with_keys(query, keys),
            |(query, keys)| match &self.source.0 {
                ReadConnection::Client { routed, read_primary } => {
                    let read_primary = *read_primary;
                    Either::Left(routed.run((query, keys), move |database, (query, keys)| {
                        database.read_backend(read_primary).query_relation_occurrences_with_keys::<M>(query, keys)
                    }))
                }
                ReadConnection::Transaction(executor) => Either::Right(Box::pin(
                    executor.execute(TransactionCommand::relation_occurrences::<M>(query, keys)),
                )),
            },
            Vec::len,
        )
    }

    /// A grouped include's rows. `keys` are the parent keys, bound before the
    /// query's own values. Reported to `on_find` like any other read.
    pub(crate) async fn query_relation_aggregate<M>(
        &self,
        query: RelationAggregateQuery,
        keys: Vec<DinocoValue>,
    ) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        if let Some(zone) = query.query.group.and_then(|group| group.key.time_zone()) {
            self.require_time_zone(zone).await?;
        }

        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Find,
            query.query.source.from,
            (query, keys),
            |compiler, (query, keys)| compiler.compile_relation_aggregate_query_with_keys(query, keys),
            |(query, keys)| match &self.source.0 {
                ReadConnection::Client { routed, read_primary } => {
                    let read_primary = *read_primary;
                    Either::Left(routed.run((query, keys), move |database, (query, keys)| {
                        database.read_backend(read_primary).query_relation_aggregate_with_keys::<M>(query, keys)
                    }))
                }
                ReadConnection::Transaction(executor) => {
                    Either::Right(Box::pin(executor.execute(TransactionCommand::relation_aggregate::<M>(query, keys))))
                }
            },
            Vec::len,
        )
        .await
    }

    /// `keys` are the parent keys, bound before the query's own values.
    pub(crate) fn query_many_to_many_relation<M>(
        &self,
        query: ManyToManyRelationQuery,
        keys: Vec<DinocoValue>,
    ) -> impl Future<Output = anyhow::Result<Vec<M>>> + Send
    where
        M: DinocoRowModel,
    {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Find,
            query.query.from,
            (query, keys),
            |compiler, (query, mut keys)| {
                let (sql, params) = compiler.compile_many_to_many_relation_query(query);
                keys.extend(params);
                (sql, keys)
            },
            |(query, keys)| match &self.source.0 {
                ReadConnection::Client { routed, read_primary } => {
                    let read_primary = *read_primary;
                    Either::Left(routed.run((query, keys), move |database, (query, keys)| {
                        database.read_backend(read_primary).query_many_to_many_relation_with_keys::<M>(query, keys)
                    }))
                }
                ReadConnection::Transaction(executor) => Either::Right(Box::pin(
                    executor.execute(TransactionCommand::many_to_many_relation::<M>(query, keys)),
                )),
            },
            Vec::len,
        )
    }
}

// Each read consumes the source and returns the backend's future instead of
// awaiting it, so the builder's future holds that one directly: no source
// kept alive across the await, and no state machine (with another copy of
// the query) around it.
impl<'a> ReadSource<'a> {
    pub(crate) fn count(self, query: CountQuery) -> impl Future<Output = anyhow::Result<i64>> + Send + 'a {
        match self.0 {
            ReadConnection::Client { routed, read_primary } => {
                Either::Left(routed.run(query, move |database, query| database.read_backend(read_primary).count(query)))
            }
            ReadConnection::Transaction(executor) => {
                Either::Right(Box::pin(async move { executor.execute(TransactionCommand::count(query)).await }))
            }
        }
    }

    pub(crate) fn exists(self, query: ExistsQuery) -> impl Future<Output = anyhow::Result<bool>> + Send + 'a {
        match self.0 {
            ReadConnection::Client { routed, read_primary } => Either::Left(
                routed.run(query, move |database, query| database.read_backend(read_primary).exists(query)),
            ),
            ReadConnection::Transaction(executor) => {
                Either::Right(Box::pin(async move { executor.execute(TransactionCommand::exists(query)).await }))
            }
        }
    }

    pub(crate) fn count_relation(
        self,
        query: RelationCountQuery,
    ) -> impl Future<Output = anyhow::Result<i64>> + Send + 'a {
        match self.0 {
            ReadConnection::Client { routed, read_primary } => Either::Left(
                routed.run(query, move |database, query| database.read_backend(read_primary).count_relation(query)),
            ),
            ReadConnection::Transaction(executor) => {
                Either::Right(Box::pin(
                    async move { executor.execute(TransactionCommand::relation_count(query)).await },
                ))
            }
        }
    }

    pub(crate) fn count_many_to_many_relation(
        self,
        query: ManyToManyRelationCountQuery,
    ) -> impl Future<Output = anyhow::Result<i64>> + Send + 'a {
        match self.0 {
            ReadConnection::Client { routed, read_primary } => {
                Either::Left(routed.run(query, move |database, query| {
                    database.read_backend(read_primary).count_many_to_many_relation(query)
                }))
            }
            ReadConnection::Transaction(executor) => Either::Right(Box::pin(async move {
                executor.execute(TransactionCommand::many_to_many_relation_count(query)).await
            })),
        }
    }
}

impl ReadExecutor for DinocoClient {
    fn read_target(&self, route: Route, read_primary: bool) -> anyhow::Result<ReadTarget<'_>> {
        let routed = self.route(route)?;
        Ok(ReadTarget {
            source: ReadSource(ReadConnection::Client { routed, read_primary }),
            observer: Observer::for_database(self, routed.database),
        })
    }

    fn read_source(&self, route: Route, read_primary: bool) -> anyhow::Result<ReadSource<'_>> {
        Ok(ReadSource(ReadConnection::Client { routed: self.route(route)?, read_primary }))
    }
}

/// Inside a transaction every read goes to the primary connection that owns
/// the transaction's part on the model's database, so `.read_in_primary()`
/// has nothing left to change. A model several databases declare reads its
/// first one, where its writes go.
impl ReadExecutor for TransactionContext {
    fn read_target(&self, route: Route, _read_primary: bool) -> anyhow::Result<ReadTarget<'_>> {
        let target = transaction_target(route)?;
        Ok(ReadTarget { source: ReadSource(ReadConnection::Transaction(target.executor)), observer: target.observer })
    }

    fn read_source(&self, route: Route, _read_primary: bool) -> anyhow::Result<ReadSource<'_>> {
        Ok(ReadSource(ReadConnection::Transaction(transaction_executor(route)?)))
    }

    fn read_attempts(&self, _route: Route) -> usize {
        1
    }
}

impl<T> ReadExecutor for &T
where
    T: ReadExecutor + ?Sized,
{
    fn read_target(&self, route: Route, read_primary: bool) -> anyhow::Result<ReadTarget<'_>> {
        (**self).read_target(route, read_primary)
    }

    fn read_source(&self, route: Route, read_primary: bool) -> anyhow::Result<ReadSource<'_>> {
        (**self).read_source(route, read_primary)
    }

    fn read_attempts(&self, route: Route) -> usize {
        (**self).read_attempts(route)
    }
}

impl<T> ReadExecutor for Arc<T>
where
    T: ReadExecutor + ?Sized,
{
    fn read_target(&self, route: Route, read_primary: bool) -> anyhow::Result<ReadTarget<'_>> {
        (**self).read_target(route, read_primary)
    }

    fn read_source(&self, route: Route, read_primary: bool) -> anyhow::Result<ReadSource<'_>> {
        (**self).read_source(route, read_primary)
    }

    fn read_attempts(&self, route: Route) -> usize {
        (**self).read_attempts(route)
    }
}
