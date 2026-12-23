use dinoco_engine::{
    Backend, DeleteQuery, DinocoRowModel, FindQuery, InsertQuery, LookupQuery, OrderByList, TransactionCommand,
    TransactionExecutor, UpdateQuery, UpsertQuery, is_connection_error,
};
use futures_util::future::{Either, join_all};
use futures_util::{FutureExt, TryFutureExt};
use std::sync::{Arc, Mutex};

use crate::client::RoutedDatabase;
use crate::{
    DatabaseClient, DatabaseError, DinocoClient, Observer, PendingCommit, Route, RowCountKind, TransactionError,
    observe_insert, observe_rows, observe_upsert,
};

tokio::task_local! {
    static ACTIVE_TRANSACTION: Arc<ActiveTransaction>;
}

/// The transaction a closure runs in: one part per database of the client
/// that opened it.
///
/// A client with one database begins its part before the closure runs. A
/// client with several begins each part when the closure first queries its
/// database, so a closure that touches one database runs one ordinary
/// transaction; one that touches several commits them in two phases.
pub(crate) struct ActiveTransaction {
    parts: Vec<TransactionPart>,
}

struct TransactionPart {
    /// The database's name; empty for the only database of a client built
    /// with `DinocoClient::new`.
    database: String,
    target: TransactionTarget,
    /// The id a database that can prepare (PostgreSQL, MySQL) prepares its
    /// part under; `None` for SQLite, and for the only database of a client.
    prepare_id: Option<String>,
    /// Why this part's BEGIN failed, if it did.
    begin_error: Arc<Mutex<Option<anyhow::Error>>>,
}

/// Where the statements of one database's part run, reported to the hooks
/// of the client that opened the transaction.
#[derive(Clone)]
pub(crate) struct TransactionTarget {
    pub executor: TransactionExecutor,
    pub observer: Option<Observer>,
}

impl ActiveTransaction {
    /// Begins the part of a client with one database, or prepares the
    /// deferred parts of a client with several.
    async fn begin<E>(client: &DinocoClient) -> Result<Arc<Self>, TransactionError<E>> {
        let fallback = client.is_fallback_automatic();
        let parts = match client.databases() {
            [only] => {
                let executor = begin_on(fallback_backends(only, fallback), None).await.map_err(begin_failed)?;
                vec![TransactionPart::new(client, only, executor, None, Arc::default())]
            }
            databases => {
                let id = uuid::Uuid::now_v7().simple().to_string();
                databases
                    .iter()
                    .enumerate()
                    .map(|(index, database)| {
                        let prepare_id =
                            database.backend().supports_two_phase().then(|| format!("dinoco-{id}-{index}"));
                        TransactionPart::deferred(client, database, fallback, prepare_id)
                    })
                    .collect()
            }
        };
        Ok(Arc::new(Self { parts }))
    }

    /// The part a query of `route` runs on: the first of the model's
    /// databases this client connects to, like a query outside a
    /// transaction. A model several databases declare runs on the first one.
    fn target(&self, route: Route) -> anyhow::Result<&TransactionTarget> {
        let part = match (route.databases(), self.parts.as_slice()) {
            ([], [only]) => Some(only),
            (_, [only]) if only.database.is_empty() => Some(only),
            ([], parts) => anyhow::bail!(
                "`{}` names no database, and this transaction spans several ({}); regenerate the models with \
                 `dinoco models generate`",
                route.model(),
                parts.iter().map(|part| format!("`{}`", part.database)).collect::<Vec<_>>().join(", ")
            ),
            (names, parts) => names.iter().find_map(|name| parts.iter().find(|part| part.database == *name)),
        };
        part.map(|part| &part.target).ok_or_else(|| {
            anyhow::anyhow!(
                "`{}` lives in {}, which this client doesn't connect to",
                route.model(),
                route.databases().iter().map(|name| format!("database `{name}`")).collect::<Vec<_>>().join(" and ")
            )
        })
    }

    /// The first BEGIN that failed, if any.
    fn begin_failure(&self) -> Option<anyhow::Error> {
        self.parts
            .iter()
            .find_map(|part| part.begin_error.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take())
    }

