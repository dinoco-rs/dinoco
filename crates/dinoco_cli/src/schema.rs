//! `dinoco/schema.dinoco` as the commands see it: the workspace they run
//! on, its databases with their models, and how to reach each database.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use dinoco_compiler::{DatabaseBlock, DatabaseKind, Project, Schema};

use crate::error::{CliError, WithCliError};
use crate::prompt::{self, Choice};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Database {
    Postgresql,
    Mysql,
    Sqlite,
}

impl Database {
    pub fn label(self) -> &'static str {
        match self {
            Database::Postgresql => "PostgreSQL",
            Database::Mysql => "MySQL",
            Database::Sqlite => "SQLite",
        }
    }

    /// Longest index or constraint name the database keeps.
    pub fn identifier_limit(self) -> Option<dinoco_compiler::IdentifierLimit> {
        match self {
            Database::Postgresql => Some(dinoco_compiler::IdentifierLimit::POSTGRES),
            Database::Mysql => Some(dinoco_compiler::IdentifierLimit::MYSQL),
            Database::Sqlite => None,
        }
    }

    /// How the runtime names it: `postgresql`, `mysql` or `sqlite`.
    pub fn as_str(self) -> &'static str {
        match self {
            Database::Postgresql => "postgresql",
            Database::Mysql => "mysql",
            Database::Sqlite => "sqlite",
        }
    }
}

impl From<DatabaseKind> for Database {
    fn from(kind: DatabaseKind) -> Self {
        match kind {
            DatabaseKind::Postgresql => Database::Postgresql,
            DatabaseKind::Mysql => Database::Mysql,
            DatabaseKind::Sqlite => Database::Sqlite,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostgresConnection {
    Direct,
    PgBouncer,
}

impl PostgresConnection {
    pub fn as_str(self) -> &'static str {
        match self {
            PostgresConnection::Direct => "direct",
            PostgresConnection::PgBouncer => "pgbouncer",
        }
    }
}

/// How the CLI reaches one database.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// The name of its `database` block.
    pub name: String,
    pub database: Database,
    pub postgres_connection: PostgresConnection,
    pub database_url: String,
    pub min_connection: usize,
    pub max_connection: usize,
}

impl RuntimeConfig {
    /// The database and, for PostgreSQL, how it is reached.
    pub fn database_label(&self) -> &'static str {
        match (self.database, self.postgres_connection) {
            (Database::Postgresql, PostgresConnection::PgBouncer) => "PostgreSQL (through PgBouncer)",
            (database, _) => database.label(),
        }
    }

    /// `Main (PostgreSQL)`, for the Target section.
    pub fn title(&self) -> String {
        format!("{} ({})", self.name, self.database_label())
    }
}

pub const SCHEMA_PATH: &str = "dinoco/schema.dinoco";

/// Reads and validates `dinoco/schema.dinoco`.
pub fn read_project() -> anyhow::Result<Project> {
    if !Path::new(SCHEMA_PATH).is_file() {
        return Err(CliError::failure("dinoco/schema.dinoco was not found in the current directory.")
            .hint("Run `dinoco init` to create a project, or run the command from the project root.")
            .into());
    }
    dinoco_compiler::compile_project(SCHEMA_PATH).map_err(|err| anyhow!(err.to_string())).cli_error(|| {
        CliError::failure("dinoco/schema.dinoco has errors.").hint("Fix the errors below, then run the command again.")
    })
}

/// What a command asks when the project leaves a choice open.
#[derive(Debug, Clone, Copy)]
pub struct Questions {
    pub workspace: &'static str,
    /// Asked after the workspace when it has several databases and
    /// `--database` names none: one of them, or all of them (the answer
    /// without a terminal). `None` for commands that always run every
    /// database of the workspace, such as `seed`.
    pub database: Option<&'static str>,
    /// Asked after the workspace, to pick the models to use for its
    /// database. `None` for commands that do not read the models, such as
    /// `migrate run`.
    pub schema: Option<&'static str>,
}

/// Where the models of a database come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaSource {
    /// Its `models_folder`, the models you edit.
    Current,
    /// The copy saved with a database's migrations, in
    /// `dinoco/migrations/<database>/schema/`.
    Saved(String),
}

