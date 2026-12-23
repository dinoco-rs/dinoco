//! `schema.dinoco` and the models folders it points to.
//!
//! `schema.dinoco` only configures: it declares the `database` blocks and the
//! `workspace` block that picks which of them run. Each database reads its
//! models from every `.dinoco` file under its `models_folder`, which share one
//! scope. [`Project::compile_database`] compiles one database into a
//! [`Schema`] that carries the database's settings as its `config`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::ast::{
    ConfigBlock, ConfigEntry, ConfigValue, DatabaseBlock, DatabaseKind, Schema, SchemaItem, SourceOrigin,
    WorkspaceBlock, WorkspaceConfig, pascal_case, snake_case,
};
use crate::error::CompileError;
use crate::parser::{self, CompileResult};

/// The file every project starts from.
pub const SCHEMA_FILE: &str = "schema.dinoco";

/// Folders of `dinoco/` that Dinoco writes; a `models_folder` can't be one.
const GENERATED_FOLDERS: [&str; 3] = ["migrations", "models", ".runner"];

const DATABASE_KEYS: [&str; 10] = [
    "database",
    "connection",
    "database_url",
    "replication_url",
    "snowflake_node_id",
    "prefix",
    "models_folder",
    "read_replicas",
    "fallback",
    "transform",
];

/// A validated `schema.dinoco`.
#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    schema: Schema,
    /// The folder of `schema.dinoco`, which `models_folder` and
    /// `transform.file_name` are relative to. `None` for a project parsed from
    /// text alone, which can't compile its databases.
    root: Option<PathBuf>,
}

/// Reads and validates `schema.dinoco`, including that every `models_folder`
/// exists.
pub fn compile_project(path: impl AsRef<Path>) -> CompileResult<Project> {
    let path = path.as_ref();
    if path.file_name().and_then(|name| name.to_str()) != Some(SCHEMA_FILE) {
        return Err(CompileError::new("The project file must be named `schema.dinoco`", 1, 1)
            .with_file(path.display().to_string()));
    }
    let source = fs::read_to_string(path).map_err(|error| {
        CompileError::new(format!("Could not read `{}`: {error}", path.display()), 1, 1)
            .with_file(path.display().to_string())
    })?;
    let root = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let root = if root.as_os_str().is_empty() { PathBuf::from(".") } else { root };
    Project::from_source(&source, Some(root))
}

impl Project {
    /// Parses and validates `schema.dinoco` from text. With a `root`, also
    /// checks that every `models_folder` exists under it.
    pub fn from_source(source: &str, root: Option<PathBuf>) -> CompileResult<Self> {
        let schema = parser::parse_schema_with_file(source, SCHEMA_FILE)?;
        let project = Self { schema, root };
        project.validate()?;
        Ok(project)
    }