    /// Commits after `Ok` and rolls back after `Err`; boxed for a
    /// transaction across databases, which the far more common one-database
    /// transaction doesn't pay for.
    fn finish<T, E>(
        self: Arc<Self>,
        operation: Result<T, TransactionError<E>>,
    ) -> impl Future<Output = Result<T, TransactionError<E>>> {
        match self.parts.as_slice() {
            [only] => Either::Left(finish_transaction(only.target.executor.clone(), operation)),
            _ => Either::Right(Box::pin(self.finish_across(operation))),
        }
    }

    async fn finish_across<T, E>(
        self: Arc<Self>,
        operation: Result<T, TransactionError<E>>,
    ) -> Result<T, TransactionError<E>> {
        match operation {
            Ok(value) => {
                // Runs to the end even if the caller stops waiting: once one
                // database commits, the others must follow.
                let committed = tokio::spawn(self.commit_across()).await.unwrap_or_else(|panic| {
                    Err(TransactionError::Commit(DatabaseError::new(anyhow::anyhow!(
                        "the commit of a transaction across databases panicked: {panic}"
                    ))))
                });
                committed.map(|()| value).map_err(TransactionError::widen)
            }
            Err(source) => {
                // A failed BEGIN is why the closure failed, unless it chose
                // its own error.
                let source = match source {
                    TransactionError::Custom(_) => source,
                    source => self.begin_failure().map(|error| begin_failed(error)).unwrap_or(source),
                };
                let started = self.started().collect::<Vec<_>>();
                Err(rollback_parts(&started, source).await)
            }
        }
    }

    fn started(&self) -> impl Iterator<Item = &TransactionPart> {
        self.parts.iter().filter(|part| part.target.executor.is_started())
    }

    /// The parts the closure used, committed in two phases:
    ///
    /// 1. Each part that can prepare (PostgreSQL, MySQL) prepares. If one
    ///    fails, every part rolls back.
    /// 2. The parts that can't (SQLite) commit one at a time, the first of
    ///    them deciding: if it fails, every other part rolls back.
    /// 3. The prepared parts commit. Past the decision, a part that fails to
    ///    commit doesn't undo the others: the error names it.
    ///
    /// One part alone commits in one phase.
    async fn commit_across(self: Arc<Self>) -> Result<(), TransactionError> {
        let started = self.started().collect::<Vec<_>>();
        match started.as_slice() {
            [] => return Ok(()),
            [only] => return only.target.executor.clone().commit().await.map_err(|error| commit_failed(only, error)),
            _ => {}
        }

        let (prepared, last): (Vec<&TransactionPart>, Vec<&TransactionPart>) =
            started.iter().partition(|part| part.prepare_id.is_some());
        let results = join_all(prepared.iter().map(|part| part.target.executor.prepare())).await;
        if let Some((part, error)) = prepared.iter().zip(results).find_map(|(part, result)| Some((part, result.err()?)))
        {
            let error =
                error.context(format!("database `{}` couldn't prepare its part of the transaction", part.database));
            return Err(rollback_parts(&started, TransactionError::Prepare(DatabaseError::new(error))).await);
        }

        let mut committed = Vec::new();
        let mut pending = Vec::new();
        let mut failure = None;
        for part in &last {
            match part.target.executor.clone().commit().await {
                Ok(()) => committed.push(part.database.clone()),
                Err(error) if committed.is_empty() && failure.is_none() => {
                    // Nothing committed yet: undo the rest.
                    let others =
                        started.iter().copied().filter(|other| !std::ptr::eq(*other, *part)).collect::<Vec<_>>();
                    return Err(rollback_parts(&others, commit_failed(part, error)).await);
                }
                Err(error) => {
                    pending.push(PendingCommit { database: part.database.clone(), prepared_id: None });
                    failure.get_or_insert(error.context(format!("database `{}` failed to commit", part.database)));
                }
            }
        }

        let results = join_all(prepared.iter().map(|part| part.target.executor.clone().commit())).await;
        for (part, result) in prepared.iter().zip(results) {
            match result {
                Ok(()) => committed.push(part.database.clone()),
                Err(error) => {
                    pending
                        .push(PendingCommit { database: part.database.clone(), prepared_id: part.prepare_id.clone() });
                    failure.get_or_insert(error.context(format!("database `{}` failed to commit", part.database)));
                }
            }
        }

        match failure {
            None => Ok(()),
            Some(error) => {
                Err(TransactionError::PartialCommit { committed, pending, source: DatabaseError::new(error) })
            }
        }
    }
}