/// What a command works on: a workspace and the databases it runs.
pub struct Target {
    pub project: Project,
    pub workspace: Option<String>,
    /// The workspace's databases, or the one `--database` names.
    pub databases: Vec<DatabaseTarget>,
}

/// One database of a [`Target`], with its compiled models.
pub struct DatabaseTarget {
    pub name: String,
    pub schema: Schema,
    pub source: SchemaSource,
}

impl Target {
    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    /// `dinoco/migrations/<database>/`.
    pub fn migrations_dir(&self, name: &str) -> PathBuf {
        self.project.migrations_dir(name)
    }

    /// How to reach database `name`, from its `database_url` variable.
    pub fn runtime_config(&self, name: &str) -> anyhow::Result<RuntimeConfig> {
        runtime_config(&self.project, name)
    }

    /// The database that takes over from `name`, which runs its migrations.
    pub fn fallback_of(&self, name: &str) -> Option<&DatabaseBlock> {
        self.project.database(name)?.fallback().and_then(|fallback| self.project.database(fallback))
    }

    /// Where database `name`'s models come from, for the Target section.
    pub fn source_label(&self, name: &str, source: &SchemaSource) -> String {
        match source {
            SchemaSource::Current => match self.project.models_folder_path(name) {
                Ok(folder) => format!("{}/", folder.display()),
                Err(_) => SCHEMA_PATH.to_string(),
            },
            SchemaSource::Saved(from) => {
                format!("{}/ (saved for {from})", self.project.saved_schema_dir(from).display())
            }
        }
    }

    /// The databases of this target that compile a saved copy, with the
    /// database whose copy it is.
    pub fn saved_sources(&self) -> Vec<(&str, &str)> {
        self.databases
            .iter()
            .filter_map(|database| match &database.source {
                SchemaSource::Saved(from) => Some((database.name.as_str(), from.as_str())),
                SchemaSource::Current => None,
            })
            .collect()
    }
}

/// Reads the project and selects what a command works on: the workspace
/// (`workspace`, the only one, the only one with `database`, or the one the
/// user picks), its databases (the one `database` names or, with
/// `questions.database`, the one the user picks, or all), and, with
/// `questions.schema`, the models each uses: `schema_from`'s saved copy, or
/// the one the user picks.
pub fn select_target(
    workspace: Option<&str>,
    database: Option<&str>,
    schema_from: Option<&str>,
    questions: Questions,
) -> anyhow::Result<Target> {
    let project = read_project()?;
    let workspace = select_workspace(&project, workspace, database, questions.workspace)?;
    let blocks = project.workspace_databases(workspace.as_deref()).map_err(|err| anyhow!(err.to_string()))?;
    let blocks = match database {
        Some(name) => vec![select_database(&project, workspace.as_deref(), &blocks, name)?],
        None => ask_database(blocks, questions.database)?,
    };

    let saved_from = select_schema_source(&project, &blocks, schema_from, questions.schema)?;
    let mut databases = Vec::with_capacity(blocks.len());
    for block in blocks {
        let source = saved_from.clone().map_or(SchemaSource::Current, SchemaSource::Saved);
        let schema = compile_models(&project, &block.name, &source)?;
        databases.push(DatabaseTarget { name: block.name.clone(), schema, source });
    }

    Ok(Target { project, workspace, databases })
}

fn select_database<'a>(
    project: &Project,
    workspace: Option<&str>,
    blocks: &[&'a DatabaseBlock],
    name: &str,
) -> anyhow::Result<&'a DatabaseBlock> {
    if let Some(block) = blocks.iter().find(|block| block.name == name) {
        return Ok(block);
    }
    let available = blocks.iter().map(|block| block.name.as_str()).collect::<Vec<_>>().join(", ");
    let error = match project.primary_of(name) {
        Some(primary) => CliError::usage(format!("Database `{name}` is the fallback of `{}`.", primary.name))
            .reason("A fallback runs its primary's migrations and has no models of its own.")
            .hint(format!("Pass --database {} instead.", primary.name)),
        None => {
            let scope =
                workspace.map_or_else(|| "dinoco/schema.dinoco".to_string(), |name| format!("workspace `{name}`"));
            CliError::usage(format!("Database `{name}` is not part of {scope}."))
                .detail("Available", available)
                .hint("Pass one of the available databases to --database.")
        }
    };
    Err(error.into())
}