    /// The parsed `schema.dinoco`.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// The folder of `schema.dinoco`.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub fn databases(&self) -> impl Iterator<Item = &DatabaseBlock> {
        self.schema.databases()
    }

    pub fn database(&self, name: &str) -> Option<&DatabaseBlock> {
        self.databases().find(|database| database.name == name)
    }

    pub fn workspaces(&self) -> impl Iterator<Item = &WorkspaceConfig> {
        self.schema.workspace_block().into_iter().flat_map(|block| block.workspaces.iter())
    }

    pub fn workspace(&self, name: &str) -> Option<&WorkspaceConfig> {
        self.workspaces().find(|workspace| workspace.name == name)
    }

    /// Whether `schema.dinoco` declares a `workspace` block.
    pub fn has_workspaces(&self) -> bool {
        self.schema.workspace_block().is_some()
    }

    /// The database whose `fallback` is `name`.
    pub fn primary_of(&self, name: &str) -> Option<&DatabaseBlock> {
        self.databases().find(|database| database.fallback() == Some(name))
    }

    pub fn is_fallback(&self, name: &str) -> bool {
        self.primary_of(name).is_some()
    }

    /// The database whose models `name` uses: itself, or the primary of a
    /// fallback.
    pub fn models_database(&self, name: &str) -> Option<&DatabaseBlock> {
        self.primary_of(name).or_else(|| self.database(name))
    }

    /// The databases a workspace runs, in order. Without a `workspace` block,
    /// pass `None` for the project's only database.
    pub fn workspace_databases(&self, workspace: Option<&str>) -> CompileResult<Vec<&DatabaseBlock>> {
        let names = match workspace {
            Some(name) => self
                .workspace(name)
                .ok_or_else(|| CompileError::new(format!("Workspace `{name}` is not declared"), 1, 1))?
                .database_names(),
            None if self.has_workspaces() => {
                return Err(CompileError::new("`schema.dinoco` declares workspaces; choose one", 1, 1));
            }
            None => self.primary_databases().map(|database| database.name.as_str()).collect(),
        };
        Ok(names.into_iter().filter_map(|name| self.database(name)).collect())
    }

    /// Whether a workspace runs several databases.
    pub fn is_multi_database(&self, workspace: Option<&str>) -> bool {
        workspace.and_then(|name| self.workspace(name)).is_some_and(WorkspaceConfig::is_multi_database)
    }

    /// Databases that are no other database's fallback.
    fn primary_databases(&self) -> impl Iterator<Item = &DatabaseBlock> {
        self.databases().filter(|database| !self.is_fallback(&database.name))
    }

    /// Compiles the models of database `name` (a fallback compiles its
    /// primary's), validated, with the database's settings as `config`.
    pub fn compile_database(&self, name: &str) -> CompileResult<Schema> {
        self.compile_database_with_sources(name).map(|(schema, _)| schema)
    }

    /// Like [`compile_database`](Self::compile_database), also returning
    /// every file it read, in load order.
    pub fn compile_database_with_sources(&self, name: &str) -> CompileResult<(Schema, Vec<PathBuf>)> {
        let folder = self.models_folder_path(name)?;
        self.compile_database_from(name, &folder)
    }

    /// Compiles database `name` with the models in `folder` instead of its
    /// `models_folder`: a copy saved next to another database's migrations.
    pub fn compile_database_from(&self, name: &str, folder: &Path) -> CompileResult<(Schema, Vec<PathBuf>)> {
        let database =
            self.database(name).ok_or_else(|| CompileError::new(format!("Database `{name}` is not declared"), 1, 1))?;
        let root = self.root.as_deref().unwrap_or(Path::new("."));
        let files = dinoco_files(folder).map_err(|error| {
            CompileError::new(format!("Could not read the models folder `{}`: {error}", folder.display()), 1, 1)
        })?;

        let mut items = vec![SchemaItem::Config(ConfigBlock {
            name: database.name.clone(),
            entries: database.entries.clone(),
            origin: database.origin.clone(),
        })];
        for file in &files {
            let display = file.strip_prefix(root).unwrap_or(file).to_string_lossy().replace('\\', "/");
            let source = fs::read_to_string(file).map_err(|error| {
                CompileError::new(format!("Could not read `{display}`: {error}"), 1, 1).with_file(&display)
            })?;
            let schema = parser::parse_schema_with_file(&source, &display)?;
            check_models_file(&schema)?;
            items.extend(schema.items);
        }

        let schema = Schema { items };
        parser::validate_schema(&schema)?;
        Ok((schema, files))
    }

    /// The models folder of database `name` (a fallback's primary's), as a
    /// path.
    pub fn models_folder_path(&self, name: &str) -> CompileResult<PathBuf> {
        let database = self
            .models_database(name)
            .ok_or_else(|| CompileError::new(format!("Database `{name}` is not declared"), 1, 1))?;
        let folder = database.models_folder().ok_or_else(|| {
            CompileError::at(format!("Database `{}` needs a models_folder", database.name), &database.origin)
        })?;
        Ok(self.root.as_deref().unwrap_or(Path::new(".")).join(folder))
    }

    /// `dinoco/migrations/<database>/`: the migrations of database `name`. A
    /// fallback runs its primary's.
    pub fn migrations_dir(&self, name: &str) -> PathBuf {
        let database = self.models_database(name).map_or_else(|| snake_case(name), DatabaseBlock::snake_name);
        self.root.as_deref().unwrap_or(Path::new(".")).join("migrations").join(database)
    }

    /// `dinoco/migrations/<database>/schema/`: the copy of database `name`'s
    /// models that its latest migration was generated from.
    pub fn saved_schema_dir(&self, name: &str) -> PathBuf {
        self.migrations_dir(name).join("schema")
    }

    fn validate(&self) -> CompileResult<()> {
        let mut workspace_block: Option<&WorkspaceBlock> = None;
        for item in &self.schema.items {
            match item {
                SchemaItem::Database(_) => {}
                SchemaItem::Workspace(block) => {
                    if let Some(first) = workspace_block {
                        return Err(CompileError::at("Only one `workspace` block is allowed", &block.origin)
                            .with_related("first workspace block is here", &first.origin));
                    }
                    workspace_block = Some(block);
                }
                SchemaItem::Config(config) => {
                    return Err(CompileError::at(
                        "`config { ... }` was replaced by `database` blocks: declare `database Main { database = \
                         \"postgresql\" database_url = env(\"DATABASE_URL\") models_folder = \"entities\" }`, and move \
                         the models into that folder",
                        &config.origin,
                    ));
                }
                SchemaItem::Import(import) => {
                    return Err(CompileError::at(
                        "Imports were removed: a database reads every `.dinoco` file in its models_folder",
                        &import.origin,
                    ));
                }
                SchemaItem::Model(model) => {
                    return Err(CompileError::at(
                        format!(
                            "Model `{}` must live in a database's models_folder; `schema.dinoco` only declares \
                             databases and workspaces",
                            model.name
                        ),
                        &model.origin,
                    ));
                }
                SchemaItem::Enum(item) => {
                    return Err(CompileError::at(
                        format!(
                            "Enum `{}` must live in a database's models_folder; `schema.dinoco` only declares \
                             databases and workspaces",
                            item.name
                        ),
                        &item.origin,
                    ));
                }
            }
        }

        let databases = self.databases().collect::<Vec<_>>();
        if databases.is_empty() {
            return Err(CompileError::new(
                "`schema.dinoco` declares no database: add `database Main { database = \"postgresql\" database_url \
                 = env(\"DATABASE_URL\") models_folder = \"entities\" }`",
                1,
                1,
            )
            .with_file(SCHEMA_FILE));
        }

        let mut names = HashMap::<&str, &SourceOrigin>::new();
        let mut folders = HashMap::<String, &DatabaseBlock>::new();
        for database in &databases {
            if let Some(first) = names.insert(database.name.as_str(), &database.origin) {
                return Err(CompileError::at(
                    format!("Database `{}` is declared more than once", database.name),
                    &database.origin,
                )
                .with_related("first declaration is here", first));
            }
            if let Some(other) = folders.insert(database.snake_name(), database) {
                return Err(CompileError::at(
                    format!(
                        "Databases `{}` and `{}` would share the folder `migrations/{}`; rename one",
                        other.name,
                        database.name,
                        database.snake_name()
                    ),
                    &database.origin,
                ));
            }
            self.validate_database(database)?;
        }
        self.validate_fallbacks()?;
        self.validate_models_folders()?;

        match workspace_block {
            Some(block) => self.validate_workspaces(block)?,
            None => {
                let primaries = self.primary_databases().collect::<Vec<_>>();
                if let [_, second, ..] = primaries.as_slice() {
                    return Err(CompileError::at(
                        "`schema.dinoco` declares several databases, so it needs a `workspace` block that says \
                         which of them run: `workspace { dev { database Main } }`",
                        &second.origin,
                    ));
                }
                if let Some(database) = primaries.first() {
                    require_models_folder(database)?;
                }
            }
        }
        Ok(())
    }

    fn validate_database(&self, database: &DatabaseBlock) -> CompileResult<()> {
        let scope = format!("database `{}`", database.name);
        let mut keys = HashMap::<&str, &SourceOrigin>::new();
        for entry in &database.entries {
            if let Some(first) = keys.insert(entry.key.as_str(), &entry.origin) {
                return Err(CompileError::at(
                    format!("`{}` is declared more than once in {scope}", entry.key),
                    &entry.origin,
                )
                .with_related("first declaration is here", first));
            }
            if let Some(message) = removed_setting(&entry.key) {
                return Err(CompileError::at(format!("`{}` {message}", entry.key), &entry.origin));
            }
            if !DATABASE_KEYS.contains(&entry.key.as_str()) {
                return Err(CompileError::at(
                    format!(
                        "Unknown setting `{}` in {scope}; expected one of: {}",
                        entry.key,
                        DATABASE_KEYS.join(", ")
                    ),
                    &entry.origin,
                ));
            }
        }

        let kind_entry = database.entry("database").ok_or_else(|| {
            CompileError::at(
                format!("{scope} needs `database = \"postgresql\"` (or \"mysql\", \"sqlite\")"),
                &database.origin,
            )
        })?;
        let kind = kind_entry.value.as_str().and_then(DatabaseKind::parse).ok_or_else(|| {
            CompileError::at(
                format!("`database` in {scope} must be \"postgresql\" (or \"postgres\"), \"mysql\", or \"sqlite\""),
                &kind_entry.origin,
            )
        })?;

        match database.entry("database_url") {
            Some(entry) => require_env(entry, &scope)?,
            None => {
                return Err(CompileError::at(
                    format!("{scope} needs `database_url = env(\"DATABASE_URL\")`"),
                    &database.origin,
                ));
            }
        }
        for key in ["replication_url", "snowflake_node_id"] {
            if let Some(entry) = database.entry(key) {
                require_env(entry, &scope)?;
            }
        }
        if kind == DatabaseKind::Sqlite
            && let Some(entry) = database.entry("replication_url")
        {
            return Err(CompileError::at(
                format!("`replication_url` in {scope} is supported only for PostgreSQL and MySQL"),
                &entry.origin,
            ));
        }

        if let Some(entry) = database.entry("connection") {
            if kind != DatabaseKind::Postgresql {
                return Err(CompileError::at(
                    format!("`connection` in {scope} applies only to PostgreSQL"),
                    &entry.origin,
                ));
            }
            if !matches!(entry.value.as_str(), Some("direct" | "pgbouncer")) {
                return Err(CompileError::at(
                    format!("`connection` in {scope} must be \"direct\" or \"pgbouncer\""),
                    &entry.origin,
                ));
            }
        }

        if let Some(entry) = database.entry("prefix") {
            let valid = match &entry.value {
                ConfigValue::String(value) | ConfigValue::Ident(value) => {
                    value.chars().next().is_some_and(|first| first.is_ascii_alphabetic())
                        && value.chars().all(|character| character.is_ascii_alphanumeric() || character == '_')
                }
                _ => false,
            };
            if !valid {
                return Err(CompileError::at(
                    format!(
                        "`prefix` in {scope} must be a name of letters, digits and `_`, starting with a letter: \
                         `prefix = \"billing\"` names the models `Billing...`"
                    ),
                    &entry.origin,
                ));
            }
        }

        if let Some(entry) = database.entry("models_folder") {
            let Some(folder) = entry.value.as_str().filter(|_| matches!(entry.value, ConfigValue::String(_))) else {
                return Err(CompileError::at(
                    format!("`models_folder` in {scope} must be a path: `models_folder = \"entities/main\"`"),
                    &entry.origin,
                ));
            };
            validate_relative_path(folder, entry, &scope, "models_folder")?;
            if let Some(generated) = GENERATED_FOLDERS.iter().find(|generated| Path::new(folder).starts_with(generated))
            {
                return Err(CompileError::at(
                    format!("`models_folder` in {scope} can't be inside `dinoco/{generated}/`, which Dinoco writes"),
                    &entry.origin,
                ));
            }
            if let Some(root) = &self.root
                && !root.join(folder).is_dir()
            {
                return Err(CompileError::at(
                    format!("The models_folder `{folder}` of {scope} doesn't exist in `dinoco/`"),
                    &entry.origin,
                ));
            }
        }

        if let Some(entry) = database.entry("read_replicas") {
            let ConfigValue::Array(values) = &entry.value else {
                return Err(CompileError::at(
                    format!(
                        "`read_replicas` in {scope} must be a list: `read_replicas [{{ database_url = \
                         env(\"REPLICA_URL\") }}]`"
                    ),
                    &entry.origin,
                ));
            };
            for value in values {
                let ConfigValue::Object(entries) = value else {
                    return Err(CompileError::at(
                        format!(
                            "Every replica in {scope} is a block: `{{ database_url = env(\"REPLICA_URL\") \
                             replication_url = env(\"REPLICA_REPLICATION_URL\") }}`"
                        ),
                        &entry.origin,
                    ));
                };
                let replica_scope = format!("a read replica of {scope}");
                for replica in entries {
                    match replica.key.as_str() {
                        "database_url" | "replication_url" => require_env(replica, &replica_scope)?,
                        other => {
                            return Err(CompileError::at(
                                format!(
                                    "Unknown setting `{other}` in {replica_scope}; expected database_url or \
                                     replication_url"
                                ),
                                &replica.origin,
                            ));
                        }
                    }
                }
                if !entries.iter().any(|replica| replica.key == "database_url") {
                    return Err(CompileError::at(
                        format!("{replica_scope} needs `database_url = env(\"REPLICA_URL\")`"),
                        &entry.origin,
                    ));
                }
            }
        }

        if let Some(entry) = database.entry("fallback")
            && !matches!(entry.value, ConfigValue::Ident(_))
        {
            return Err(CompileError::at(
                format!("`fallback` in {scope} names another database: `fallback Replica`"),
                &entry.origin,
            ));
        }

        if let Some(entry) = database.entry("transform") {
            let ConfigValue::Object(entries) = &entry.value else {
                return Err(CompileError::at(
                    format!("`transform` in {scope} must be `transform = {{ file_name = \"transform.rs\" }}`"),
                    &entry.origin,
                ));
            };
            for setting in entries {
                if setting.key != "file_name" {
                    return Err(CompileError::at(
                        format!("Unknown setting `{}` in the transform of {scope}; expected file_name", setting.key),
                        &setting.origin,
                    ));
                }
            }
            let file = entries.iter().find(|setting| setting.key == "file_name").ok_or_else(|| {
                CompileError::at(
                    format!("The transform of {scope} needs `file_name = \"transform.rs\"`"),
                    &entry.origin,
                )
            })?;
            let Some(path) = file.value.as_str().filter(|_| matches!(file.value, ConfigValue::String(_))) else {
                return Err(CompileError::at(
                    format!("`file_name` in the transform of {scope} must be a path ending in `.rs`"),
                    &file.origin,
                ));
            };
            validate_relative_path(path, file, &scope, "transform.file_name")?;
            if Path::new(path).extension().and_then(|extension| extension.to_str()) != Some("rs") {
                return Err(CompileError::at(
                    format!("`file_name` in the transform of {scope} must end in `.rs`"),
                    &file.origin,
                ));
            }
        }

        Ok(())
    }

    fn validate_fallbacks(&self) -> CompileResult<()> {
        let mut used = HashMap::<&str, &DatabaseBlock>::new();
        for database in self.databases() {
            let Some(name) = database.fallback() else {
                continue;
            };
            let origin = &database.entry("fallback").expect("fallback entry").origin;
            if name == database.name {
                return Err(CompileError::at(format!("Database `{name}` can't be its own fallback"), origin));
            }
            let Some(fallback) = self.database(name) else {
                return Err(CompileError::at(
                    format!("The fallback `{name}` of database `{}` is not declared", database.name),
                    origin,
                ));
            };
            if let Some(first) = used.insert(name, database) {
                return Err(CompileError::at(
                    format!(
                        "Database `{name}` is already the fallback of `{}`; a database can be the fallback of only \
                         one database",
                        first.name
                    ),
                    origin,
                ));
            }
            for key in ["models_folder", "prefix", "transform", "fallback"] {
                if let Some(entry) = fallback.entry(key) {
                    return Err(CompileError::at(
                        format!(
                            "Database `{name}` is the fallback of `{}`, so it uses that database's models and can't \
                             declare `{key}`",
                            database.name
                        ),
                        &entry.origin,
                    ));
                }
            }
            if fallback.kind() != database.kind() {
                return Err(CompileError::at(
                    format!(
                        "The fallback `{name}` of database `{}` must use the same database ({}), because it \
                         receives the same migrations",
                        database.name,
                        database.kind().map(DatabaseKind::as_str).unwrap_or("?")
                    ),
                    origin,
                ));
            }
        }
        Ok(())
    }

    /// Two databases may share a folder (the same models against two
    /// servers), but one folder can't sit inside another's: its files would
    /// be read by both.
    fn validate_models_folders(&self) -> CompileResult<()> {
        let folders = self
            .databases()
            .filter_map(|database| Some((database, normalize(database.models_folder()?))))
            .collect::<Vec<_>>();
        for (index, (database, folder)) in folders.iter().enumerate() {
            for (other, other_folder) in &folders[index + 1..] {
                if folder != other_folder && (folder.starts_with(other_folder) || other_folder.starts_with(folder)) {
                    return Err(CompileError::at(
                        format!(
                            "The models folders of `{}` and `{}` are nested, so one would read the other's files; \
                             use separate folders",
                            database.name, other.name
                        ),
                        &database.entry("models_folder").expect("models folder").origin,
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_workspaces(&self, block: &WorkspaceBlock) -> CompileResult<()> {
        if block.workspaces.is_empty() {
            return Err(CompileError::at(
                "The `workspace` block declares no workspace: `workspace { dev { database Main } }`",
                &block.origin,
            ));
        }
        let mut names = HashMap::<&str, &SourceOrigin>::new();
        for workspace in &block.workspaces {
            if let Some(first) = names.insert(workspace.name.as_str(), &workspace.origin) {
                return Err(CompileError::at(
                    format!("Workspace `{}` is declared more than once", workspace.name),
                    &workspace.origin,
                )
                .with_related("first declaration is here", first));
            }
            self.validate_workspace(workspace)?;
        }
        Ok(())
    }

    fn validate_workspace(&self, workspace: &WorkspaceConfig) -> CompileResult<()> {
        let scope = format!("workspace `{}`", workspace.name);
        let mut keys = HashMap::<&str, &SourceOrigin>::new();
        for entry in &workspace.entries {
            if let Some(first) = keys.insert(entry.key.as_str(), &entry.origin) {
                return Err(CompileError::at(
                    format!("`{}` is declared more than once in {scope}", entry.key),
                    &entry.origin,
                )
                .with_related("first declaration is here", first));
            }
            match entry.key.as_str() {
                "database" => {
                    if !matches!(entry.value, ConfigValue::Ident(_)) {
                        return Err(CompileError::at(
                            format!(
                                "A workspace names one of the `database` blocks: `database Main`. The database \
                                 settings of {scope} move into that block"
                            ),
                            &entry.origin,
                        ));
                    }
                }
                "databases" => {
                    let valid = matches!(&entry.value, ConfigValue::Array(values)
                        if values.iter().all(|value| matches!(value, ConfigValue::Ident(_))));
                    if !valid {
                        return Err(CompileError::at(
                            format!("`databases` in {scope} lists database blocks: `databases [Main, Billing]`"),
                            &entry.origin,
                        ));
                    }
                }
                "with_multi_database" => {
                    if !matches!(entry.value, ConfigValue::Boolean(_)) {
                        return Err(CompileError::at(
                            format!("`with_multi_database` in {scope} must be `true` or `false`"),
                            &entry.origin,
                        ));
                    }
                }
                key if DATABASE_KEYS.contains(&key) || removed_setting(key).is_some() => {
                    return Err(CompileError::at(
                        format!(
                            "`{key}` belongs in a `database` block; {scope} only names the databases it runs \
                             (`database Main`)"
                        ),
                        &entry.origin,
                    ));
                }
                key => {
                    return Err(CompileError::at(
                        format!(
                            "Unknown setting `{key}` in {scope}; expected database, or with_multi_database and databases"
                        ),
                        &entry.origin,
                    ));
                }
            }
        }

        let single = workspace.entry("database");
        let several = workspace.entry("databases");
        let multi = workspace.entry("with_multi_database");
        match (single, several) {
            (Some(entry), Some(_)) => {
                return Err(CompileError::at(
                    format!("{scope} declares both `database` and `databases`; keep one"),
                    &entry.origin,
                ));
            }
            (None, None) => {
                return Err(CompileError::at(
                    format!(
                        "{scope} names no database: `database Main`, or `with_multi_database true` with \
                         `databases [Main, Billing]`"
                    ),
                    &workspace.origin,
                ));
            }
            (Some(entry), None) if workspace.is_multi_database() => {
                return Err(CompileError::at(
                    format!(
                        "{scope} sets `with_multi_database true`, so it lists its databases with `databases [...]`"
                    ),
                    &entry.origin,
                ));
            }
            (None, Some(entry)) if !workspace.is_multi_database() => {
                return Err(CompileError::at(
                    format!("`databases` in {scope} needs `with_multi_database true`"),
                    &entry.origin,
                ));
            }
            _ => {}
        }
        if let (Some(entry), Some(_)) = (multi, single)
            && !workspace.is_multi_database()
        {
            return Err(CompileError::at(
                format!("{scope} names one database, so `with_multi_database false` can be removed"),
                &entry.origin,
            ));
        }

        let origin = single.or(several).map(|entry| &entry.origin).expect("database entry");
        let names = workspace.database_names();
        if several.is_some() && names.len() < 2 {
            return Err(CompileError::at(
                format!(
                    "{scope} lists fewer than two databases; name one with `database {}`",
                    names.first().copied().unwrap_or("Main")
                ),
                origin,
            ));
        }
        let mut seen = HashSet::new();
        for name in names {
            if !seen.insert(name) {
                return Err(CompileError::at(format!("Database `{name}` is listed more than once in {scope}"), origin));
            }
            let Some(database) = self.database(name) else {
                return Err(CompileError::at(format!("{scope} uses database `{name}`, which is not declared"), origin));
            };
            if let Some(primary) = self.primary_of(name) {
                return Err(CompileError::at(
                    format!(
                        "{scope} uses `{name}`, the fallback of `{}`; a fallback runs only when its primary fails",
                        primary.name
                    ),
                    origin,
                ));
            }
            require_models_folder(database)?;
        }
        Ok(())
    }
}

/// What a removed setting became, for its error.
fn removed_setting(key: &str) -> Option<&'static str> {
    Some(match key {
        "min_connection" | "max_connection" | "with_logger" => {
            "moved out of the schema: pass it when connecting, `dinoco::connect().max_connections(20).min_connections(5).with_logger(true).await`"
        }
        "imports" => "was removed: a database reads every `.dinoco` file in its models_folder",
        "custom_derives" => {
            "was removed; customize generated code from a transform (`transform = { file_name = \"transform.rs\" }`)"
        }
        "migration_engine" => "was removed; migrations are always generated from the models, so delete this entry",
        "query_mode" => "was removed together with `find_batch(...)`; delete this entry",
        _ => return None,
    })
}

fn require_env(entry: &ConfigEntry, scope: &str) -> CompileResult<()> {
    match &entry.value {
        ConfigValue::Env(name) if !name.trim().is_empty() => Ok(()),
        ConfigValue::Env(_) => {
            Err(CompileError::at(format!("The variable of `{}` in {scope} can't be empty", entry.key), &entry.origin))
        }
        _ => Err(CompileError::at(
            format!("`{}` in {scope} only accepts `env(\"NAME\")`, so no secret is written in the schema", entry.key),
            &entry.origin,
        )),
    }
}

fn require_models_folder(database: &DatabaseBlock) -> CompileResult<()> {
    if database.models_folder().is_none() {
        return Err(CompileError::at(
            format!(
                "Database `{}` needs a models_folder: the folder of `dinoco/` with its `.dinoco` files, \
                 `models_folder = \"entities/{}\"`",
                database.name,
                database.snake_name()
            ),
            &database.origin,
        ));
    }
    Ok(())
}

/// A path relative to `dinoco/` that stays inside it.
fn validate_relative_path(path: &str, entry: &ConfigEntry, scope: &str, key: &str) -> CompileResult<()> {
    let relative = Path::new(path);
    let inside = !path.trim().is_empty()
        && !relative.is_absolute()
        && relative.components().all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
        && relative.components().any(|component| matches!(component, Component::Normal(_)));
    if !inside {
        return Err(CompileError::at(
            format!("`{key}` in {scope} must be a path inside `dinoco/`, without `..`: `entities/main`"),
            &entry.origin,
        ));
    }
    Ok(())
}

fn normalize(path: &str) -> PathBuf {
    Path::new(path).components().filter(|component| matches!(component, Component::Normal(_))).collect()
}

/// Every `.dinoco` file under `folder`, sorted by path.
fn dinoco_files(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("dinoco") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// A models file declares models and enums only.
fn check_models_file(schema: &Schema) -> CompileResult<()> {
    for item in &schema.items {
        match item {
            SchemaItem::Model(_) | SchemaItem::Enum(_) => {}
            SchemaItem::Import(import) => {
                return Err(CompileError::at(
                    "Imports were removed: every `.dinoco` file in a models_folder shares one scope, so delete the \
                     import",
                    &import.origin,
                ));
            }
            SchemaItem::Config(config) => {
                return Err(CompileError::at(
                    "`config { ... }` was replaced by `database` blocks in `schema.dinoco`",
                    &config.origin,
                ));
            }
            SchemaItem::Database(database) => {
                return Err(CompileError::at(
                    "Only `schema.dinoco` declares databases; a models folder holds models and enums",
                    &database.origin,
                ));
            }
            SchemaItem::Workspace(workspace) => {
                return Err(CompileError::at(
                    "Only `schema.dinoco` declares workspaces; a models folder holds models and enums",
                    &workspace.origin,
                ));
            }
        }
    }
    Ok(())
}

/// The name a model or enum is generated with in a multi-database
/// workspace: `prefix = "billing"` makes `Invoice` `BillingInvoice`.
pub fn prefixed_name(prefix: Option<&str>, name: &str) -> String {
    match prefix {
        Some(prefix) => format!("{}{name}", pascal_case(prefix)),
        None => name.to_string(),
    }
}