impl TransactionPart {
    fn new(
        client: &DinocoClient,
        database: &DatabaseClient,
        executor: TransactionExecutor,
        prepare_id: Option<String>,
        begin_error: Arc<Mutex<Option<anyhow::Error>>>,
    ) -> Self {
        Self {
            database: database.name().to_owned(),
            target: TransactionTarget {
                executor,
                observer: Observer::for_database(client, database).map(Observer::in_transaction),
            },
            prepare_id,
            begin_error,
        }
    }

    /// A part that begins on its first statement: a two-phase transaction
    /// under `prepare_id`, or an ordinary one on SQLite.
    fn deferred(client: &DinocoClient, database: &DatabaseClient, fallback: bool, prepare_id: Option<String>) -> Self {
        let backends = fallback_backends(database, fallback);
        let begin_error = Arc::<Mutex<Option<anyhow::Error>>>::default();
        let name = database.name().to_owned();
        let id = prepare_id.clone();
        let errors = Arc::clone(&begin_error);
        let executor = TransactionExecutor::deferred(database.backend().is_mysql(), move || {
            let (backends, name, id, errors) = (backends.clone(), name.clone(), id.clone(), Arc::clone(&errors));
            Box::pin(async move {
                begin_on(backends, id).await.map_err(|error| {
                    let message = format!("failed to begin the transaction on database `{name}`: {error:#}");
                    *errors.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error);
                    anyhow::anyhow!(message)
                })
            })
        });
        Self::new(client, database, executor, prepare_id, begin_error)
    }
}

/// A database's backend, and its fallback's when automatic fallback is on.
fn fallback_backends(database: &DatabaseClient, fallback: bool) -> (Backend, Option<Backend>) {
    (database.backend().clone(), database.fallback().filter(|_| fallback).map(|fallback| fallback.backend().clone()))
}

/// BEGIN on the database, or on its fallback when the database can't be
/// reached. Only BEGIN moves to the fallback: a transaction that already ran
/// statements can't continue on another database. With `prepare_id`, a
/// transaction that can be prepared under it.
async fn begin_on(
    (primary, fallback): (Backend, Option<Backend>),
    prepare_id: Option<String>,
) -> anyhow::Result<TransactionExecutor> {
    let begin = |backend: Backend, id: Option<String>| async move {
        match id {
            Some(id) => backend.begin_two_phase_transaction(id).await,
            None => backend.begin_transaction().await,
        }
    };
    match begin(primary, prepare_id.clone()).await {
        Err(error) if is_connection_error(&error) => match fallback {
            Some(fallback) => begin(fallback, prepare_id).await,
            None => Err(error),
        },
        result => result,
    }
}

/// Rolls back every part in `parts`, keeping `source` as the error.
async fn rollback_parts<E>(parts: &[&TransactionPart], source: TransactionError<E>) -> TransactionError<E> {
    let results = join_all(parts.iter().map(|part| part.target.executor.clone().rollback())).await;
    match parts.iter().zip(results).find_map(|(part, result)| Some((part, result.err()?))) {
        None => source,
        Some((part, error)) => TransactionError::RollbackFailed {
            source: Box::new(source),
            rollback_error: DatabaseError::new(error.context(format!("on database `{}`", part.database))),
        },
    }
}

fn commit_failed(part: &TransactionPart, error: anyhow::Error) -> TransactionError {
    let error =
        if part.database.is_empty() { error } else { error.context(format!("on database `{}`", part.database)) };
    TransactionError::Commit(DatabaseError::new(error))
}

/// Copyable capability passed to a transaction closure. It is valid only
/// while that closure is running.
#[derive(Debug, Clone, Copy)]
pub struct TransactionContext;

#[async_trait::async_trait]
pub trait MutationExecutor: Sync {
    /// The executor the queries of `route` run on: the model's database (or
    /// the transaction, after checking it covers that database). Builders
    /// route once, so every query of one operation runs on one database.
    #[doc(hidden)]
    fn routed(&self, route: Route) -> anyhow::Result<impl MutationExecutor + Send + '_>;