/// The databases of the workspace a command runs on, when `--database`
/// names none: in a terminal, the user picks one of them or all of them;
/// without one, all of them.
fn ask_database<'a>(blocks: Vec<&'a DatabaseBlock>, question: Option<&str>) -> anyhow::Result<Vec<&'a DatabaseBlock>> {
    let Some(question) = question.filter(|_| blocks.len() > 1 && prompt::is_interactive()) else {
        return Ok(blocks);
    };
    let names = blocks.iter().map(|block| block.name.as_str()).collect::<Vec<_>>().join(", ");
    let mut choices = vec![Choice::new(format!("All databases  ({names})"), None)];
    for block in &blocks {
        choices.push(Choice::new(block.name.clone(), Some(block.name.clone())));
    }
    Ok(match prompt::select(question, choices, 0)? {
        Some(name) => blocks.into_iter().filter(|block| block.name == name).collect(),
        None => blocks,
    })
}

/// The database whose saved copy of models the selected database uses, if
/// any.
fn select_schema_source(
    project: &Project,
    blocks: &[&DatabaseBlock],
    requested: Option<&str>,
    question: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if let Some(from) = requested {
        if !project.has_workspaces() {
            return Err(CliError::usage(
                "--schema-from was passed, but dinoco/schema.dinoco does not define workspaces.",
            )
            .hint("Remove --schema-from. Without workspaces, each database's models_folder is its only schema.")
            .into());
        }
        if blocks.len() != 1 {
            return Err(CliError::usage("--schema-from gives the models of one database.")
                .detail("Databases", blocks.iter().map(|block| block.name.as_str()).collect::<Vec<_>>().join(", "))
                .hint("Pass --database too, to pick the database that uses the saved models.")
                .into());
        }
        if project.database(from).is_none() {
            return Err(CliError::usage(format!("Database `{from}` is not declared in dinoco/schema.dinoco."))
                .hint("Pass --schema-from with the name of a `database` block.")
                .into());
        }
        if !has_saved_schema(project, from) {
            return Err(CliError::usage(format!("Database `{from}` has no saved models yet."))
                .detail("Expected", format!("{}/", project.saved_schema_dir(from).display()))
                .reason("A database's models are saved when `migrate generate` or `models generate` runs for it.")
                .hint("Generate the migrations of that database first, or remove --schema-from.")
                .into());
        }
        return Ok(Some(from.to_string()));
    }

    let (Some(question), [block]) = (question, blocks) else {
        return Ok(None);
    };
    if !project.has_workspaces() || !prompt::is_interactive() {
        return Ok(None);
    }
    // The database's own copy is what it already has, so only the other
    // databases' copies are offered next to its models folder.
    let saved = project
        .databases()
        .map(|database| database.name.as_str())
        .filter(|&other| other != block.name && has_saved_schema(project, other))
        .collect::<Vec<_>>();
    if saved.is_empty() {
        return Ok(None);
    }

    let folder = project.models_folder_path(&block.name).map(|folder| folder.display().to_string()).unwrap_or_default();
    let mut choices = vec![Choice::new(format!("{folder}/  (the models you edit)"), None)];
    for other in saved {
        choices.push(Choice::new(
            format!("{other}'s saved models  ({}/)", project.saved_schema_dir(other).display()),
            Some(other.to_string()),
        ));
    }
    Ok(prompt::select(question, choices, 0)?)
}

fn has_saved_schema(project: &Project, database: &str) -> bool {
    saved_schema_files(project, database)
        .is_ok_and(|files| files.iter().any(|file| file.extension().is_some_and(|extension| extension == "dinoco")))
}

/// Compiles database `name`'s models from `source`.
fn compile_models(project: &Project, name: &str, source: &SchemaSource) -> anyhow::Result<Schema> {
    let compiled = match source {
        SchemaSource::Current => project.compile_database(name),
        SchemaSource::Saved(from) => {
            project.compile_database_from(name, &project.saved_schema_dir(from)).map(|(schema, _)| schema)
        }
    };
    let failure = || match source {
        SchemaSource::Current => CliError::failure(format!("The models of database `{name}` have errors."))
            .hint("Fix the errors below, then run the command again."),
        SchemaSource::Saved(from) => CliError::failure(format!("The models saved for `{from}` have errors."))
            .detail("Folder", format!("{}/", project.saved_schema_dir(from).display()))
            .hint("Fix the errors below, or use the database's models folder instead."),
    };
    let schema = compiled.map_err(|err| anyhow!(err.to_string())).cli_error(failure)?;
    validate_schema_relations(&schema).cli_error(failure)?;
    Ok(schema)
}

