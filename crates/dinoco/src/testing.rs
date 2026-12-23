use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dinoco_engine::{DatabaseError, DinocoEntity, ExecutedQuery, TableHooks};

use crate::DinocoClient;

/// Creates a client over fresh in-memory SQLite databases, one per database
/// of the project, with every table, index, and foreign key of its models
/// already created: the same client `connect()` would give you, minus the
/// real databases.
///
/// Each call gets its own empty databases, so tests can run in parallel. The
/// project is read from `dinoco/schema.dinoco` relative to the current
/// directory, which is the crate root under `cargo test`. Use
/// [`TestAmbient`] for another path or a workspace.
///
/// ```ignore
/// let client = dinoco::create_test_ambient().await?;
/// dinoco::insert_into::<User>().values(&user).execute(&client).await?;
/// ```
pub async fn create_test_ambient() -> anyhow::Result<DinocoClient> {
    TestAmbient::new().create().await
}

/// Options for [`create_test_ambient`].
#[derive(Debug, Clone)]
pub struct TestAmbient {
    schema_path: PathBuf,
    workspace: Option<String>,
    logger: bool,
}

impl Default for TestAmbient {
    fn default() -> Self {
        Self { schema_path: PathBuf::from("dinoco/schema.dinoco"), workspace: None, logger: false }
    }
}

impl TestAmbient {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the project from `path` instead of `dinoco/schema.dinoco`.
    pub fn schema(mut self, path: impl AsRef<Path>) -> Self {
        self.schema_path = path.as_ref().to_path_buf();
        self
    }

    /// Builds the databases of the named workspace. Without it, a project
    /// with one workspace (or none) builds that one's.
    pub fn workspace(mut self, name: impl Into<String>) -> Self {
        self.workspace = Some(name.into());
        self
    }

    /// Prints the SQL and parameters of every query, like
    /// `connect().with_logger(true)`.
    pub fn with_logger(mut self, enabled: bool) -> Self {
        self.logger = enabled;
        self
    }

    #[cfg(feature = "cli")]
    pub async fn create(self) -> anyhow::Result<DinocoClient> {
        ambient::create(self).await
    }

    /// Without the `cli` feature Dinoco has no schema compiler to build the
    /// tables from, so creating the ambient fails at runtime; generated code
    /// that refers to it keeps compiling.
    #[cfg(not(feature = "cli"))]
    pub async fn create(self) -> anyhow::Result<DinocoClient> {
        anyhow::bail!(
            "dinoco test ambients need the `cli` feature of `dinoco` (enabled by default) to compile `{}`",
            self.schema_path.display()
        )
    }
}

#[cfg(feature = "cli")]
mod ambient {
    use anyhow::Context;
    use dinoco_engine::{Backend, DinocoAdapter, SqliteAdapter};

    use super::TestAmbient;
    use crate::{DatabaseClient, DinocoClient};

    pub(super) async fn create(ambient: TestAmbient) -> anyhow::Result<DinocoClient> {
        let path = ambient.schema_path.display();
        let project = dinoco_compiler::compile_project(&ambient.schema_path)
            .map_err(|error| anyhow::anyhow!(error.to_string()))
            .with_context(|| format!("failed to compile `{path}` for the test ambient"))?;
        let workspaces = project.workspaces().collect::<Vec<_>>();
        let workspace = match (ambient.workspace.as_deref(), workspaces.as_slice()) {
            (Some(name), _) => Some(name),
            (None, [only]) => Some(only.name.as_str()),
            (None, []) => None,
            (None, _) => anyhow::bail!(
                "`{path}` declares several workspaces; pick the test ambient's with \
                 `TestAmbient::new().workspace(\"...\")`"
            ),
        };

        let databases = project.workspace_databases(workspace).map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let mut clients = Vec::with_capacity(databases.len());
        for database in databases {
            let schema =
                project
                    .compile_database(&database.name)
                    .map_err(|error| anyhow::anyhow!(error.to_string()))
                    .with_context(|| format!("failed to compile database `{}` for the test ambient", database.name))?;
            dinoco_cli::schema::validate_schema_relations(&schema)?;

            let adapter = SqliteAdapter::memory().await?;
            // Tables are created in dependency-free order; SQLite checks
            // foreign keys on writes, not when a table references one created
            // later.
            for statement in dinoco_cli::commands::migrate::sqlite_schema_statements(&schema, adapter.clone()) {
                adapter
                    .execute(&statement, &[])
                    .await
                    .with_context(|| format!("failed to create the test schema with `{statement}`"))?;
            }
            clients.push(DatabaseClient::new(database.name.clone(), Backend::Sqlite(adapter)));
        }

        Ok(DinocoClient::from_databases(clients).with_logger(ambient.logger))
    }
}