    async fn query<M>(&self, query: FindQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel;
    /// The row each key tuple names, in the order of the keys; reads back
    /// the rows of an insert with `on_conflict_do_nothing(...)`.
    async fn lookup<M>(&self, query: LookupQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel;
    async fn insert(&self, query: InsertQuery) -> anyhow::Result<usize>;
    async fn insert_returning<M>(&self, query: InsertQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel;
    /// An insert that updates the rows it collides with, from
    /// `on_conflict_do_update(...)`.
    async fn upsert(&self, _query: UpsertQuery) -> anyhow::Result<usize> {
        anyhow::bail!("this executor does not support on_conflict_do_update(...)")
    }
    async fn update(&self, query: UpdateQuery) -> anyhow::Result<usize>;
    async fn update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel;
    async fn atomic_update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel;
    async fn delete(&self, query: DeleteQuery) -> anyhow::Result<usize>;
    async fn delete_returning<M>(&self, query: DeleteQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel;
}

/// The writes of one database: what [`MutationExecutor::routed`] gives for
/// a client.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct DatabaseExecutor<'a>(RoutedDatabase<'a>);

/// A client's writes run on the database of their model; called directly,
/// on its only database.
#[async_trait::async_trait]
impl MutationExecutor for DinocoClient {
    fn routed(&self, route: Route) -> anyhow::Result<impl MutationExecutor + Send + '_> {
        Ok(DatabaseExecutor(self.route(route.first())?))
    }

    async fn query<M>(&self, query: FindQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.routed(Route::unrouted())?.query(query).await
    }

    async fn lookup<M>(&self, query: LookupQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.routed(Route::unrouted())?.lookup(query).await
    }

    async fn insert(&self, query: InsertQuery) -> anyhow::Result<usize> {
        self.routed(Route::unrouted())?.insert(query).await
    }

    async fn upsert(&self, query: UpsertQuery) -> anyhow::Result<usize> {
        self.routed(Route::unrouted())?.upsert(query).await
    }

    async fn insert_returning<M>(&self, query: InsertQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.routed(Route::unrouted())?.insert_returning(query).await
    }

    async fn update(&self, query: UpdateQuery) -> anyhow::Result<usize> {
        self.routed(Route::unrouted())?.update(query).await
    }

    async fn update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.routed(Route::unrouted())?.update_returning(query).await
    }

    async fn atomic_update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.routed(Route::unrouted())?.atomic_update_returning(query).await
    }

    async fn delete(&self, query: DeleteQuery) -> anyhow::Result<usize> {
        self.routed(Route::unrouted())?.delete(query).await
    }

    async fn delete_returning<M>(&self, query: DeleteQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.routed(Route::unrouted())?.delete_returning(query).await
    }
}

#[async_trait::async_trait]
impl MutationExecutor for DatabaseExecutor<'_> {
    fn routed(&self, _route: Route) -> anyhow::Result<impl MutationExecutor + Send + '_> {
        Ok(*self)
    }

    async fn query<M>(&self, query: FindQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_rows(
            observer.as_ref(),
            RowCountKind::Find,
            query.from,
            query,
            |compiler, query| compiler.compile_find_query(query),
            |query| self.0.run(query, |database, query| database.backend().query(query)),
            Vec::len,
        )
        .await
    }

    async fn lookup<M>(&self, query: LookupQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_rows(
            observer.as_ref(),
            RowCountKind::Find,
            query.table,
            query,
            |compiler, query| compiler.compile_lookup_query(query),
            |query| self.0.run(query, |database, query| database.backend().lookup(query)),
            Vec::len,
        )
        .await
    }

    async fn insert(&self, query: InsertQuery) -> anyhow::Result<usize> {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_insert(observer.as_ref(), query, |query| {
            self.0.run(query, |database, query| database.backend().insert(query))
        })
        .await
    }

    async fn upsert(&self, query: UpsertQuery) -> anyhow::Result<usize> {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_upsert(observer.as_ref(), query, |query| {
            self.0.run(query, |database, query| database.backend().upsert(query))
        })
        .await
    }

    async fn insert_returning<M>(&self, query: InsertQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_insert(observer.as_ref(), query, |query| {
            self.0.run(query, |database, query| database.backend().insert_returning(query))
        })
        .await
    }

    async fn update(&self, query: UpdateQuery) -> anyhow::Result<usize> {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_rows(
            observer.as_ref(),
            RowCountKind::Update,
            query.table,
            query,
            |compiler, query| compiler.compile_update_query(query),
            |query| self.0.run(query, |database, query| database.backend().update(query)),
            |affected| *affected,
        )
        .await
    }

    async fn update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_rows(
            observer.as_ref(),
            RowCountKind::Update,
            query.table,
            query,
            |compiler, query| compiler.compile_update_query(query),
            |query| self.0.run(query, |database, query| database.backend().update_returning(query)),
            Vec::len,
        )
        .await
    }

    async fn atomic_update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_rows(
            observer.as_ref(),
            RowCountKind::Update,
            query.table,
            query,
            |compiler, query| compiler.compile_update_query(query),
            |query| self.0.run(query, |database, query| database.backend().atomic_update_returning(query)),
            Vec::len,
        )
        .await
    }

    async fn delete(&self, query: DeleteQuery) -> anyhow::Result<usize> {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_rows(
            observer.as_ref(),
            RowCountKind::Delete,
            query.table,
            query,
            |compiler, query| compiler.compile_delete_query(query),
            |query| self.0.run(query, |database, query| database.backend().delete(query)),
            |affected| *affected,
        )
        .await
    }

    async fn delete_returning<M>(&self, query: DeleteQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        let observer = Observer::for_database(self.0.client, self.0.database);
        observe_rows(
            observer.as_ref(),
            RowCountKind::Delete,
            query.table,
            query,
            |compiler, query| compiler.compile_delete_query(query),
            |query| self.0.run(query, |database, query| database.backend().delete_returning(query)),
            Vec::len,
        )
        .await
    }
}