/// The workspace a command runs in. Without `--workspace`, `--database`
/// narrows the choice to the workspaces that run that database (a fallback
/// counts as its primary): a database belongs to no workspace in
/// particular, so one it shares with others still asks.
fn select_workspace(
    project: &Project,
    requested: Option<&str>,
    database: Option<&str>,
    question: &str,
) -> anyhow::Result<Option<String>> {
    let mut workspaces = project.workspaces().collect::<Vec<_>>();
    if let (None, Some(name), false) = (requested, database, workspaces.is_empty()) {
        let primary = project.primary_of(name).map_or(name, |primary| primary.name.as_str());
        let running = workspaces
            .iter()
            .copied()
            .filter(|workspace| workspace.database_names().contains(&primary))
            .collect::<Vec<_>>();
        if running.is_empty() {
            let error = if project.database(name).is_some() {
                CliError::usage(format!("No workspace runs database `{name}`.")).hint(format!(
                    "Add `{primary}` to a workspace in dinoco/schema.dinoco, or pass another --database."
                ))
            } else {
                CliError::usage(format!("Database `{name}` is not declared in dinoco/schema.dinoco."))
                    .hint("Pass --database with the name of a `database` block.")
            };
            return Err(error.into());
        }
        workspaces = running;
    }
    let names = || workspaces.iter().map(|workspace| workspace.name.as_str()).collect::<Vec<_>>().join(", ");

    if workspaces.is_empty() {
        if let Some(requested) = requested {
            return Err(CliError::usage(
                "--workspace was passed, but dinoco/schema.dinoco does not define workspaces.",
            )
            .detail("Workspace", requested)
            .hint("Remove --workspace, or add a `workspace` block to dinoco/schema.dinoco.")
            .into());
        }
        return Ok(None);
    }

    let workspace = match requested {
        Some(name) if workspaces.iter().any(|workspace| workspace.name == name) => name.to_string(),
        Some(name) => {
            return Err(CliError::usage(format!("Workspace `{name}` is not defined in dinoco/schema.dinoco."))
                .detail("Available", names())
                .hint(format!("Pass one of the defined workspaces, for example --workspace {}.", workspaces[0].name))
                .into());
        }
        // A single workspace (or the only one with `--database`) is not a
        // choice.
        None if workspaces.len() == 1 => workspaces[0].name.clone(),
        None if prompt::is_interactive() => {
            let choices = workspaces
                .iter()
                .map(|workspace| {
                    let databases = workspace.database_names().join(", ");
                    Choice::new(format!("{}  ({databases})", workspace.name), workspace.name.clone())
                })
                .collect();
            prompt::select(question, choices, 0)?
        }
        None => {
            let reason = match database {
                Some(name) => format!("More than one workspace runs database `{name}`."),
                None => "dinoco/schema.dinoco defines more than one workspace, and each one targets its own databases."
                    .to_string(),
            };
            return Err(CliError::decision_required("A workspace must be selected.")
                .detail("Available", names())
                .reason(reason)
                .hint(format!("Pass --workspace <name>, for example --workspace {}.", workspaces[0].name))
                .into());
        }
    };

    Ok(Some(workspace))
}

/// How to reach database `name`: its kind and connection, and the URL its
/// `database_url` variable holds.
pub fn runtime_config(project: &Project, name: &str) -> anyhow::Result<RuntimeConfig> {
    let block = project.database(name).ok_or_else(|| anyhow!("database `{name}` is not declared"))?;
    let database = Database::from(block.kind().ok_or_else(|| anyhow!("database `{name}` has no `database` kind"))?);
    let postgres_connection = match block.connection() {
        "pgbouncer" => PostgresConnection::PgBouncer,
        _ => PostgresConnection::Direct,
    };
    let variable = block.env("database_url").ok_or_else(|| {
        CliError::failure(format!("Database `{name}` must read `database_url` from an environment variable."))
            .hint(format!("Write database_url = env(\"DATABASE_URL\") in the `{name}` block."))
    })?;
    let database_url = env::var(variable).map_err(|_| {
        CliError::failure(format!("The environment variable `{variable}` is not set."))
            .reason(format!("Database `{name}` reads its {} connection URL from it.", database.label()))
            .hint(format!("Set {variable} in your environment or in a .env file in the project root."))
    })?;

    Ok(RuntimeConfig {
        name: name.to_string(),
        database,
        postgres_connection,
        database_url,
        min_connection: 2,
        max_connection: 10,
    })
}