/// Installs callbacks that run after every operation on `M`'s table, whether
/// it runs on `client` directly, inside a `transaction(...)` closure the
/// client opens, or as a relation loaded by `.includes(...)`.
///
/// Each callback receives the result (`None` when the operation failed), the
/// SQL Dinoco compiled for it, and the error (`None` when it succeeded):
///
/// ```ignore
/// dinoco::setup_test_methods::<User>(&client)
///     .on_insert(|inserted, query, error| {
///         println!("{} {:?} {:?}", query.sql, inserted, error.map(|error| error.constraint()));
///     })
///     .on_update(|affected, query, _| println!("{} changed {affected:?} row(s)", query.table));
///
/// dinoco::remove_test_methods::<User>(&client);
/// ```
///
/// Callbacks of other models are left alone. Calling it again for the same
/// model keeps its existing callbacks, and setting one again replaces it.
pub fn setup_test_methods<M>(client: &DinocoClient) -> TestMethods<'_, M>
where
    M: DinocoEntity,
{
    TestMethods { client, marker: PhantomData }
}

/// Removes every callback installed for `M` by [`setup_test_methods`].
pub fn remove_test_methods<M>(client: &DinocoClient)
where
    M: DinocoEntity,
{
    update_table_hooks(client, M::TABLE_NAME, |hooks| *hooks = TableHooks::default());
}

pub struct TestMethods<'a, M> {
    client: &'a DinocoClient,
    marker: PhantomData<fn() -> M>,
}

impl<M> TestMethods<'_, M>
where
    M: DinocoEntity,
{
    /// After each `INSERT` into `M`'s table (including rows inserted as a
    /// nested relation): the inserted rows as JSON objects keyed by column.
    pub fn on_insert<F>(self, callback: F) -> Self
    where
        F: Fn(Option<&[serde_json::Value]>, &ExecutedQuery, Option<&DatabaseError>) + Send + Sync + 'static,
    {
        self.update(|hooks| hooks.on_insert = Some(Arc::new(callback)))
    }

    /// After each `UPDATE` of `M`'s table: how many rows it changed.
    pub fn on_update<F>(self, callback: F) -> Self
    where
        F: Fn(Option<usize>, &ExecutedQuery, Option<&DatabaseError>) + Send + Sync + 'static,
    {
        self.update(|hooks| hooks.on_update = Some(Arc::new(callback)))
    }

    /// After each `DELETE` from `M`'s table: how many rows it removed.
    pub fn on_delete<F>(self, callback: F) -> Self
    where
        F: Fn(Option<usize>, &ExecutedQuery, Option<&DatabaseError>) + Send + Sync + 'static,
    {
        self.update(|hooks| hooks.on_delete = Some(Arc::new(callback)))
    }

    /// After each `find_first`/`find_many` of `M`, and each time `M` is
    /// loaded through `.includes(...)`: how many rows came back.
    pub fn on_find<F>(self, callback: F) -> Self
    where
        F: Fn(Option<usize>, &ExecutedQuery, Option<&DatabaseError>) + Send + Sync + 'static,
    {
        self.update(|hooks| hooks.on_find = Some(Arc::new(callback)))
    }

    fn update(self, update: impl FnOnce(&mut TableHooks)) -> Self {
        update_table_hooks(self.client, M::TABLE_NAME, update);
        self
    }
}

fn update_table_hooks(client: &DinocoClient, table: &'static str, update: impl FnOnce(&mut TableHooks)) {
    let mut hooks = client.query_hooks().map(|hooks| (*hooks).clone()).unwrap_or_default();
    let mut table_hooks = hooks.table(table).cloned().unwrap_or_default();
    update(&mut table_hooks);
    hooks.set_table(table, table_hooks);
    client.set_query_hooks(hooks);
}