#[async_trait::async_trait]
impl<T> MutationExecutor for &T
where
    T: MutationExecutor + Send + Sync,
{
    fn routed(&self, route: Route) -> anyhow::Result<impl MutationExecutor + Send + '_> {
        (**self).routed(route)
    }

    async fn query<M>(&self, query: FindQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).query(query).await
    }

    async fn lookup<M>(&self, query: LookupQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).lookup(query).await
    }

    async fn insert(&self, query: InsertQuery) -> anyhow::Result<usize> {
        (**self).insert(query).await
    }

    async fn upsert(&self, query: UpsertQuery) -> anyhow::Result<usize> {
        (**self).upsert(query).await
    }

    async fn insert_returning<M>(&self, query: InsertQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).insert_returning(query).await
    }

    async fn update(&self, query: UpdateQuery) -> anyhow::Result<usize> {
        (**self).update(query).await
    }

    async fn update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).update_returning(query).await
    }

    async fn atomic_update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).atomic_update_returning(query).await
    }

    async fn delete(&self, query: DeleteQuery) -> anyhow::Result<usize> {
        (**self).delete(query).await
    }

    async fn delete_returning<M>(&self, query: DeleteQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).delete_returning(query).await
    }
}

#[async_trait::async_trait]
impl<T> MutationExecutor for Arc<T>
where
    T: MutationExecutor + Send + Sync,
{
    fn routed(&self, route: Route) -> anyhow::Result<impl MutationExecutor + Send + '_> {
        (**self).routed(route)
    }

    async fn query<M>(&self, query: FindQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).query(query).await
    }

    async fn lookup<M>(&self, query: LookupQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).lookup(query).await
    }

    async fn insert(&self, query: InsertQuery) -> anyhow::Result<usize> {
        (**self).insert(query).await
    }

    async fn upsert(&self, query: UpsertQuery) -> anyhow::Result<usize> {
        (**self).upsert(query).await
    }

    async fn insert_returning<M>(&self, query: InsertQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).insert_returning(query).await
    }

    async fn update(&self, query: UpdateQuery) -> anyhow::Result<usize> {
        (**self).update(query).await
    }

    async fn update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).update_returning(query).await
    }

    async fn atomic_update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).atomic_update_returning(query).await
    }

    async fn delete(&self, query: DeleteQuery) -> anyhow::Result<usize> {
        (**self).delete(query).await
    }

    async fn delete_returning<M>(&self, query: DeleteQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        (**self).delete_returning(query).await
    }
}