pub fn validate_schema_relations(schema: &Schema) -> anyhow::Result<()> {
    let models = schema.models().map(|model| model.name.as_str()).collect::<Vec<_>>();
    let enums = schema.enums().map(|item| item.name.as_str()).collect::<Vec<_>>();
    let scalars = ["String", "Boolean", "Integer", "Float", "DateTime", "Date", "Json"];

    for model in schema.models() {
        for field in &model.fields {
            let known = scalars.contains(&field.ty.name.as_str())
                || models.contains(&field.ty.name.as_str())
                || enums.contains(&field.ty.name.as_str());
            if !known {
                return Err(anyhow!(
                    "type `{}` was not found for field `{}.{}`",
                    field.ty.name,
                    model.name,
                    field.name
                ));
            }

            if field.attributes.iter().any(|attr| attr.name == "relation") && !models.contains(&field.ty.name.as_str())
            {
                return Err(anyhow!("relation `{}.{}` points to a model that does not exist", model.name, field.name));
            }
        }
    }

    Ok(())
}

/// Name of the folder, inside each database's migrations directory, that
/// holds the copy of the models its latest migration was generated from.
pub const SAVED_SCHEMA_DIR: &str = "schema";

/// Saves the models database `name` was generated from into
/// `dinoco/migrations/<database>/schema/`, for `--schema-from`.
///
/// From [`SchemaSource::Current`], it copies the `.dinoco` files of its
/// models folder, keeping their paths inside the folder. From another
/// database's saved copy, it copies that folder. The previous copy is
/// replaced as a whole. Returns the saved paths, relative to the copy.
pub fn save_database_schema(project: &Project, name: &str, source: &SchemaSource) -> anyhow::Result<Vec<PathBuf>> {
    let files = match source {
        SchemaSource::Current => {
            let folder = project.models_folder_path(name).map_err(|err| anyhow!(err.to_string()))?;
            let (_, files) = project.compile_database_with_sources(name).map_err(|err| anyhow!(err.to_string()))?;
            files
                .into_iter()
                .map(|file| {
                    let relative = file.strip_prefix(&folder).map(Path::to_path_buf).unwrap_or_else(|_| file.clone());
                    (file, relative)
                })
                .collect::<Vec<_>>()
        }
        // The copy is already the schema that was used.
        SchemaSource::Saved(from) if from == name => {
            let mut saved = saved_schema_files(project, name)?;
            saved.sort();
            return Ok(saved);
        }
        SchemaSource::Saved(from) => {
            let dir = project.saved_schema_dir(from);
            saved_schema_files(project, from)?.into_iter().map(|relative| (dir.join(&relative), relative)).collect()
        }
    };

    let target = project.saved_schema_dir(name);
    let staging = target.with_file_name(format!(".{SAVED_SCHEMA_DIR}.saving"));
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }

    for (file, relative) in &files {
        let destination = staging.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(file, &destination).with_context(|| format!("failed to save `{}`", file.display()))?;
    }
    if files.is_empty() {
        fs::create_dir_all(&staging)?;
    }

    if target.exists() {
        fs::remove_dir_all(&target)?;
    }
    fs::rename(&staging, &target)?;

    let mut saved = files.into_iter().map(|(_, relative)| relative).collect::<Vec<_>>();
    saved.sort();
    Ok(saved)
}

/// The files of database `name`'s saved copy, relative to the copy.
fn saved_schema_files(project: &Project, name: &str) -> anyhow::Result<Vec<PathBuf>> {
    fn walk(root: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
        for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
            let path = entry?.path();
            // Skips files such as .DS_Store that the CLI never saves.
            if path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with('.')) {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, files)?;
            } else if let Ok(relative) = path.strip_prefix(root) {
                files.push(relative.to_path_buf());
            }
        }
        Ok(())
    }

    let root = project.saved_schema_dir(name);
    let mut files = Vec::new();
    walk(&root, &root, &mut files)?;
    Ok(files)
}
