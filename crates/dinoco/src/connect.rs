//! The builder the generated `dinoco::connect()` returns.

use std::future::{Future, IntoFuture};
use std::pin::Pin;

use dinoco_engine::Backend;

use crate::{DatabaseClient, DatabaseName, DinocoClient, TestAmbient};

/// How one database of `schema.dinoco` connects, as the generated
/// `connect()` passes it to [`Connect`]. URLs are the names of the
/// environment variables that hold them.
#[doc(hidden)]
#[derive(Debug)]
pub struct DatabaseSpec {
    pub name: &'static str,
    /// `postgresql`, `mysql` or `sqlite`.
    pub kind: &'static str,
    /// `direct` or `pgbouncer`, for PostgreSQL.
    pub connection: &'static str,
    pub database_url: &'static str,
    pub replication_url: Option<&'static str>,
    pub read_replicas: &'static [&'static str],
    pub fallback: Option<&'static DatabaseSpec>,
}

impl DatabaseSpec {
    fn is_postgres_direct(&self) -> bool {
        self.kind == "postgresql" && self.connection != "pgbouncer"
    }

    fn env(&self, variable: &str, setting: &str) -> anyhow::Result<String> {
        std::env::var(variable).map_err(|_| {
            anyhow::anyhow!("the environment variable `{variable}` ({setting} of database `{}`) is not set", self.name)
        })
    }
}

/// The pool of one database, set with [`Connect::database`].
///
/// Both sizes apply to PostgreSQL direct connections, the ones Dinoco pools
/// itself: PgBouncer pools on its side, and MySQL and SQLite take their pool
/// settings from the URL.
#[derive(Debug, Clone, Copy, Default)]
pub struct DatabaseOptions {
    min_connections: Option<usize>,
    max_connections: Option<usize>,
}

impl DatabaseOptions {
    /// The connections the pool opens at startup and keeps open (default 2).
    pub fn min_connections(mut self, connections: usize) -> Self {
        self.min_connections = Some(connections);
        self
    }

    /// The most connections the pool opens at once (default 10).
    pub fn max_connections(mut self, connections: usize) -> Self {
        self.max_connections = Some(connections);
        self
    }

    fn is_empty(&self) -> bool {
        self.min_connections.is_none() && self.max_connections.is_none()
    }

    /// These options, with `defaults` where these set nothing.
    fn or(self, defaults: Self) -> Self {
        Self {
            min_connections: self.min_connections.or(defaults.min_connections),
            max_connections: self.max_connections.or(defaults.max_connections),
        }
    }
}

/// Connects every database of the workspace the models were generated for:
/// what the generated `dinoco::connect()` returns. Await it for the client.
///
/// ```ignore
/// let client = dinoco::connect().max_connections(20).min_connections(5).with_logger(true).await?;
///
/// // One database with a pool of its own:
/// let client = dinoco::connect()
///     .database(dinoco::Database::Billing, |pool| pool.max_connections(50))
///     .await?;
/// ```
///
/// A database with a `fallback` connects it too. When such a database (or
/// the fallback itself) can't be reached at startup, the application starts
/// anyway: its pool connects on first use, and queries allowed to move go to
/// the fallback until it is back.
#[must_use = "a connect builder does nothing until it is awaited"]
pub struct Connect {
    databases: &'static [DatabaseSpec],
    pool: DatabaseOptions,
    pools: Vec<(String, DatabaseOptions)>,
    logger: bool,
    test_ambient: Option<TestAmbient>,
}

impl Connect {
    #[doc(hidden)]
    pub fn new(databases: &'static [DatabaseSpec]) -> Self {
        Self { databases, pool: DatabaseOptions::default(), pools: Vec::new(), logger: false, test_ambient: None }
    }

    /// Creates `ambient` instead of connecting: what `connect()` does when the
    /// crate is compiled for its own tests.
    #[doc(hidden)]
    pub fn test_ambient(mut self, ambient: TestAmbient) -> Self {
        self.test_ambient = Some(ambient);
        self
    }

    /// The connections each pool opens at startup and keeps open, on every
    /// PostgreSQL database connected directly (default 2).
    pub fn min_connections(mut self, connections: usize) -> Self {
        self.pool.min_connections = Some(connections);
        self
    }

    /// The most connections each pool opens at once, on every PostgreSQL
    /// database connected directly (default 10).
    pub fn max_connections(mut self, connections: usize) -> Self {
        self.pool.max_connections = Some(connections);
        self
    }

    /// The pool of one database, over the sizes set for every database. The
    /// database must connect to PostgreSQL directly; its fallback uses the
    /// same sizes.
    pub fn database(
        mut self,
        name: impl DatabaseName,
        options: impl FnOnce(DatabaseOptions) -> DatabaseOptions,
    ) -> Self {
        let options = options(DatabaseOptions::default());
        self.pools.push((name.database_name().to_owned(), options));
        self
    }

    /// Prints the SQL and parameters of every query, on every database.
    pub fn with_logger(mut self, enabled: bool) -> Self {
        self.logger = enabled;
        self
    }