#[async_trait::async_trait]
impl MutationExecutor for TransactionExecutor {
    fn routed(&self, _route: Route) -> anyhow::Result<impl MutationExecutor + Send + '_> {
        Ok(self)
    }

    async fn query<M>(&self, query: FindQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.execute(TransactionCommand::find_many::<M>(query)).await
    }

    async fn lookup<M>(&self, query: LookupQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.execute(TransactionCommand::lookup::<M>(query)).await
    }

    async fn insert(&self, query: InsertQuery) -> anyhow::Result<usize> {
        self.execute(TransactionCommand::insert(query)).await
    }

    async fn upsert(&self, query: UpsertQuery) -> anyhow::Result<usize> {
        self.execute(TransactionCommand::upsert(query)).await
    }

    async fn insert_returning<M>(&self, mut query: InsertQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        if self.is_mysql() {
            let returning = query
                .returning
                .take()
                .ok_or_else(|| anyhow::anyhow!("MySQL insert returning fallback requires a returning projection."))?;
            let id_index = query
                .fields
                .iter()
                .position(|field| *field == "id")
                .ok_or_else(|| anyhow::anyhow!("MySQL insert returning fallback requires an `id` field."))?;
            let ids = query.rows.iter().map(|row| row[id_index].clone()).collect::<Vec<_>>();
            let table = query.table;

            self.execute::<usize>(TransactionCommand::insert(query)).await?;

            return self
                .execute(TransactionCommand::find_many::<M>(FindQuery {
                    fields: returning,
                    from: table,
                    conditions: vec![dinoco_engine::FindWhere::Batch("id", ids)],
                    limit: -1,
                    skip: -1,
                    order_by: OrderByList::None,
                }))
                .await;
        }

        self.execute(TransactionCommand::insert_returning_many::<M>(query)).await
    }

    async fn update(&self, query: UpdateQuery) -> anyhow::Result<usize> {
        self.execute(TransactionCommand::update(query)).await
    }

    async fn update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.execute(TransactionCommand::update_returning::<M>(query)).await
    }

    async fn atomic_update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.execute(TransactionCommand::atomic_update_returning::<M>(query)).await
    }

    async fn delete(&self, query: DeleteQuery) -> anyhow::Result<usize> {
        self.execute(TransactionCommand::delete(query)).await
    }

    async fn delete_returning<M>(&self, query: DeleteQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.execute(TransactionCommand::delete_returning::<M>(query)).await
    }
}

/// The statements of a transaction, reported to the hooks of the client
/// that opened it. Inherent methods, not a `MutationExecutor` impl: the
/// closure context calls them from its own trait futures, which are boxed
/// already, so a query is not boxed twice.
impl TransactionTarget {
    async fn query<M>(&self, query: FindQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Find,
            query.from,
            query,
            |compiler, query| compiler.compile_find_query(query),
            |query| self.executor.query(query),
            Vec::len,
        )
        .await
    }

    async fn lookup<M>(&self, query: LookupQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Find,
            query.table,
            query,
            |compiler, query| compiler.compile_lookup_query(query),
            |query| self.executor.lookup(query),
            Vec::len,
        )
        .await
    }

    async fn insert(&self, query: InsertQuery) -> anyhow::Result<usize> {
        observe_insert(self.observer.as_ref(), query, |query| self.executor.insert(query)).await
    }

    async fn upsert(&self, query: UpsertQuery) -> anyhow::Result<usize> {
        observe_upsert(self.observer.as_ref(), query, |query| self.executor.upsert(query)).await
    }

    async fn insert_returning<M>(&self, query: InsertQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        observe_insert(self.observer.as_ref(), query, |query| self.executor.insert_returning(query)).await
    }

    async fn update(&self, query: UpdateQuery) -> anyhow::Result<usize> {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Update,
            query.table,
            query,
            |compiler, query| compiler.compile_update_query(query),
            |query| self.executor.update(query),
            |affected| *affected,
        )
        .await
    }

    async fn update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Update,
            query.table,
            query,
            |compiler, query| compiler.compile_update_query(query),
            |query| self.executor.update_returning(query),
            Vec::len,
        )
        .await
    }

    async fn atomic_update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Update,
            query.table,
            query,
            |compiler, query| compiler.compile_update_query(query),
            |query| self.executor.atomic_update_returning(query),
            Vec::len,
        )
        .await
    }

    async fn delete(&self, query: DeleteQuery) -> anyhow::Result<usize> {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Delete,
            query.table,
            query,
            |compiler, query| compiler.compile_delete_query(query),
            |query| self.executor.delete(query),
            |affected| *affected,
        )
        .await
    }

    async fn delete_returning<M>(&self, query: DeleteQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        observe_rows(
            self.observer.as_ref(),
            RowCountKind::Delete,
            query.table,
            query,
            |compiler, query| compiler.compile_delete_query(query),
            |query| self.executor.delete_returning(query),
            Vec::len,
        )
        .await
    }
}

