//! [`DinocoClient`]: the databases an application talks to.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use dinoco_engine::{Backend, DinocoEntity, QueryHooks, is_connection_error};
use futures_util::future::Either;

/// Names one of a client's databases: the generated `Database` enum, or a
/// `&str` with the name of its `database` block.
pub trait DatabaseName {
    fn database_name(&self) -> &str;
}

impl DatabaseName for &str {
    fn database_name(&self) -> &str {
        self
    }
}

impl DatabaseName for String {
    fn database_name(&self) -> &str {
        self
    }
}

impl DatabaseName for &String {
    fn database_name(&self) -> &str {
        self
    }
}

/// One database of a [`DinocoClient`]: the connection to its primary, its
/// read replicas, and the database that takes over when it can't be
/// reached.
pub struct DatabaseClient {
    name: String,
    backend: Backend,
    read_replicas: Vec<Backend>,
    read_replica_index: AtomicUsize,
    replication_url: Option<String>,
    fallback: Option<Box<DatabaseClient>>,
}

impl DatabaseClient {
    /// A database named like its `database` block in `schema.dinoco`.
    pub fn new(name: impl Into<String>, backend: Backend) -> Self {
        Self {
            name: name.into(),
            backend,
            read_replicas: Vec::new(),
            read_replica_index: AtomicUsize::new(0),
            replication_url: None,
            fallback: None,
        }
    }

    pub fn with_read_replicas(mut self, read_replicas: Vec<Backend>) -> Self {
        self.read_replicas = read_replicas;
        self
    }

    /// The URL `dinoco::watch` connects to, as the replication user the CLI
    /// creates for the database's `replication_url`. Without it, watches
    /// connect with the primary URL, whose user then needs replication
    /// privileges.
    pub fn with_replication_url(mut self, url: impl Into<String>) -> Self {
        self.replication_url = Some(url.into());
        self
    }

    /// The database a query moves to when this one can't be reached: the
    /// database's `fallback` in `schema.dinoco`. Queries use it only when the
    /// client enables it ([`DinocoClient::enable_fallback_automatic`]) or the
    /// query asks for it (`.with_fallback()`).
    pub fn with_fallback(mut self, fallback: DatabaseClient) -> Self {
        self.fallback = Some(Box::new(fallback));
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The connection to the primary, where every write runs.
    pub fn backend(&self) -> &Backend {
        &self.backend
    }

    pub fn read_replicas(&self) -> &[Backend] {
        &self.read_replicas
    }

    /// See [`with_replication_url`](Self::with_replication_url).
    pub fn replication_url(&self) -> Option<&str> {
        self.replication_url.as_deref()
    }

    pub fn fallback(&self) -> Option<&DatabaseClient> {
        self.fallback.as_deref()
    }

    /// Where a read runs: the primary when asked, or when there are no
    /// replicas; otherwise the next replica, round-robin.
    pub fn read_backend(&self, primary: bool) -> &Backend {
        if primary || self.read_replicas.is_empty() {
            return &self.backend;
        }

        let index = self.read_replica_index.fetch_add(1, Ordering::Relaxed) % self.read_replicas.len();

        &self.read_replicas[index]
    }

    fn set_logger(&mut self, enabled: bool) {
        self.backend.set_logger(enabled);
        for replica in &mut self.read_replicas {
            replica.set_logger(enabled);
        }
        if let Some(fallback) = &mut self.fallback {
            fallback.set_logger(enabled);
        }
    }
}

/// The connected databases of an application. The generated
/// `dinoco::connect()` builds one with every database of the workspace;
/// each query runs on the database of its model.
pub struct DinocoClient {
    databases: Vec<DatabaseClient>,
    fallback_automatic: AtomicBool,
    hooks: RwLock<Option<Arc<QueryHooks>>>,
}

impl DinocoClient {
    /// A client with one database.
    pub fn new(backend: Backend) -> Self {
        Self::from_databases(vec![DatabaseClient::new("", backend)])
    }