    async fn connect(self) -> anyhow::Result<DinocoClient> {
        if let Some(ambient) = self.test_ambient {
            return ambient.with_logger(self.logger).create().await;
        }

        for (name, options) in &self.pools {
            let Some(spec) = self.databases.iter().find(|spec| spec.name == name) else {
                anyhow::bail!(
                    "`connect().database(\"{name}\", ...)`: the workspace has no database `{name}` (it has {})",
                    self.databases.iter().map(|spec| format!("`{}`", spec.name)).collect::<Vec<_>>().join(", ")
                );
            };
            if !spec.is_postgres_direct() && !options.is_empty() {
                anyhow::bail!(
                    "`connect().database(\"{name}\", ...)`: min_connections and max_connections size the pools of \
                     PostgreSQL direct connections, and database `{name}` connects to {}",
                    if spec.kind == "postgresql" { "PgBouncer" } else { spec.kind }
                );
            }
        }

        let mut clients = Vec::with_capacity(self.databases.len());
        for spec in self.databases {
            let pool = self
                .pools
                .iter()
                .rev()
                .find(|(name, _)| name == spec.name)
                .map_or(self.pool, |(_, pool)| pool.or(self.pool));
            let fallback = match spec.fallback {
                Some(fallback) => Some(connect_database(fallback, pool, true).await?),
                None => None,
            };
            let database = connect_database(spec, pool, fallback.is_some()).await?;
            clients.push(match fallback {
                Some(fallback) => database.with_fallback(fallback),
                None => database,
            });
        }

        Ok(DinocoClient::from_databases(clients).with_logger(self.logger))
    }
}

impl IntoFuture for Connect {
    type Output = anyhow::Result<DinocoClient>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.connect())
    }
}

/// One database, its read replicas and its replication URL. `standby`: it
/// may start unreachable (it has a fallback, or is one).
async fn connect_database(spec: &DatabaseSpec, pool: DatabaseOptions, standby: bool) -> anyhow::Result<DatabaseClient> {
    let url = spec.env(spec.database_url, "the database_url")?;
    let mut database = DatabaseClient::new(
        spec.name,
        connect_backend(spec.name, spec.kind, spec.connection, url, pool, standby).await?,
    );

    if !spec.read_replicas.is_empty() {
        let mut replicas = Vec::with_capacity(spec.read_replicas.len());
        for variable in spec.read_replicas {
            let url = spec.env(variable, "a read replica")?;
            replicas.push(connect_backend(spec.name, spec.kind, spec.connection, url, pool, true).await?);
        }
        database = database.with_read_replicas(replicas);
    }

    // `dinoco::watch` connects as the replication user; an application that
    // doesn't watch runs without the variable.
    if let Some(url) = spec.replication_url.and_then(|variable| std::env::var(variable).ok()) {
        database = database.with_replication_url(url);
    }

    Ok(database)
}

/// The connection to a database of kind `kind` at `url`. With `standby`, a
/// PostgreSQL direct pool that can't reach the database at startup is built
/// unconnected instead of failing.
#[cfg_attr(not(feature = "postgres"), allow(unused_variables))]
pub(crate) async fn connect_backend(
    name: &str,
    kind: &str,
    connection: &str,
    url: String,
    pool: DatabaseOptions,
    standby: bool,
) -> anyhow::Result<Backend> {
    Ok(match (kind, connection) {
        #[cfg(feature = "postgres")]
        ("postgresql", "pgbouncer") => Backend::PgBouncer(dinoco_engine::PgBouncerAdapter::new(url).await?),
        #[cfg(feature = "postgres")]
        ("postgresql", _) => {
            use dinoco_engine::{DEFAULT_MAX_CONNECTIONS, DEFAULT_MIN_CONNECTIONS, PostgresAdapter};

            let min = pool.min_connections.unwrap_or(DEFAULT_MIN_CONNECTIONS);
            let max = pool.max_connections.unwrap_or(DEFAULT_MAX_CONNECTIONS.max(min));
            match PostgresAdapter::direct_with_pool(url.clone(), min, max).await {
                Ok(adapter) => Backend::Postgres(adapter),
                Err(error) if standby && dinoco_engine::is_connection_error(&error) => {
                    Backend::Postgres(PostgresAdapter::direct_with_pool_lazy(url, min, max).await?)
                }
                Err(error) => return Err(error.context(format!("failed to connect to database `{name}`"))),
            }
        }
        #[cfg(feature = "mysql")]
        ("mysql", _) => Backend::Mysql(dinoco_engine::MySqlAdapter::new(url)),
        #[cfg(feature = "sqlite")]
        ("sqlite", _) => Backend::Sqlite(
            <dinoco_engine::SqliteAdapter as dinoco_engine::DinocoAdapter>::new(url)
                .await
                .map_err(anyhow::Error::msg)?,
        ),
        (kind, _) => {
            let feature = if kind == "postgresql" { "postgres" } else { kind };
            anyhow::bail!("database `{name}` is {kind}, and the `{feature}` feature of `dinoco` is not enabled")
        }
    })
}