/// Runs on the transaction of the closure it was handed to, on the part of
/// the database each query's model lives in.
#[async_trait::async_trait]
impl MutationExecutor for TransactionContext {
    fn routed(&self, route: Route) -> anyhow::Result<impl MutationExecutor + Send + '_> {
        // Writes run on the first of the model's databases, like a client's.
        transaction_target(route.first()).map(RoutedTransaction)
    }

    async fn query<M>(&self, query: FindQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        transaction_target(Route::unrouted())?.query(query).await
    }

    async fn lookup<M>(&self, query: LookupQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        transaction_target(Route::unrouted())?.lookup(query).await
    }

    async fn insert(&self, query: InsertQuery) -> anyhow::Result<usize> {
        transaction_target(Route::unrouted())?.insert(query).await
    }

    async fn upsert(&self, query: UpsertQuery) -> anyhow::Result<usize> {
        transaction_target(Route::unrouted())?.upsert(query).await
    }

    async fn insert_returning<M>(&self, query: InsertQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        transaction_target(Route::unrouted())?.insert_returning(query).await
    }

    async fn update(&self, query: UpdateQuery) -> anyhow::Result<usize> {
        transaction_target(Route::unrouted())?.update(query).await
    }

    async fn update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        transaction_target(Route::unrouted())?.update_returning(query).await
    }

    async fn atomic_update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        transaction_target(Route::unrouted())?.atomic_update_returning(query).await
    }

    async fn delete(&self, query: DeleteQuery) -> anyhow::Result<usize> {
        transaction_target(Route::unrouted())?.delete(query).await
    }

    async fn delete_returning<M>(&self, query: DeleteQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        transaction_target(Route::unrouted())?.delete_returning(query).await
    }
}

/// One database's part of the running transaction: what
/// [`MutationExecutor::routed`] gives for the closure context.
struct RoutedTransaction(TransactionTarget);

#[async_trait::async_trait]
impl MutationExecutor for RoutedTransaction {
    fn routed(&self, _route: Route) -> anyhow::Result<impl MutationExecutor + Send + '_> {
        Ok(self)
    }

    async fn query<M>(&self, query: FindQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.0.query(query).await
    }

    async fn lookup<M>(&self, query: LookupQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.0.lookup(query).await
    }

    async fn insert(&self, query: InsertQuery) -> anyhow::Result<usize> {
        self.0.insert(query).await
    }

    async fn upsert(&self, query: UpsertQuery) -> anyhow::Result<usize> {
        self.0.upsert(query).await
    }

    async fn insert_returning<M>(&self, query: InsertQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.0.insert_returning(query).await
    }

    async fn update(&self, query: UpdateQuery) -> anyhow::Result<usize> {
        self.0.update(query).await
    }

    async fn update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.0.update_returning(query).await
    }

    async fn atomic_update_returning<M>(&self, query: UpdateQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.0.atomic_update_returning(query).await
    }

    async fn delete(&self, query: DeleteQuery) -> anyhow::Result<usize> {
        self.0.delete(query).await
    }

    async fn delete_returning<M>(&self, query: DeleteQuery) -> anyhow::Result<Vec<M>>
    where
        M: DinocoRowModel,
    {
        self.0.delete_returning(query).await
    }
}