    /// A client with several databases. Models name the database they live
    /// in, which must be one of these.
    ///
    /// # Panics
    ///
    /// When `databases` is empty.
    pub fn from_databases(databases: Vec<DatabaseClient>) -> Self {
        assert!(!databases.is_empty(), "a DinocoClient needs at least one database");
        Self { databases, fallback_automatic: AtomicBool::new(false), hooks: RwLock::new(None) }
    }

    /// Read replicas of the client's first database.
    pub fn with_read_replicas(mut self, read_replicas: Vec<Backend>) -> Self {
        self.databases[0].read_replicas = read_replicas;
        self
    }

    /// The replication URL of the client's first database. See
    /// [`DatabaseClient::with_replication_url`].
    pub fn with_replication_url(mut self, url: impl Into<String>) -> Self {
        self.databases[0].replication_url = Some(url.into());
        self
    }

    /// The fallback of the client's first database. See
    /// [`DatabaseClient::with_fallback`].
    pub fn with_fallback(mut self, fallback: DatabaseClient) -> Self {
        self.databases[0].fallback = Some(Box::new(fallback));
        self
    }

    /// Prints the SQL and parameters of every query, on every database.
    pub fn with_logger(mut self, enabled: bool) -> Self {
        for database in &mut self.databases {
            database.set_logger(enabled);
        }
        self
    }

    /// The replication URL of the client's first database.
    pub fn replication_url(&self) -> Option<&str> {
        self.databases[0].replication_url()
    }

    pub fn databases(&self) -> &[DatabaseClient] {
        &self.databases
    }

    pub(crate) fn database_named(&self, name: &str) -> Option<&DatabaseClient> {
        self.databases.iter().find(|database| database.name == name)
    }

    /// From now on, a query whose database can't be reached (it is down, the
    /// connection dropped or timed out, or the pool has none left) runs again
    /// on that database's fallback, when it has one. Errors of the query
    /// itself, such as a unique violation, never move to the fallback.
    ///
    /// Without it, a query opts in on its own with `.with_fallback()`.
    pub fn enable_fallback_automatic(&self) {
        self.fallback_automatic.store(true, Ordering::Relaxed);
    }

    /// Stops [`enable_fallback_automatic`](Self::enable_fallback_automatic).
    pub fn disable_fallback_automatic(&self) {
        self.fallback_automatic.store(false, Ordering::Relaxed);
    }

    pub fn is_fallback_automatic(&self) -> bool {
        self.fallback_automatic.load(Ordering::Relaxed)
    }

    /// Hooks installed by `dinoco::setup_test_methods::<M>`, if any.
    pub fn query_hooks(&self) -> Option<Arc<QueryHooks>> {
        self.hooks.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    pub fn set_query_hooks(&self, hooks: QueryHooks) {
        let hooks = (!hooks.is_empty()).then(|| Arc::new(hooks));
        *self.hooks.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = hooks;
    }

    /// The database a query of `route` runs on: the first of the model's
    /// databases this client connects to, with the ones after it to move on
    /// to when it can't be reached. A model that names none runs on the
    /// client's only database, and every model runs on the only database of
    /// a client built with [`DinocoClient::new`].
    pub(crate) fn route(&self, route: Route) -> anyhow::Result<RoutedDatabase<'_>> {
        let (database, next): (_, &'static [&'static str]) = match (route.databases, self.databases.as_slice()) {
            ([], [only]) => (only, &[]),
            (_, [only]) if only.name.is_empty() => (only, &[]),
            ([], databases) => anyhow::bail!(
                "`{}` names no database, and this client connects to several ({}); regenerate the models with \
                 `dinoco models generate`",
                route.model(),
                names(databases)
            ),
            (names_of_model, databases) => {
                let found = names_of_model
                    .iter()
                    .enumerate()
                    .find_map(|(index, name)| self.database_named(name).map(|database| (database, index)));
                match found {
                    Some((database, index)) => (database, &names_of_model[index + 1..]),
                    None => anyhow::bail!(
                        "`{}` lives in {}, which this client doesn't connect to (it connects to {})",
                        route.model(),
                        names_of_model
                            .iter()
                            .map(|name| format!("database `{name}`"))
                            .collect::<Vec<_>>()
                            .join(" and "),
                        names(databases)
                    ),
                }
            }
        };
        Ok(RoutedDatabase { client: self, database, next, fallback: route.fallback || self.is_fallback_automatic() })
    }
}