/// The part of the running transaction a query of `route` runs on.
pub(crate) fn transaction_target(route: Route) -> anyhow::Result<TransactionTarget> {
    ACTIVE_TRANSACTION.try_with(|active| active.target(route).cloned()).map_err(|_| outside_closure())?
}

/// [`transaction_target`]'s executor alone, without cloning its hooks.
pub(crate) fn transaction_executor(route: Route) -> anyhow::Result<TransactionExecutor> {
    ACTIVE_TRANSACTION
        .try_with(|active| active.target(route).map(|target| target.executor.clone()))
        .map_err(|_| outside_closure())?
}

fn outside_closure() -> anyhow::Error {
    anyhow::anyhow!("transaction context used outside its transaction closure")
}

/// Runs `callback` inside a database transaction, committing when it returns
/// `Ok` and rolling back when it returns `Err`.
///
/// The closure returns `anyhow::Result<T>`; Dinoco's operation errors keep
/// their variant in the returned `TransactionError`, and any other error
/// becomes `TransactionError::Operation`. To roll back with an error type of
/// your own, use [`transaction_with_error`].
///
/// On a client with several databases, each query runs on its model's
/// database, and the transaction covers every database the closure touches:
/// it begins on each at its first query there and, when the closure
/// returns `Ok`, commits them all in two phases (each prepares, then each
/// commits) or rolls them all back. A closure that touches one database
/// commits it like any other transaction.
pub async fn transaction<T, F, Fut>(client: &DinocoClient, callback: F) -> Result<T, TransactionError>
where
    F: FnOnce(TransactionContext) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    // `map_err` keeps the closure's future once; an `async move` block
    // awaiting it would hold it twice (captured, then being awaited).
    run_transaction(client, |tx| callback(tx).map_err(TransactionError::from_operation)).await
}

/// Like [`transaction`], with a custom error type `E`.
///
/// The closure returns `Result<T, TransactionError<E>>`: `?` converts
/// Dinoco's operation errors (and any `anyhow::Error`) into their variant,
/// and `Err(TransactionError::Custom(error))` aborts with a domain error of
/// type `E` that the caller matches like the others. `E` comes first so it
/// can be named at the call,
/// `transaction_with_error::<RuntimeError, _>(&client, |tx| async move { ... })`,
/// with `_` for the success type.
pub async fn transaction_with_error<E, T>(
    client: &DinocoClient,
    callback: impl AsyncFnOnce(TransactionContext) -> Result<T, TransactionError<E>>,
) -> Result<T, TransactionError<E>> {
    run_transaction(client, |tx| callback(tx)).await
}

async fn run_transaction<T, E, F, Fut>(client: &DinocoClient, callback: F) -> Result<T, TransactionError<E>>
where
    F: FnOnce(TransactionContext) -> Fut,
    Fut: std::future::Future<Output = Result<T, TransactionError<E>>>,
{
    let active = ActiveTransaction::begin(client).await?;
    let operation = ACTIVE_TRANSACTION.scope(Arc::clone(&active), callback(TransactionContext)).await;

    active.finish(operation).await
}

fn begin_failed<E>(error: anyhow::Error) -> TransactionError<E> {
    TransactionError::Begin(DatabaseError::new(error))
}

/// Commits after `Ok` and rolls back after `Err`.
///
/// Not an `async fn` matching on the closure's result: that result would stay
/// in the transaction's future next to the value moved out of it, and being
/// live across both the commit and the rollback, it would take room in every
/// state of that future, including while the closure runs. Here it moves into
/// the commit or rollback future once.
fn finish_transaction<T, E>(
    executor: TransactionExecutor,
    operation: Result<T, TransactionError<E>>,
) -> impl std::future::Future<Output = Result<T, TransactionError<E>>> {
    match operation {
        Ok(value) => Either::Left(
            executor
                .commit()
                .map_err(|error| TransactionError::Commit(DatabaseError::new(error)))
                .map_ok(move |()| value),
        ),
        Err(source) => Either::Right(
            executor
                .rollback()
                .map(move |rolled_back| match rolled_back {
                    Ok(()) => source,
                    Err(error) => TransactionError::RollbackFailed {
                        source: Box::new(source),
                        rollback_error: DatabaseError::new(error),
                    },
                })
                .map(Err),
        ),
    }
}