fn names(databases: &[DatabaseClient]) -> String {
    databases.iter().map(|database| format!("`{}`", database.name)).collect::<Vec<_>>().join(", ")
}

/// Which databases a query of one model may run on, and whether it may
/// move to their fallback. Builders compute it once, so every query of one
/// operation (its includes, its nested writes) runs on the same database.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct Route {
    databases: &'static [&'static str],
    model: &'static str,
    fallback: bool,
}

impl Route {
    pub fn of<M: DinocoEntity>(fallback: bool) -> Self {
        Self { databases: M::DATABASES, model: std::any::type_name::<M>(), fallback }
    }

    /// A query that names no model: it runs on the client's only database.
    pub(crate) fn unrouted() -> Self {
        Self { databases: &[], model: "query", fallback: false }
    }

    /// How many databases a read tries in turn: more than one for a model
    /// several databases declare.
    pub(crate) fn attempts(self) -> usize {
        self.databases.len().max(1)
    }

    /// Only the `index`-th database, for one attempt of a read.
    pub(crate) fn nth(self, index: usize) -> Self {
        match self.databases.get(index..=index) {
            Some(databases) => Self { databases, ..self },
            None => self,
        }
    }

    /// Only the first database: where writes run.
    pub(crate) fn first(self) -> Self {
        self.nth(0)
    }

    pub(crate) fn databases(self) -> &'static [&'static str] {
        self.databases
    }

    pub(crate) fn model(self) -> &'static str {
        self.model.rsplit("::").next().unwrap_or(self.model)
    }
}

/// The database a query runs on, and where it moves when that database
/// can't be reached.
#[derive(Clone, Copy)]
pub(crate) struct RoutedDatabase<'a> {
    pub client: &'a DinocoClient,
    pub database: &'a DatabaseClient,
    /// The other databases of a model several databases declare, tried in
    /// turn; empty for writes, which run on the first.
    pub next: &'static [&'static str],
    /// Whether a database moves to its fallback: `.with_fallback()` or
    /// `enable_fallback_automatic()`.
    pub fallback: bool,
}

impl<'a> RoutedDatabase<'a> {
    /// Runs `run` on the database. When it can't be reached, runs it again
    /// on its fallback (if allowed and declared), then on each of the next
    /// databases and their fallbacks, until one answers. With nowhere to
    /// move, the future is `run`'s own, so the common path carries no retry
    /// state.
    pub fn run<Q, T, F, Fut>(self, query: Q, run: F) -> impl Future<Output = anyhow::Result<T>> + Send + 'a
    where
        Q: Clone + Send + 'a,
        T: Send + 'a,
        F: Fn(&'a DatabaseClient, Q) -> Fut + Send + 'a,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'a,
    {
        let RoutedDatabase { client, database, next, fallback } = self;
        if next.is_empty() && !(fallback && database.fallback().is_some()) {
            return Either::Left(run(database, query));
        }

        // Rare path: the databases to try, in order, each followed by its
        // fallback when allowed.
        let mut candidates = Vec::with_capacity(2 * (next.len() + 1));
        for database in std::iter::once(database).chain(next.iter().filter_map(|name| client.database_named(name))) {
            candidates.push(database);
            if let Some(fallback) = database.fallback().filter(|_| fallback) {
                candidates.push(fallback);
            }
        }

        Either::Right(Box::pin(async move {
            let mut result = run(candidates[0], query.clone()).await;
            for &candidate in &candidates[1..] {
                if !matches!(&result, Err(error) if is_connection_error(error)) {
                    break;
                }
                result = run(candidate, query.clone()).await;
            }
            result
        }))
    }
}
