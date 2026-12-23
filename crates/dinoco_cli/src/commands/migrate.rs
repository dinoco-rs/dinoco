use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use sha2::{Digest, Sha256};

pub use super::review::GenerateOptions;
use super::review::{Decisions, change_kind, render_plan};
use crate::db::CliDatabase;
use crate::error::{CliError, WithCliError};
use crate::prompt;
use crate::schema::{
    Database, DatabaseTarget, Questions, RuntimeConfig, SAVED_SCHEMA_DIR, SchemaSource, Target, select_target,
};
use crate::sql::{
    EnumValueReplacement, MigrationPlan, MigrationStep, PlanOptions, SqliteForeignKeyCheck, SqliteTableRebuild,
    desired_database_schema, fit_schema_identifiers, plan_database_migration, plan_database_migration_with,
    plan_sqlite_database_migration, plan_sqlite_database_migration_with,
};
use crate::ui::{self, Change};

const MIGRATION_CHECKSUM_MARKER: &str = "-- dinoco-checksum: ";
const MIGRATION_CHECKSUM_PLACEHOLDER: &str = "__DINOCO_INTERNAL_SHA256_PLACEHOLDER_7F43A9C2__";
const SQLITE_REBUILD_MARKER: &str = "dinoco-sqlite-table-rebuild";
const WORKSPACE_QUESTION: &str = "Which workspace do you want to apply the migrations to?";

/// `dinoco migrate generate` with default options: decisions are asked for
/// interactively, or taken from the `DINOCO_CLI_CONFIRM_*` environment
/// variables.
pub async fn generate(workspace: Option<String>) -> anyhow::Result<()> {
    generate_with(GenerateOptions { workspace, ..GenerateOptions::default() }).await
}

/// How the migration being generated relates to the migration history.
enum Mode {
    /// The database matches its history: the migration is the schema change.
    Normal,
    /// The database has tables but no history: they are adopted as the
    /// first migration.
    Baseline,
    /// The database was changed outside migrations: this database is
    /// repaired, and only the schema change is recorded for the others.
    RepairDrift(MigrationPlan),
}

/// `dinoco migrate generate`: generates and applies a migration for each
/// database of the workspace (or the one `--database` names), applies it to
/// the database's fallback too, then regenerates the models once.
pub async fn generate_with(options: GenerateOptions) -> anyhow::Result<()> {
    let decisions = Decisions::new(&options)?;
    let target = select_target(
        options.workspace.as_deref(),
        options.database.as_deref(),
        options.schema_from.as_deref(),
        Questions {
            workspace: WORKSPACE_QUESTION,
            database: Some("Which database do you want to generate the migration for?"),
            schema: Some("Which models do you want to apply?"),
        },
    )?;
    // A table or enum name means something in one database only.
    if target.databases.len() > 1
        && !(options.renames.is_empty() && options.rejected_renames.is_empty() && options.enum_replacements.is_empty())
    {
        return Err(CliError::usage("--rename, --no-rename and --replace-enum-value apply to one database.")
            .detail(
                "Databases",
                target.databases.iter().map(|database| database.name.as_str()).collect::<Vec<_>>().join(", "),
            )
            .hint("Pass --database too, to pick the database they apply to.")
            .into());
    }

    let mut regenerate = false;
    let mut fallback_failure = None;
    for database in &target.databases {
        // Each database answers its own questions: a rename confirmed for
        // one has nothing to match in the next.
        if !generate_database(&target, database, decisions.clone()).await? {
            continue;
        }
        regenerate = true;
        // The database has every migration now; its fallback receives them.
        if let Some(fallback) = target.fallback_of(&database.name) {
            if let Err(error) = apply_migrations(&target, &fallback.name, &database.schema).await {
                fallback_failure = Some((database.name.clone(), fallback.name.clone(), error));
                break;
            }
        }
    }

    if regenerate {
        crate::runner::generate_models(&target)?;
        ui::success("Rust models generated at dinoco/models/");
    }
    if let Some((primary, fallback, error)) = fallback_failure {
        return Err(error.context(
            CliError::failure(format!(
                "The migrations of `{primary}` could not be applied to its fallback `{fallback}`."
            ))
            .reason(format!("`{primary}` is migrated and the models were regenerated, but `{fallback}` is behind."))
            .hint(format!(
                "Fix the cause below, then run `{} --database {primary}`.",
                super::command_line("migrate run", target.workspace())
            )),
        ));
    }
    Ok(())
}

/// Generates the migration of one database of `target`, and applies it unless
/// `--create-only`. Returns whether the database now has every migration
/// applied, so its fallback receives them and the models are regenerated.
async fn generate_database(
    target: &Target,
    database: &DatabaseTarget,
    mut decisions: Decisions,
) -> anyhow::Result<bool> {
    let schema = &database.schema;
    let workspace = target.workspace();
    let config = target.runtime_config(&database.name)?;
    let migrations_root = target.migrations_dir(&database.name);
    print_target(target, &config, Some(&database.source), &migrations_root);
    ensure_names_fit(schema, config.database)?;

    let db = CliDatabase::connect(&config).await?;
    db.adopt_legacy_migration_history().await?;
    let mut migrations = migration_dirs(&migrations_root)?;
    migrations.sort();

    fs::create_dir_all(&migrations_root)?;
    let upgraded = upgrade_legacy_migration_artifacts(&migrations)?;
    if upgraded > 0 {
        ui::info(format!(
            "Upgraded {} to the current artifact layout.",
            ui::plural(upgraded, "legacy migration", "legacy migrations")
        ));
    }

    let current = db.inspect_schema().await?;
    let history = inspect_sqlite_migration_history(&db, &config, &migrations).await?;
    let server_history = inspect_server_migration_history(&db, &config, &migrations).await?;
    let desired = inspect_shadow_schema(&db, &config, schema).await?;
    if let Some(server_history) = &server_history {
        let pending = server_history.pending_names(&migrations)?;
        if !pending.is_empty() {
            return Err(pending_migrations_error(&pending, workspace).into());
        }
    }
    if let Some(history) = &history {
        let pending = history.pending_names(&migrations)?;
        if !pending.is_empty() {
            let drift = plan_migration(&db, &history.expected, &current);
            if drift.steps.is_empty() {
                return Err(pending_migrations_error(&pending, workspace).into());
            }
            if history.applied.is_empty() && (!current.tables.is_empty() || !current.enums.is_empty()) {
                return Err(CliError::failure(
                    "Cannot adopt an untracked SQLite baseline while local migrations are pending.",
                )
                .detail("Pending", pending.join(", "))
                .reason("Dinoco cannot tell whether the existing tables already contain those migrations.")
                .hint("Back up the database and reconcile it with the pending migrations, then run the command again.")
                .into());
            }
            ensure_not_create_only(&decisions, "The database has schema drift that has to be repaired first.")?;

            repair_pending_history_drift(&db, history, drift, &decisions).await?;
            ui::success("SQLite schema drift repaired against applied history. No migration was generated.");
            ui::text(format!(
                "Run `{}` to apply the pending migrations: {}.",
                super::command_line("migrate run", workspace),
                pending.join(", ")
            ));
            return Ok(false);
        }
    }

    let initial_plan = plan_migration_with(&db, &desired, &current, &decisions.plan_options());
    if let Some(server_history) =
        server_history.as_ref().filter(|history| !history.applied.is_empty() && history.expected.is_none())
    {
        ensure_not_create_only(
            &decisions,
            "The migration history was written by an earlier release and has to be adopted first.",
        )?;
        if initial_plan.steps.is_empty() {
            decisions.approve_history_adoption()?;
            let latest = server_history.applied.last().expect("legacy history is not empty");
            db.record_server_schema_snapshot(latest, &current).await?;
            persist_legacy_checksums(&db, history.as_ref(), Some(server_history)).await?;
            crate::watch::sync(&db, schema, &config).await?;
            ui::success("Legacy migration history adopted with a canonical schema snapshot.");
            return Ok(true);
        }
        ui::info("Legacy migration history will be normalized through a new data-preserving migration.");
    }

    let history_expected = history
        .as_ref()
        .map(|history| &history.expected)
        .or_else(|| server_history.as_ref().and_then(|history| history.expected.as_ref()));
    let history_drift = history_expected.map(|expected| {
        if server_history.as_ref().is_some_and(|history| !history.tracks_indexes) {
            let mut compatible_expected = expected.clone();
            for table in &mut compatible_expected.tables {
                if let Some(current_table) = current.tables.iter().find(|current| current.name == table.name) {
                    table.indexes = current_table.indexes.clone();
                }
            }
            plan_migration(&db, &compatible_expected, &current)
        } else {
            plan_migration(&db, expected, &current)
        }
    });
    let has_schema = !current.tables.is_empty() || !current.enums.is_empty();
    let untracked_sqlite_schema = history.as_ref().is_some_and(|history| history.applied.is_empty() && has_schema);
    let untracked_server_schema =
        server_history.as_ref().is_some_and(|history| history.applied.is_empty() && has_schema);
    let mode = if untracked_sqlite_schema || untracked_server_schema {
        print_untracked_schema(&current);
        if !initial_plan.steps.is_empty() {
            render_plan("Differences", &initial_plan, describe_step);
            return Err(CliError::failure(
                "Dinoco will not modify an existing untracked database while creating its baseline.",
            )
            .reason("The existing tables do not match the Dinoco schema. No schema changes were applied.")
            .hint("Back up the database and reconcile the differences above manually, then run `dinoco migrate generate` again.")
            .into());
        }
        ensure_not_create_only(&decisions, "The existing tables have to be adopted as the migration baseline first.")?;
        decisions.approve_baseline()?;
        Mode::Baseline
    } else if let Some(drift) = history_drift.filter(|drift| !drift.steps.is_empty()) {
        print_schema_drift(&drift);
        ensure_drift_is_repairable(&drift)?;
        ensure_not_create_only(&decisions, "The database has schema drift that has to be repaired first.")?;
        decisions.approve_drift_repair()?;
        Mode::RepairDrift(drift)
    } else {
        Mode::Normal
    };

    // Planning repeats whenever an inferred rename is rejected, because the
    // rejected rename becomes a removal plus an addition.
    let (mut live_plan, mut migration_plan) = loop {
        let plan_options = decisions.plan_options();
        let mut live_plan = plan_migration_with(&db, &desired, &current, &plan_options);
        mark_unvalidated_legacy_foreign_keys(&db, &mut live_plan);
        let migration_plan = match &mode {
            Mode::Normal => live_plan.clone(),
            Mode::Baseline => {
                let mut plan = plan_database_migration(&desired, &crate::db::DatabaseSchema::default());
                for step in &mut plan.steps {
                    if let MigrationStep::CreateTable(item) = step {
                        item.if_not_exists = true;
                    }
                }
                plan
            }
            Mode::RepairDrift(drift) => {
                let expected = history_expected.expect("drift requires canonical migration history");
                let mut plan = plan_migration_with(&db, &desired, expected, &plan_options);
                make_table_drift_steps_idempotent(&mut live_plan, drift);
                make_table_drift_steps_idempotent(&mut plan, drift);
                plan
            }
        };
        let ambiguous = !live_plan.errors.is_empty() || !migration_plan.errors.is_empty();
        if !ambiguous && !prompt::is_interactive() {
            // Without prompts the inferred renames cannot change any more,
            // so a mistyped --rename is reported before what it was meant
            // to answer.
            decisions.check_rename_options(&[&live_plan, &migration_plan])?;
        }
        if ambiguous || !decisions.resolve_renames(&[&live_plan, &migration_plan], &current)? {
            break (live_plan, migration_plan);
        }
    };
    let repairing_drift = matches!(mode, Mode::RepairDrift(_));

    if migration_plan.steps.is_empty() && !repairing_drift {
        if decisions.create_only {
            ui::info("No schema changes were found. Nothing was written.");
            return Ok(false);
        }
        persist_legacy_checksums(&db, history.as_ref(), server_history.as_ref()).await?;
        ui::info("No schema changes were found.");
        crate::watch::sync(&db, schema, &config).await?;
        return Ok(true);
    }

    if migration_plan.steps.is_empty() {
        render_plan("Drift Repair", &live_plan, describe_step);
        ensure_plan_is_supported(&db, &live_plan)?;
        let mut repair_statements = Vec::new();
        append_checksum_statements(
            &db,
            &mut repair_statements,
            history.as_ref().map(|history| history.legacy_checksums.as_slice()).unwrap_or_default(),
        );
        repair_statements.extend(compile_plan(&db, live_plan));
        apply_statements(&db, &repair_statements).await.cli_error(|| {
            CliError::failure("The schema drift repair could not be applied.")
                .reason("The repair failed and all changes were rolled back.")
        })?;
        ensure_live_schema_matches(&db, &desired).await?;
        crate::watch::sync(&db, schema, &config).await?;
        ui::success("Schema drift repaired; no new migration was needed because the Dinoco schema did not change.");
        return Ok(true);
    }

    if repairing_drift && !live_plan.steps.is_empty() {
        render_plan("Drift Repair (this database only)", &live_plan, describe_step);
        ensure_plan_is_supported(&db, &live_plan)?;
    }
    let plan_title = match mode {
        Mode::Baseline => "Baseline Migration",
        _ => "Migration Plan",
    };
    render_plan(plan_title, &migration_plan, describe_step);
    ensure_plan_is_supported(&db, &migration_plan)?;
    if !decisions.create_only {
        ensure_rows_fit_plan(&db, &live_plan, &current).await?;
    }
    decisions.check_rename_options(&[&live_plan, &migration_plan])?;

    let replacements = decisions.resolve_enum_replacements(&db, &current, &desired_database_schema(schema)).await?;
    if !replacements.is_empty() {
        render_replacements(&replacements);
        for plan in [&mut live_plan, &mut migration_plan] {
            plan.steps.splice(0..0, replacements.iter().cloned().map(MigrationStep::ReplaceEnumValue));
        }
    }

    let migration_name = migration_name("generated");
    let preserved_tables = preexisting_created_tables(&migration_plan, &current);
    let down_statements = compile_down_plan(&db, &migration_plan, &migration_name, &preserved_tables);
    let migration_statements = compile_plan(&db, migration_plan.clone());
    let (up_sql, checksum) = compile_up_artifact(
        &db,
        &migration_name,
        &migration_statements,
        history.as_ref().map(|history| history.legacy_checksums.as_slice()).unwrap_or_default(),
    );
    let live_statements = compile_plan(&db, live_plan.clone());
    let live_sql = statements_sql(&live_statements);

    let migration_dir = migrations_root.join(&migration_name);
    ui::heading("Actions");
    ui::line(format!("1. Write {}/up.sql and down.sql", migration_dir.display()));
    if decisions.create_only {
        ui::line("The migration is not applied and the Rust models are not regenerated.");
    } else {
        if repairing_drift {
            ui::line(format!("2. Repair and migrate `{}`", config.title()));
        } else {
            ui::line(format!("2. Apply the migration to `{}`", config.title()));
        }
        match target.fallback_of(&database.name) {
            Some(fallback) => {
                ui::line(format!("3. Apply it to the fallback `{}`", fallback.name));
                ui::line("4. Regenerate the Rust models in dinoco/models/");
            }
            None => ui::line("3. Regenerate the Rust models in dinoco/models/"),
        }
    }
    ui::blank();

    let plans = if repairing_drift { vec![&live_plan, &migration_plan] } else { vec![&migration_plan] };
    let action = if decisions.create_only { "Write the migration files" } else { "Generate and apply this migration" };
    decisions.approve_plan(&plans, action, || {
        ui::heading(format!("{}/up.sql", migration_dir.display()));
        ui::text(up_sql.trim_end());
        if repairing_drift {
            ui::heading("SQL applied to this database");
            ui::text(live_sql.trim_end());
        }
        ui::blank();
    })?;

    let migration_dir = publish_migration_artifacts(
        &migrations_root,
        &database.name,
        &migration_name,
        &up_sql,
        &down_statements.join("\n\n"),
    )?;
    if decisions.create_only {
        ui::success(format!("Migration created: {}", migration_dir.display()));
        ui::info("It was not applied to the database.");
        ui::heading("Next steps");
        ui::line(format!("1. Review {}", migration_dir.join("up.sql").display()));
        ui::line(format!("2. Run `{}` to apply it", super::command_line("migrate run", workspace)));
        ui::line(format!(
            "3. Run `{}` to regenerate the Rust models",
            super::command_line("models generate", workspace)
        ));
        return Ok(false);
    }

    persist_legacy_checksums(&db, history.as_ref(), server_history.as_ref()).await?;
    let checksum = checksum.context("generated migration did not produce an integrity checksum")?;
    if let Err(error) = apply_migration_sql(&db, &migration_name, &live_sql, &checksum, true).await {
        if db.is_sqlite() {
            fs::remove_dir_all(&migration_dir)
                .with_context(|| format!("failed to remove incomplete migration {}", migration_dir.display()))?;
            return Err(error.context(
                CliError::failure("The generated migration could not be applied.")
                    .detail("Migration", &migration_name)
                    .reason("The migration failed, all changes were rolled back, and its files were removed.")
                    .hint("Fix the cause below, then run `dinoco migrate generate` again."),
            ));
        }
        return Err(error.context(
            CliError::failure("The generated migration could not be applied.")
                .detail("Migration", &migration_name)
                .detail("Files", migration_dir.display().to_string())
                .reason("The migration files were kept because the database may be partially changed.")
                .hint("Inspect the database, fix the cause below, then apply the migration with `dinoco migrate run`."),
        ));
    }
    ensure_live_schema_matches(&db, &desired).await?;
    if !db.is_sqlite() {
        db.record_server_schema_snapshot(&migration_name, &desired).await?;
    }
    crate::watch::sync(&db, schema, &config).await?;

    ui::success(format!("Migration generated and applied: {}", migration_dir.display()));
    Ok(true)
}

/// The Target section of one database. `source`: where its models come
/// from, for commands that read them.
fn print_target(target: &Target, config: &RuntimeConfig, source: Option<&SchemaSource>, migrations_root: &Path) {
    ui::heading("Target");
    let mut fields = Vec::new();
    if let Some(workspace) = target.workspace() {
        fields.push(("Workspace", workspace.to_string()));
    }
    fields.push(("Database", config.title()));
    if let Some(primary) = target.project.primary_of(&config.name) {
        fields.push(("Fallback of", primary.name.clone()));
    }
    fields.push(("Location", crate::db::redact_database_url(&config.database_url)));
    if let Some(source) = source {
        fields.push(("Models", target.source_label(&config.name, source)));
    }
    fields.push(("Migrations", format!("{}/", migrations_root.display())));
    ui::fields(&fields);
}

/// Table, column and enum names longer than the database keeps. PostgreSQL
/// would silently truncate them, so the database would never match the
/// schema, and MySQL would reject the migration halfway. Generated index,
/// constraint and pivot table names are already fitted to the limit.
fn ensure_names_fit(schema: &dinoco_compiler::Schema, database: Database) -> anyhow::Result<()> {
    let Some(limit) = database.identifier_limit() else {
        return Ok(());
    };
    let too_long = |name: &str| limit.fit(name.to_string()).len() != name.len();
    let desired = desired_database_schema(schema);
    let mut names = Vec::new();
    for table in &desired.tables {
        if too_long(&table.name) {
            names.push(format!("table `{}`", table.name));
        }
        names.extend(
            table
                .columns
                .iter()
                .filter(|column| too_long(&column.name))
                .map(|column| format!("column `{}.{}`", table.name, column.name)),
        );
    }
    names.extend(desired.enums.iter().filter(|item| too_long(&item.name)).map(|item| format!("enum `{}`", item.name)));
    if names.is_empty() {
        return Ok(());
    }

    let max = match limit {
        dinoco_compiler::IdentifierLimit::Bytes(max) => format!("{max} bytes"),
        dinoco_compiler::IdentifierLimit::Chars(max) => format!("{max} characters"),
    };
    Err(CliError::failure(format!("These names are longer than {} allows ({max}).", database.label()))
        .detail("Names", names.join(", "))
        .reason("The database would truncate or reject them, so it could never match the schema. Nothing was changed.")
        .hint("Shorten them: rename the field or enum, and give a long model a shorter @@table_name(\"...\").")
        .into())
}

fn pending_migrations_error(pending: &[String], workspace: Option<&str>) -> CliError {
    CliError::failure("Cannot generate a migration while local migrations are pending.")
        .detail("Pending", pending.join(", "))
        .reason("A new migration has to be planned against a database that has every existing migration applied.")
        .hint(format!("Run `{}` first, then generate again.", super::command_line("migrate run", workspace)))
}

fn ensure_not_create_only(decisions: &Decisions, reason: &str) -> Result<(), CliError> {
    if !decisions.create_only {
        return Ok(());
    }
    Err(CliError::usage("--create-only cannot be used for this database right now.")
        .reason(format!("{reason} That changes the database, which --create-only never does."))
        .hint("Run the command without --create-only."))
}

fn render_replacements(replacements: &[EnumValueReplacement]) {
    ui::heading("Data Changes");
    for item in replacements {
        ui::change(
            Change::Modify,
            format!(
                "Replace `{}` with `{}` in `{}.{}` ({})",
                item.from,
                item.to,
                item.table,
                item.column,
                ui::plural(item.rows as usize, "row", "rows")
            ),
        );
    }
}

async fn inspect_shadow_schema(
    _primary: &CliDatabase,
    config: &RuntimeConfig,
    schema: &dinoco_compiler::Schema,
) -> anyhow::Result<crate::db::DatabaseSchema> {
    if config.database != Database::Sqlite {
        let mut desired = desired_database_schema(schema);
        if config.database == Database::Mysql {
            // MySQL stores ENUM values inline and does not persist the Dinoco enum type name.
            // Normalize that non-observable name so snapshots and live introspection compare
            // the actual database representation instead of reporting perpetual drift.
            for column in desired.tables.iter_mut().flat_map(|table| &mut table.columns) {
                if let dinoco_engine::MigrationColumnType::Enum { name, .. } = &mut column.ty {
                    name.clear();
                }
            }
            // For the same reason MySQL has no standalone enum types to create
            // or to find when the database is inspected.
            desired.enums.clear();
        }
        return Ok(desired);
    }

    let shadow_file = tempfile::Builder::new()
        .prefix("dinoco-shadow-")
        .suffix(".sqlite")
        .tempfile()
        .context("failed to create a secure SQLite shadow database")?;
    let mut shadow_config = config.clone();
    shadow_config.database_url = shadow_file.path().to_string_lossy().into_owned();
    let shadow = CliDatabase::connect(&shadow_config).await?;

    for item in schema.enums() {
        for statement in shadow.compile_create_enum_migration(dinoco_engine::CreateEnumMigration {
            name: item.name.clone(),
            values: item.values.clone(),
        }) {
            shadow.execute(&statement).await?;
        }
    }
    for migration in crate::sql::generate_create_table_migrations(schema) {
        // SQLite accepts references to tables created later, and cannot add a foreign
        // key with ALTER TABLE. Keep constraints inline in the shadow schema.
        shadow.execute(&shadow.compile_create_table_migration(migration)).await?;
    }
    for table in desired_database_schema(schema).tables {
        for index in table.indexes.iter().filter(|index| !crate::sql::index_is_primary_key(index, &table)).cloned() {
            shadow
                .execute(&shadow.compile_create_index_migration(dinoco_engine::CreateIndexMigration {
                    table: table.name.clone(),
                    index,
                }))
                .await?;
        }
    }
    let inspected = shadow.inspect_schema().await?;
    drop(shadow);
    drop(shadow_file);
    Ok(inspected)
}

#[doc(hidden)]
pub struct ValidatedMigration {
    pub execution_sql: String,
    pub checksum: String,
    pub generated: bool,
}

struct SqliteMigrationHistory {
    expected: crate::db::DatabaseSchema,
    applied: BTreeSet<String>,
    legacy_checksums: Vec<(String, String)>,
    validated: BTreeMap<String, ValidatedMigration>,
}

struct ServerMigrationHistory {
    history_exists: bool,
    expected: Option<crate::db::DatabaseSchema>,
    tracks_indexes: bool,
    applied: BTreeSet<String>,
    legacy_checksums: Vec<(String, String)>,
    validated: BTreeMap<String, ValidatedMigration>,
}

impl ServerMigrationHistory {
    fn pending_names(&self, migrations: &[PathBuf]) -> anyhow::Result<Vec<String>> {
        migrations
            .iter()
            .map(|migration| migration_directory_name(migration))
            .filter(|name| name.as_ref().map(|name| !self.applied.contains(name)).unwrap_or(true))
            .collect()
    }
}

async fn inspect_server_migration_history(
    primary: &CliDatabase,
    config: &RuntimeConfig,
    migrations: &[PathBuf],
) -> anyhow::Result<Option<ServerMigrationHistory>> {
    if config.database == Database::Sqlite {
        return Ok(None);
    }

    let local = migrations
        .iter()
        .map(|path| Ok((migration_directory_name(path)?, path)))
        .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
    let metadata = primary.migration_metadata().await?;
    let history_exists = metadata.history_exists;
    let applied = metadata.applied.into_iter().collect::<BTreeSet<_>>();
    let recorded_checksums = metadata.checksums;
    let checksums_required = metadata.checksums_required;
    let schema_snapshots = metadata.schema_snapshots;
    let schema_snapshots_required = metadata.schema_snapshots_required;
    if checksums_required && recorded_checksums.is_none() && !applied.is_empty() {
        anyhow::bail!(
            "Migration checksum metadata is missing: this database requires the `dinoco_migration_checksums` table. Restore it from a trusted backup before continuing."
        );
    }

    validate_history_shape(&local, &applied, recorded_checksums.as_ref())?;
    if schema_snapshots_required && schema_snapshots.is_none() && !applied.is_empty() {
        anyhow::bail!(
            "Canonical migration schema snapshots are missing. Restore `dinoco_migration_schemas` from a trusted backup before continuing."
        );
    }
    if let Some(snapshots) = &schema_snapshots {
        let orphaned = snapshots.keys().filter(|name| !applied.contains(*name)).cloned().collect::<Vec<_>>();
        if !orphaned.is_empty() {
            anyhow::bail!("Migration schema snapshot metadata is inconsistent for: {}.", orphaned.join(", "));
        }
    }
    let mut tracks_indexes = true;
    let mut lacks_literal_defaults = false;
    let mut expected = if let Some(latest) = applied.last() {
        match schema_snapshots.as_ref() {
            Some(snapshots) => {
                let snapshot = snapshots
                    .get(latest)
                    .with_context(|| format!("Applied migration `{latest}` has no canonical schema snapshot"))?;
                let snapshot_value: serde_json::Value = serde_json::from_str(snapshot)
                    .with_context(|| format!("canonical schema snapshot for migration `{latest}` is invalid"))?;
                tracks_indexes = snapshot_tracks_indexes(&snapshot_value);
                lacks_literal_defaults = snapshot_value.get(crate::db::SNAPSHOT_LITERAL_DEFAULTS_KEY).is_none();
                let mut expected = serde_json::from_value(snapshot_value)
                    .with_context(|| format!("canonical schema snapshot for migration `{latest}` is invalid"))?;
                // Snapshots recorded before 2.1.5 keep generated names longer than the
                // database stores (PostgreSQL truncated them on creation).
                fit_schema_identifiers(&mut expected, config.database.identifier_limit());
                Some(expected)
            }
            None => None,
        }
    } else {
        Some(crate::db::DatabaseSchema::default())
    };
    if lacks_literal_defaults && let Some(expected) = &mut expected {
        adopt_unread_literal_defaults(expected, &primary.inspect_schema().await?);
    }

    let mut legacy_checksums = Vec::new();
    let mut validated = BTreeMap::new();
    for (name, path) in local {
        let sql_path = migration_sql_path(path)?;
        let sql = fs::read_to_string(&sql_path).with_context(|| format!("failed to read {}", sql_path.display()))?;
        let checksum = server_migration_checksum(&sql);
        if applied.contains(&name) {
            match recorded_checksums.as_ref() {
                Some(recorded) if !recorded.contains_key(&name) => {
                    anyhow::bail!(
                        "Migration checksum metadata is incomplete: applied migration `{name}` has no checksum row. Restore the missing checksum record from a trusted backup before continuing."
                    );
                }
                Some(recorded) if recorded.get(&name) != Some(&checksum) => {
                    let original = recorded.get(&name).expect("checksum presence was checked");
                    anyhow::bail!(
                        "Applied migration `{name}` was modified after it ran: its current SQL checksum is {checksum}, but the database recorded {original}. Restore the original migration file before continuing."
                    );
                }
                Some(_) => {}
                None => legacy_checksums.push((name.clone(), checksum.clone())),
            }
        }

        let stripped = legacy_generated_migration_sql(primary, &name, &sql);
        let generated = stripped.is_some();
        let execution_sql = stripped.unwrap_or(sql);
        validated.insert(name, ValidatedMigration { execution_sql, checksum, generated });
    }

    Ok(Some(ServerMigrationHistory { history_exists, expected, tracks_indexes, applied, legacy_checksums, validated }))
}

/// A snapshot taken from the live database before 2.1.6 records string, enum
/// and negative number defaults as no default, because they were not read
/// back. Takes those defaults from the live columns instead of reporting
/// them as drift.
#[doc(hidden)]
pub fn adopt_unread_literal_defaults(expected: &mut crate::db::DatabaseSchema, live: &crate::db::DatabaseSchema) {
    use dinoco_engine::MigrationDefault;

    for table in &mut expected.tables {
        let Some(live_table) = live.tables.iter().find(|live| live.name == table.name) else {
            continue;
        };
        for column in table.columns.iter_mut().filter(|column| column.default.is_none()) {
            let live_default =
                live_table.columns.iter().find(|live| live.name == column.name).and_then(|live| match &live.default {
                    Some(MigrationDefault::String(_)) => live.default.clone(),
                    Some(MigrationDefault::Integer(value)) if *value < 0 => live.default.clone(),
                    Some(MigrationDefault::Float(value)) if *value < 0.0 => live.default.clone(),
                    _ => None,
                });
            column.default = live_default;
        }
    }
}

fn snapshot_tracks_indexes(snapshot: &serde_json::Value) -> bool {
    snapshot
        .get("tables")
        .and_then(serde_json::Value::as_array)
        .is_none_or(|tables| tables.is_empty() || tables.iter().all(|table| table.get("indexes").is_some()))
}

fn validate_history_shape(
    local: &BTreeMap<String, &PathBuf>,
    applied: &BTreeSet<String>,
    recorded_checksums: Option<&BTreeMap<String, String>>,
) -> anyhow::Result<()> {
    let missing_directories = applied.iter().filter(|name| !local.contains_key(*name)).cloned().collect::<Vec<_>>();
    if !missing_directories.is_empty() {
        anyhow::bail!(
            "Migration history cannot be verified because applied migration directories are missing: {}.",
            missing_directories.join(", ")
        );
    }

    let mut found_pending = false;
    for name in local.keys() {
        if applied.contains(name) {
            if found_pending {
                anyhow::bail!(
                    "Migration history order is inconsistent: applied migration `{name}` appears after a pending migration."
                );
            }
        } else {
            found_pending = true;
        }
    }

    if let Some(recorded_checksums) = recorded_checksums {
        let orphaned = recorded_checksums.keys().filter(|name| !applied.contains(*name)).cloned().collect::<Vec<_>>();
        if !orphaned.is_empty() {
            anyhow::bail!(
                "Migration checksum metadata is inconsistent: checksum rows exist without matching applied history records for: {}.",
                orphaned.join(", ")
            );
        }
    }
    Ok(())
}

impl SqliteMigrationHistory {
    fn pending_names(&self, migrations: &[PathBuf]) -> anyhow::Result<Vec<String>> {
        migrations
            .iter()
            .map(|migration| migration_directory_name(migration))
            .filter(|name| name.as_ref().map(|name| !self.applied.contains(name)).unwrap_or(true))
            .collect()
    }
}

async fn inspect_sqlite_migration_history(
    primary: &CliDatabase,
    config: &RuntimeConfig,
    migrations: &[PathBuf],
) -> anyhow::Result<Option<SqliteMigrationHistory>> {
    if config.database != Database::Sqlite {
        return Ok(None);
    }

    let local = migrations
        .iter()
        .map(|path| Ok((migration_directory_name(path)?, path)))
        .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
    let metadata = primary.sqlite_migration_metadata().await?;
    let applied = metadata.applied.into_iter().collect::<BTreeSet<_>>();
    let recorded_checksums = metadata.checksums;
    let checksums_required = metadata.checksums_required;
    if checksums_required && recorded_checksums.is_none() && !applied.is_empty() {
        anyhow::bail!(
            "Migration checksum metadata is missing: this database requires the `dinoco_migration_checksums` table. Restore it from a trusted backup before continuing."
        );
    }

    let missing_directories = applied.iter().filter(|name| !local.contains_key(*name)).cloned().collect::<Vec<_>>();
    if !missing_directories.is_empty() {
        anyhow::bail!(
            "Migration history cannot be verified because applied migration directories are missing: {}.",
            missing_directories.join(", ")
        );
    }

    let mut found_pending = false;
    for name in local.keys() {
        if applied.contains(name) {
            if found_pending {
                anyhow::bail!(
                    "Migration history order is inconsistent: applied migration `{name}` appears after a pending migration."
                );
            }
        } else {
            found_pending = true;
        }
    }

    if let Some(recorded_checksums) = &recorded_checksums {
        let orphaned = recorded_checksums.keys().filter(|name| !applied.contains(*name)).cloned().collect::<Vec<_>>();
        if !orphaned.is_empty() {
            anyhow::bail!(
                "Migration checksum metadata is inconsistent: checksum rows exist without matching applied history records for: {}.",
                orphaned.join(", ")
            );
        }
    }

    let shadow_file = tempfile::Builder::new()
        .prefix("dinoco-history-")
        .suffix(".sqlite")
        .tempfile()
        .context("failed to create a secure SQLite history database")?;
    let mut shadow_config = config.clone();
    shadow_config.database_url = shadow_file.path().to_string_lossy().into_owned();
    let shadow = CliDatabase::connect(&shadow_config).await?;
    let inspection = async {
        shadow.execute_transaction(&[shadow.compile_create_migrations_table()]).await?;
        let mut legacy_checksums = Vec::new();
        let mut validated = BTreeMap::new();
        let mut expected = None;
        for (name, path) in &local {
            let sql_path = migration_sql_path(path)?;
            let sql =
                fs::read_to_string(&sql_path).with_context(|| format!("failed to read {}", sql_path.display()))?;
            let checksum = migration_checksum(&shadow, name, &sql)?;
            let generated = contains_checksum_marker(&sql);
            if applied.contains(name) {
                match recorded_checksums.as_ref() {
                    Some(recorded_checksums) if !recorded_checksums.contains_key(name) => {
                        anyhow::bail!(
                            "Migration checksum metadata is incomplete: applied migration `{name}` has no checksum row. Restore the missing `dinoco_migration_checksums` record from a trusted backup before continuing."
                        );
                    }
                    Some(recorded_checksums) if recorded_checksums.get(name) != Some(&checksum) => {
                        let recorded = recorded_checksums.get(name).expect("checksum presence was checked");
                        anyhow::bail!(
                            "Applied migration `{name}` was modified after it ran: its current SQL checksum is {checksum}, but the database recorded {recorded}. Restore the original migration file before continuing."
                        );
                    }
                    Some(_) => {}
                    None if generated => {
                        anyhow::bail!(
                            "Migration checksum metadata is missing: applied generated migration `{name}` requires the `dinoco_migration_checksums` table. Restore it from a trusted backup before continuing."
                        );
                    }
                    None => legacy_checksums.push((name.clone(), checksum.clone())),
                }
            } else if expected.is_none() {
                expected = Some(shadow.inspect_schema().await?);
            }

            let execution_sql = if generated {
                managed_sqlite_migration_sql(&sql)?
            } else {
                legacy_generated_migration_sql(&shadow, name, &sql).unwrap_or_else(|| sql.clone())
            };
            let state = if applied.contains(name) { "applied" } else { "pending" };
            shadow.replay_sqlite_history_migration(execution_sql.clone(), generated).await.with_context(|| {
                format!("failed to safely replay {state} migration `{name}` in the SQLite history database")
            })?;
            validated.insert(name.clone(), ValidatedMigration { execution_sql, checksum, generated });
        }
        let expected = match expected {
            Some(expected) => expected,
            None => shadow.inspect_schema().await?,
        };
        Ok((expected, legacy_checksums, validated))
    }
    .await;
    drop(shadow);
    drop(shadow_file);

    let (expected, legacy_checksums, validated) = inspection?;
    Ok(Some(SqliteMigrationHistory { expected, applied, legacy_checksums, validated }))
}

fn migration_directory_name(path: &Path) -> anyhow::Result<String> {
    path.file_name().and_then(|name| name.to_str()).map(str::to_string).context("invalid migration directory name")
}

#[doc(hidden)]
pub fn migration_sql_path(directory: &Path) -> anyhow::Result<PathBuf> {
    let current = directory.join("up.sql");
    if current.is_file() {
        return Ok(current);
    }

    let legacy = directory.join("migration.sql");
    if legacy.is_file() {
        return Ok(legacy);
    }

    anyhow::bail!("migration directory {} contains neither up.sql nor the legacy migration.sql", directory.display())
}

#[doc(hidden)]
pub fn upgrade_legacy_migration_artifacts(migrations: &[PathBuf]) -> anyhow::Result<usize> {
    let mut upgraded = 0;
    for directory in migrations {
        let legacy = directory.join("migration.sql");
        if !legacy.is_file() {
            continue;
        }

        let current = directory.join("up.sql");
        let down = directory.join("down.sql");
        let mut changed = false;
        if !current.exists() {
            let sql = fs::read(&legacy).with_context(|| format!("failed to read {}", legacy.display()))?;
            write_atomic_file(&current, &sql)?;
            changed = true;
        }
        if !down.exists() {
            let name = migration_directory_name(directory)?;
            let rollback = format!(
                "-- Migration `{name}` was imported from the legacy Dinoco format.\n\
                 -- No safe automatic rollback was recorded by that format.\n\
                 -- This file intentionally leaves application data and schema unchanged.\n"
            );
            write_atomic_file(&down, rollback.as_bytes())?;
            changed = true;
        }
        if changed {
            OpenOptions::new()
                .read(true)
                .open(directory)?
                .sync_all()
                .with_context(|| format!("failed to sync upgraded migration directory {}", directory.display()))?;
            upgraded += 1;
        }
    }
    Ok(upgraded)
}

fn print_schema_drift(drift: &MigrationPlan) {
    ui::warning("Database schema drift detected: the live schema differs from the applied migration history.");
    ui::heading("Schema Drift");
    for step in &drift.steps {
        ui::change(change_kind(step), describe_drift_step(step));
    }
    ui::blank();
    ui::line("A repair can recreate structure, but it cannot recover rows or column values deleted manually.");
}

fn print_untracked_schema(schema: &crate::db::DatabaseSchema) {
    ui::warning("The database already contains schema that is not tracked by Dinoco migrations.");
    ui::heading("Existing Tables");
    for table in &schema.tables {
        ui::line(format!("{} ({})", table.name, ui::plural(table.row_count as usize, "row", "rows")));
    }
    ui::blank();
    ui::line("Dinoco can record a baseline only when the existing structure exactly matches the Dinoco schema.");
}

fn describe_drift_step(step: &MigrationStep) -> String {
    match step {
        MigrationStep::CreateEnum(item) => format!("Missing enum `{}`", item.name),
        MigrationStep::DropEnum(item) => format!("Unexpected enum `{}`", item.name),
        MigrationStep::AlterEnum(item) => format!("Changed enum `{}`", item.name),
        MigrationStep::CreateTable(item) => format!("Missing table `{}`", item.table),
        MigrationStep::DropTable(item) => format!("Unexpected table `{}`", item.table),
        MigrationStep::RenameTable(item) => format!("Table `{}` differs from expected `{}`", item.from, item.to),
        MigrationStep::AddColumn(item) => format!("Missing column `{}.{}`", item.table, item.column.name),
        MigrationStep::DropColumn(item) => format!("Unexpected column `{}.{}`", item.table, item.column),
        MigrationStep::AlterColumn(item) => format!("Changed column `{}.{}`", item.table, item.desired.name),
        MigrationStep::RenameColumn(item) => {
            format!("Column `{}.{}` differs from expected `{}`", item.table, item.from, item.to)
        }
        MigrationStep::AddForeignKey(item) => {
            format!("Missing foreign key `{}.{}`", item.table, item.foreign_key.name)
        }
        MigrationStep::DropForeignKey(item) => format!("Unexpected foreign key `{}.{}`", item.table, item.name),
        MigrationStep::CreateIndex(item) => {
            format!("Missing index `{}.{}`{}", item.table, item.index.name, index_condition(&item.index))
        }
        MigrationStep::DropIndex(item) => format!("Unexpected index `{}.{}`", item.table, item.index.name),
        MigrationStep::RebuildTable(item) => format!("Changed table `{}`", item.desired.name),
        MigrationStep::ReplaceEnumValue(item) => {
            format!("Rows of `{}.{}` use removed enum value `{}`", item.table, item.column, item.from)
        }
    }
}

fn ensure_drift_is_repairable(drift: &MigrationPlan) -> anyhow::Result<()> {
    let unsupported = drift
        .steps
        .iter()
        .filter(|step| {
            !matches!(
                step,
                MigrationStep::CreateTable(_)
                    | MigrationStep::RenameTable(_)
                    | MigrationStep::CreateIndex(_)
                    | MigrationStep::DropIndex(_)
            )
        })
        .map(describe_drift_step)
        .collect::<Vec<_>>();
    if !unsupported.is_empty() {
        return Err(CliError::failure(
            "Dinoco will not automatically repair this drift because doing so could overwrite data.",
        )
        .detail("Unsupported", unsupported.join("; "))
        .hint("Restore the database from a backup or reconcile these objects manually, then run the command again.")
        .into());
    }
    Ok(())
}

fn make_table_drift_steps_idempotent(plan: &mut MigrationPlan, drift: &MigrationPlan) {
    let drift_tables = drift
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::CreateTable(item) => Some(item.table.as_str()),
            MigrationStep::DropTable(item) => Some(item.table.as_str()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    for step in &mut plan.steps {
        match step {
            MigrationStep::CreateTable(item) if drift_tables.contains(item.table.as_str()) => {
                item.if_not_exists = true;
            }
            MigrationStep::DropTable(item) if drift_tables.contains(item.table.as_str()) => {
                item.if_exists = true;
            }
            _ => {}
        }
    }
}

async fn repair_pending_history_drift(
    db: &CliDatabase,
    history: &SqliteMigrationHistory,
    mut drift: MigrationPlan,
    decisions: &Decisions,
) -> anyhow::Result<()> {
    print_schema_drift(&drift);
    ensure_drift_is_repairable(&drift)?;
    decisions.approve_drift_repair()?;

    let drift_snapshot = drift.clone();
    make_table_drift_steps_idempotent(&mut drift, &drift_snapshot);
    render_plan("Drift Repair", &drift, describe_step);
    ensure_plan_is_supported(db, &drift)?;
    if drift.warnings.iter().any(|warning| warning.destructive) {
        decisions.approve_destructive_repair(&drift)?;
    }

    let mut statements = Vec::new();
    append_checksum_statements(db, &mut statements, &history.legacy_checksums);
    statements.extend(compile_plan(db, drift));
    apply_statements(db, &statements).await.cli_error(|| {
        CliError::failure("The SQLite schema drift repair could not be applied.")
            .reason("The repair failed and all changes were rolled back.")
    })?;
    ensure_live_schema_matches(db, &history.expected).await
}

pub async fn run(workspace: Option<String>) -> anyhow::Result<()> {
    run_with(workspace, None).await
}

/// `dinoco migrate run`: applies the pending migrations of every database of
/// the workspace (or the one `database` names), each followed by its
/// fallback.
pub async fn run_with(workspace: Option<String>, database: Option<String>) -> anyhow::Result<()> {
    let target = select_target(
        workspace.as_deref(),
        database.as_deref(),
        None,
        Questions {
            workspace: WORKSPACE_QUESTION,
            database: Some("Which database do you want to apply the migrations to?"),
            schema: None,
        },
    )?;
    for database in &target.databases {
        apply_migrations(&target, &database.name, &database.schema).await?;
        if let Some(fallback) = target.fallback_of(&database.name) {
            apply_migrations(&target, &fallback.name, &database.schema).await?;
        }
    }
    Ok(())
}

/// Applies the pending migrations of database `name`'s folder to it; a
/// fallback applies its primary's. `schema`: the models the migrations
/// produce, for the watch publications.
async fn apply_migrations(target: &Target, name: &str, schema: &dinoco_compiler::Schema) -> anyhow::Result<()> {
    let config = target.runtime_config(name)?;
    let migrations_root = target.migrations_dir(name);
    print_target(target, &config, None, &migrations_root);
    let db = CliDatabase::connect(&config).await?;
    db.adopt_legacy_migration_history().await?;

    let mut migrations = migration_dirs(&migrations_root)?;
    migrations.sort();
    let mut history = inspect_sqlite_migration_history(&db, &config, &migrations).await?;
    let server_history = inspect_server_migration_history(&db, &config, &migrations).await?;
    if server_history.as_ref().is_some_and(|history| !history.history_exists)
        && db.database_has_user_tables().await?
        && !migrations.is_empty()
    {
        return Err(CliError::failure(
            "Refusing to run migrations against a populated database without a `dinoco_migrations` table.",
        )
        .reason("The database already has tables, but no migration history records how they were created.")
        .hint("Run `dinoco migrate generate` to adopt the existing tables as a baseline, or back up and reconcile the database first.")
        .into());
    }

    while let Some(snapshot) = &history {
        let current = db.inspect_schema().await?;
        let drift = plan_database_migration(&snapshot.expected, &current);
        if drift.steps.is_empty() {
            break;
        }

        let refreshed = inspect_sqlite_migration_history(&db, &config, &migrations)
            .await?
            .context("SQLite migration history disappeared while checking schema drift")?;
        if refreshed.applied != snapshot.applied {
            history = Some(refreshed);
            continue;
        }

        print_schema_drift(&drift);
        return Err(CliError::failure("Refusing to run pending migrations while SQLite schema drift exists.")
            .hint("Restore the expected schema, or run `dinoco migrate generate` to review a supported table-level repair.")
            .into());
    }
    if let Some(server_history) = &server_history {
        if let Some(expected) = &server_history.expected {
            let current = db.inspect_schema().await?;
            let drift = plan_database_migration(expected, &current);
            if !drift.steps.is_empty() {
                print_schema_drift(&drift);
                return Err(CliError::failure("Refusing to run pending migrations while server schema drift exists.")
                    .hint("Restore the expected schema, or run `dinoco migrate generate` to review a supported repair.")
                    .into());
            }
        } else if !server_history.applied.is_empty() {
            let pending = server_history.pending_names(&migrations)?;
            if !pending.is_empty() {
                let recoverable = matches!(db, CliDatabase::Postgres(_) | CliDatabase::PgBouncer(_))
                    && pending.iter().all(|name| {
                        server_history.validated.get(name).is_some_and(is_generated_legacy_normalization_migration)
                    });
                if !recoverable {
                    return Err(CliError::failure(
                        "Refusing to run pending migrations because this legacy server history has no canonical schema snapshot.",
                    )
                    .hint("Reconcile the models with the live database, then run `dinoco migrate generate` to adopt the history first.")
                    .into());
                }
                ui::info(
                    "Recovering a pending generated legacy normalization; PostgreSQL foreign keys will preserve unvalidated historical rows.",
                );
            }
        }
    }
    persist_legacy_checksums(&db, history.as_ref(), server_history.as_ref()).await?;

    if migrations.is_empty() {
        ui::info(format!("No migrations were found in {}/.", migrations_root.display()));
        return Ok(());
    }

    let mut applied_count = 0usize;

    for migration in &migrations {
        let name = migration_directory_name(migration)?;
        let applied = history
            .as_ref()
            .map(|history| history.applied.contains(&name))
            .or_else(|| server_history.as_ref().map(|history| history.applied.contains(&name)))
            .unwrap_or(false);
        if applied {
            ui::info(format!("Skipping already applied migration: {name}"));
            continue;
        }

        let (mut sql, checksum, generated) = if let Some(history) = &history {
            let migration = history
                .validated
                .get(&name)
                .with_context(|| format!("validated SQLite migration `{name}` was not available"))?;
            (migration.execution_sql.clone(), migration.checksum.clone(), migration.generated)
        } else if let Some(history) = &server_history {
            let migration = history
                .validated
                .get(&name)
                .with_context(|| format!("validated server migration `{name}` was not available"))?;
            (migration.execution_sql.clone(), migration.checksum.clone(), migration.generated)
        } else {
            let sql_path = migration_sql_path(migration)?;
            let sql =
                fs::read_to_string(&sql_path).with_context(|| format!("failed to read {}", sql_path.display()))?;
            let checksum = migration_checksum(&db, &name, &sql)?;
            (sql, checksum, false)
        };
        if generated
            && matches!(db, CliDatabase::Postgres(_) | CliDatabase::PgBouncer(_))
            && server_history.as_ref().is_some_and(|history| history.expected.is_none())
        {
            sql = postgres_preserve_legacy_foreign_key_rows(&sql)?;
        }
        let applied = apply_migration_sql(&db, &name, &sql, &checksum, generated).await.with_context(|| {
            match config.database {
                Database::Sqlite => {
                    format!("migration `{name}` failed; its SQLite changes and history record were rolled back")
                }
                Database::Postgresql => {
                    format!("migration `{name}` failed; its PostgreSQL changes and history record were rolled back")
                }
                Database::Mysql => format!(
                    "migration `{name}` failed; MySQL may have committed earlier DDL statements, but Dinoco did not record the migration as applied"
                ),
            }
        })?;
        if applied {
            applied_count += 1;
            ui::success(format!("Migration applied: {}", migration.display()));
        } else {
            ui::info(format!("Skipping migration applied concurrently: {name}"));
        }
        if !db.is_sqlite() {
            let snapshot = db.inspect_schema().await?;
            db.record_server_schema_snapshot(&name, &snapshot).await?;
        }
    }

    if config.database == Database::Sqlite {
        let history = inspect_sqlite_migration_history(&db, &config, &migrations)
            .await?
            .context("SQLite migration history was not available after applying migrations")?;
        let current = db.inspect_schema().await?;
        let drift = plan_database_migration(&history.expected, &current);
        if !drift.steps.is_empty() {
            print_schema_drift(&drift);
            return Err(CliError::failure(
                "Migrations finished, but the resulting SQLite schema does not match their recorded history.",
            )
            .hint("Review the drift above and the migration SQL that produced it.")
            .into());
        }
    }
    if applied_count == 0 {
        ui::info("The database is up to date. No pending migrations were found.");
    } else {
        ui::success(format!("Applied {}.", ui::plural(applied_count, "migration", "migrations")));
    }
    crate::watch::sync(&db, schema, &config).await?;

    Ok(())
}

#[doc(hidden)]
pub fn is_generated_legacy_normalization_migration(migration: &ValidatedMigration) -> bool {
    migration.generated
        && split_sql(&migration.execution_sql).is_ok_and(|statements| {
            statements.iter().any(|statement| {
                let normalized = statement.to_ascii_uppercase();
                normalized.contains("ALTER TABLE") && normalized.contains(" RENAME TO ")
            })
        })
}

#[doc(hidden)]
pub fn postgres_preserve_legacy_foreign_key_rows(sql: &str) -> anyhow::Result<String> {
    let statements = split_sql(sql)?
        .into_iter()
        .map(|statement| {
            let normalized = statement.to_ascii_uppercase();
            if normalized.contains("ALTER TABLE")
                && normalized.contains(" ADD ")
                && normalized.contains("FOREIGN KEY")
                && !normalized.contains("NOT VALID")
            {
                format!("{} NOT VALID", statement.trim_end())
            } else {
                statement
            }
        })
        .collect::<Vec<_>>();
    Ok(statements_sql(&statements))
}

async fn apply_statements(db: &CliDatabase, statements: &[String]) -> anyhow::Result<()> {
    let statements = statements
        .iter()
        .filter(|statement| {
            let statement = statement.trim();
            !statement.is_empty() && !statement.starts_with("--")
        })
        .cloned()
        .collect::<Vec<_>>();
    db.execute_transaction(&statements).await
}

fn plan_migration(
    db: &CliDatabase,
    desired: &crate::db::DatabaseSchema,
    current: &crate::db::DatabaseSchema,
) -> MigrationPlan {
    plan_migration_with(db, desired, current, &PlanOptions::default())
}

fn plan_migration_with(
    db: &CliDatabase,
    desired: &crate::db::DatabaseSchema,
    current: &crate::db::DatabaseSchema,
    options: &PlanOptions,
) -> MigrationPlan {
    if db.is_sqlite() {
        plan_sqlite_database_migration_with(desired, current, options)
    } else {
        plan_database_migration_with(desired, current, options)
    }
}

/// Finds, before anything is written, the changes the database would reject
/// because of the rows it already holds. MySQL commits DDL one statement at a
/// time, so a migration failing on them halfway would leave it partly
/// migrated; PostgreSQL and SQLite would roll back, but only after the files
/// were written.
async fn ensure_rows_fit_plan(
    db: &CliDatabase,
    plan: &MigrationPlan,
    current: &crate::db::DatabaseSchema,
) -> anyhow::Result<()> {
    let row_count =
        |table: &str| current.tables.iter().find(|item| item.name == table).map_or(0, |item| item.row_count);
    let mut problems = Vec::new();
    for step in &plan.steps {
        match step {
            MigrationStep::AlterColumn(item)
                if item.current.nullable && !item.desired.nullable && row_count(&item.table) > 0 =>
            {
                problems.extend(required_column_problem(db, &item.table, &item.desired, Some(&item.current), 0).await?);
            }
            MigrationStep::AddColumn(item) if !item.column.nullable && item.column.default.is_none() => {
                let rows = row_count(&item.table);
                problems.extend(required_column_problem(db, &item.table, &item.column, None, rows).await?);
            }
            MigrationStep::RebuildTable(rebuild) if rebuild.current.row_count > 0 => {
                for column in rebuild.desired.columns.iter().filter(|column| !column.nullable) {
                    let source = rebuild
                        .column_mappings
                        .iter()
                        .find(|mapping| mapping.to == column.name)
                        .and_then(|mapping| rebuild.current.columns.iter().find(|item| item.name == mapping.from));
                    let rows = rebuild.current.row_count;
                    problems.extend(required_column_problem(db, &rebuild.desired.name, column, source, rows).await?);
                }
            }
            _ => {}
        }
    }

    if problems.is_empty() {
        return Ok(());
    }
    Err(CliError::failure("The migration cannot be applied to the rows this database already holds.")
        .detail("Rows", problems.join("; "))
        .reason("Nothing was written or changed.")
        .hint("Fill in those values first, or keep the column optional (or give it a @default) until the existing rows are backfilled, then run the command again.")
        .into())
}

/// Why the existing rows can't fill the required `column`, if they can't:
/// `source` is the column its values come from, `None` for a new column
/// added to a table of `rows` rows.
async fn required_column_problem(
    db: &CliDatabase,
    table: &str,
    column: &dinoco_engine::MigrationColumn,
    source: Option<&dinoco_engine::MigrationColumn>,
    rows: i64,
) -> anyhow::Result<Option<String>> {
    Ok(match source {
        Some(source) if source.nullable => {
            let nulls = db.count_null_rows(table, &source.name).await?;
            (nulls > 0).then(|| {
                format!(
                    "`{table}.{}` becomes required, but {} NULL",
                    column.name,
                    ui::plural(nulls as usize, "row holds", "rows hold")
                )
            })
        }
        Some(_) => None,
        None if column.default.is_none() && rows > 0 => Some(format!(
            "`{table}.{}` is added as required without a default to a table with {}",
            column.name,
            ui::plural(rows as usize, "row", "rows")
        )),
        None => None,
    })
}

async fn ensure_live_schema_matches(db: &CliDatabase, desired: &crate::db::DatabaseSchema) -> anyhow::Result<()> {
    let current = db.inspect_schema().await?;
    let remaining = plan_database_migration(desired, &current);
    if !remaining.steps.is_empty() {
        print_schema_drift(&remaining);
        return Err(CliError::failure(
            "The migration finished, but the live database still does not match the Dinoco schema.",
        )
        .hint("Review the drift above. Run `dinoco migrate generate` again to plan the remaining changes.")
        .into());
    }
    Ok(())
}

async fn apply_migration_sql(
    db: &CliDatabase,
    name: &str,
    sql: &str,
    checksum: &str,
    generated: bool,
) -> anyhow::Result<bool> {
    if db.is_sqlite() {
        return db.apply_sqlite_migration(name.to_string(), sql.to_string(), checksum.to_string(), generated).await;
    }

    validate_server_migration_sql(sql)?;
    let statements = split_sql(sql)?;
    db.apply_server_migration(name, &statements, checksum).await
}

async fn persist_legacy_checksums(
    db: &CliDatabase,
    sqlite: Option<&SqliteMigrationHistory>,
    server: Option<&ServerMigrationHistory>,
) -> anyhow::Result<()> {
    let legacy_checksums = sqlite
        .map(|history| history.legacy_checksums.as_slice())
        .or_else(|| server.map(|history| history.legacy_checksums.as_slice()))
        .unwrap_or_default();
    if db.is_sqlite() {
        let mut statements = Vec::new();
        append_checksum_statements(db, &mut statements, legacy_checksums);
        db.execute_transaction(&statements).await?;
    } else {
        db.record_legacy_migration_checksums(legacy_checksums).await?;
    }
    if !legacy_checksums.is_empty() {
        ui::info(format!("Recorded integrity checksums for {} legacy migration(s).", legacy_checksums.len()));
    }
    Ok(())
}

fn append_checksum_statements(db: &CliDatabase, statements: &mut Vec<String>, checksums: &[(String, String)]) {
    if !db.is_sqlite() || checksums.is_empty() {
        return;
    }

    statements.push(db.compile_create_migration_checksums_table());
    statements.push(db.compile_create_migration_checksum_guard());
    statements.extend(checksums.iter().map(|(name, checksum)| db.compile_insert_migration_checksum(name, checksum)));
}

fn compile_up_artifact(
    db: &CliDatabase,
    migration_name: &str,
    migration_statements: &[String],
    legacy_checksums: &[(String, String)],
) -> (String, Option<String>) {
    let mut statements = vec![db.compile_create_migrations_table()];
    if db.is_sqlite() {
        statements.push(db.compile_create_migration_checksums_table());
        statements.push(db.compile_create_migration_checksum_guard());
        statements.extend(
            legacy_checksums
                .iter()
                .map(|(name, checksum)| db.compile_insert_migration_checksum_if_applied(name, checksum)),
        );
    }
    statements.extend(migration_statements.iter().cloned());
    statements.push(db.compile_insert_migration_record(migration_name));
    let sql_body = statements
        .iter()
        .map(|statement| {
            let statement = statement.trim_end();
            if statement.ends_with(';') { statement.to_string() } else { format!("{statement};") }
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    if !db.is_sqlite() {
        let checksum = server_migration_checksum(&sql_body);
        return (sql_body, Some(checksum));
    }

    let rebuild = migration_statements.iter().any(|statement| statement.contains(SQLITE_REBUILD_MARKER));
    let foreign_keys_before = if rebuild { "OFF" } else { "ON" };
    let foreign_keys_after = if rebuild { "\n\nPRAGMA foreign_keys = ON;" } else { "" };
    let checksum_template = db.compile_insert_migration_checksum(migration_name, MIGRATION_CHECKSUM_PLACEHOLDER);
    let canonical = format!(
        "PRAGMA foreign_keys = {foreign_keys_before};\n\nBEGIN IMMEDIATE;\n\nPRAGMA defer_foreign_keys = ON;\n\n{sql_body}\n\n{};\n\nCOMMIT;{foreign_keys_after}\n\n{MIGRATION_CHECKSUM_MARKER}{MIGRATION_CHECKSUM_PLACEHOLDER}",
        checksum_template.trim_end_matches(';')
    );
    let checksum = raw_migration_checksum(&canonical);
    let checksum_insert = db.compile_insert_migration_checksum(migration_name, &checksum);
    let artifact = format!(
        "PRAGMA foreign_keys = {foreign_keys_before};\n\nBEGIN IMMEDIATE;\n\nPRAGMA defer_foreign_keys = ON;\n\n{sql_body}\n\n{};\n\nCOMMIT;{foreign_keys_after}\n\n{MIGRATION_CHECKSUM_MARKER}{checksum}",
        checksum_insert.trim_end_matches(';')
    );
    (artifact, Some(checksum))
}

fn migration_checksum(db: &CliDatabase, migration_name: &str, sql: &str) -> anyhow::Result<String> {
    if !db.is_sqlite() {
        return Ok(server_migration_checksum(sql));
    }
    let normalized = normalize_checksum_line_endings(sql);
    let markers = checksum_markers(&normalized);
    if markers.is_empty() {
        return Ok(raw_migration_checksum(sql));
    }
    if markers.len() != 1 {
        anyhow::bail!("Generated migration contains more than one Dinoco checksum marker.");
    }

    let declared = markers[0];
    if declared.len() != 64 || !declared.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()) {
        anyhow::bail!("Generated migration contains an invalid Dinoco checksum marker.");
    }

    let checksum_insert = db.compile_insert_migration_checksum(migration_name, declared);
    let foreign_keys_after =
        if normalized.contains(SQLITE_REBUILD_MARKER) { "\n\nPRAGMA foreign_keys = ON;" } else { "" };
    let actual_suffix = format!(
        "{};\n\nCOMMIT;{foreign_keys_after}\n\n{MIGRATION_CHECKSUM_MARKER}{declared}",
        checksum_insert.trim_end_matches(';')
    );
    let Some(prefix) = normalized.strip_suffix(&actual_suffix) else {
        anyhow::bail!(
            "Generated migration checksum metadata is malformed or does not match migration directory `{migration_name}`."
        );
    };
    let checksum_template = db.compile_insert_migration_checksum(migration_name, MIGRATION_CHECKSUM_PLACEHOLDER);
    let canonical_suffix = format!(
        "{};\n\nCOMMIT;{foreign_keys_after}\n\n{MIGRATION_CHECKSUM_MARKER}{MIGRATION_CHECKSUM_PLACEHOLDER}",
        checksum_template.trim_end_matches(';')
    );
    let computed = raw_migration_checksum(&format!("{prefix}{canonical_suffix}"));
    if declared != computed {
        anyhow::bail!(
            "Generated migration checksum marker is invalid: the file declares {declared}, but its contents hash to {computed}."
        );
    }
    Ok(computed)
}

fn contains_checksum_marker(sql: &str) -> bool {
    !checksum_markers(&normalize_checksum_line_endings(sql)).is_empty()
}

fn checksum_markers(sql: &str) -> Vec<&str> {
    sql.lines().filter_map(|line| line.trim().strip_prefix(MIGRATION_CHECKSUM_MARKER)).collect()
}

fn managed_sqlite_migration_sql(sql: &str) -> anyhow::Result<String> {
    let normalized = normalize_all_sql_line_endings(sql);
    let markers = checksum_markers(&normalized);
    if markers.is_empty() {
        return Ok(sql.to_string());
    }
    if markers.len() != 1 {
        anyhow::bail!("Generated migration contains more than one Dinoco checksum marker.");
    }

    let rebuild = normalized.contains(SQLITE_REBUILD_MARKER);
    let foreign_keys_before = if rebuild { "OFF" } else { "ON" };
    let foreign_keys_after = if rebuild { "\n\nPRAGMA foreign_keys = ON;" } else { "" };
    let prefix = format!(
        "PRAGMA foreign_keys = {foreign_keys_before};\n\nBEGIN IMMEDIATE;\n\nPRAGMA defer_foreign_keys = ON;\n\n"
    );
    let suffix = format!("\n\nCOMMIT;{foreign_keys_after}\n\n{MIGRATION_CHECKSUM_MARKER}{}", markers[0]);
    let normalized_body = normalized
        .strip_prefix(&prefix)
        .and_then(|sql| sql.strip_suffix(&suffix))
        .context("generated SQLite migration is missing its managed transaction wrapper")?;
    let normalized_start = prefix.len();
    let normalized_end = normalized_start + normalized_body.len();
    let original_start = original_offset_for_normalized_offset(sql, normalized_start)
        .context("failed to locate generated SQLite migration body")?;
    let original_end = original_offset_for_normalized_offset(sql, normalized_end)
        .context("failed to locate generated SQLite migration body")?;
    Ok(sql[original_start..original_end].to_string())
}

fn legacy_generated_migration_sql(db: &CliDatabase, migration_name: &str, sql: &str) -> Option<String> {
    let sql = sql.trim();
    let prefix = db.compile_create_migrations_table();
    let suffix = db.compile_insert_migration_record(migration_name);
    if let Some(body) = sql.strip_prefix(&prefix).and_then(|body| body.strip_suffix(&suffix)) {
        return Some(body.trim().to_string());
    }

    let statements = top_level_sql_statement_ranges(sql);
    let (first_start, first_end) = *statements.first()?;
    let (last_start, last_end) = *statements.last()?;
    if statements.len() < 2
        || normalize_sql_statement_whitespace(&sql[first_start..first_end])
            != normalize_sql_statement_whitespace(&prefix)
        || normalize_sql_statement_whitespace(&sql[last_start..last_end]) != normalize_sql_statement_whitespace(&suffix)
    {
        return None;
    }

    Some(sql[first_end + 1..last_start].trim().to_string())
}

fn normalize_sql_statement_whitespace(statement: &str) -> String {
    statement.chars().filter(|character| !character.is_whitespace()).collect()
}

fn top_level_sql_statement_ranges(sql: &str) -> Vec<(usize, usize)> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        SingleQuote,
        DoubleQuote,
        Backtick,
        Bracket,
        LineComment,
        BlockComment,
    }

    let bytes = sql.as_bytes();
    let mut ranges = Vec::new();
    let mut state = State::Normal;
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        match state {
            State::Normal => match (byte, next) {
                (b'-', Some(b'-')) => {
                    state = State::LineComment;
                    index += 2;
                }
                (b'/', Some(b'*')) => {
                    state = State::BlockComment;
                    index += 2;
                }
                (b'\'', _) => {
                    state = State::SingleQuote;
                    index += 1;
                }
                (b'"', _) => {
                    state = State::DoubleQuote;
                    index += 1;
                }
                (b'`', _) => {
                    state = State::Backtick;
                    index += 1;
                }
                (b'[', _) => {
                    state = State::Bracket;
                    index += 1;
                }
                (b';', _) => {
                    if !sql[start..index].trim().is_empty() {
                        ranges.push((start, index));
                    }
                    start = index + 1;
                    index += 1;
                }
                _ => index += 1,
            },
            State::LineComment => {
                index += 1;
                if byte == b'\n' || byte == b'\r' {
                    state = State::Normal;
                }
            }
            State::BlockComment => {
                if byte == b'*' && next == Some(b'/') {
                    state = State::Normal;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            State::SingleQuote | State::DoubleQuote | State::Backtick | State::Bracket => {
                let closing = match state {
                    State::SingleQuote => b'\'',
                    State::DoubleQuote => b'"',
                    State::Backtick => b'`',
                    State::Bracket => b']',
                    _ => unreachable!(),
                };
                index += 1;
                if byte == closing {
                    if bytes.get(index) == Some(&closing) {
                        index += 1;
                    } else {
                        state = State::Normal;
                    }
                }
            }
        }
    }
    if !sql[start..].trim().is_empty() {
        ranges.push((start, sql.len()));
    }
    ranges
}

fn original_offset_for_normalized_offset(sql: &str, target: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut original = 0;
    let mut normalized = 0;
    while normalized < target {
        match bytes.get(original).copied()? {
            b'\r' => {
                original += 1;
                if bytes.get(original) == Some(&b'\n') {
                    original += 1;
                }
            }
            _ => original += 1,
        }
        normalized += 1;
    }
    Some(original)
}

fn raw_migration_checksum(sql: &str) -> String {
    Sha256::digest(sql.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[doc(hidden)]
pub fn server_migration_checksum(sql: &str) -> String {
    raw_migration_checksum(&normalize_checksum_line_endings(sql))
}

fn normalize_all_sql_line_endings(sql: &str) -> Cow<'_, str> {
    if sql.contains('\r') { Cow::Owned(sql.replace("\r\n", "\n").replace('\r', "\n")) } else { Cow::Borrowed(sql) }
}

fn normalize_checksum_line_endings(sql: &str) -> Cow<'_, str> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        SingleQuote,
        DoubleQuote,
        Backtick,
        Bracket,
        LineComment,
        BlockComment,
    }

    if !sql.contains('\r') {
        return Cow::Borrowed(sql);
    }

    let bytes = sql.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut state = State::Normal;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        match state {
            State::Normal => match (byte, next) {
                (b'-', Some(b'-')) => {
                    output.extend_from_slice(b"--");
                    index += 2;
                    state = State::LineComment;
                }
                (b'/', Some(b'*')) => {
                    output.extend_from_slice(b"/*");
                    index += 2;
                    state = State::BlockComment;
                }
                (b'\'', _) => {
                    output.push(byte);
                    index += 1;
                    state = State::SingleQuote;
                }
                (b'"', _) => {
                    output.push(byte);
                    index += 1;
                    state = State::DoubleQuote;
                }
                (b'`', _) => {
                    output.push(byte);
                    index += 1;
                    state = State::Backtick;
                }
                (b'[', _) => {
                    output.push(byte);
                    index += 1;
                    state = State::Bracket;
                }
                (b'\r', _) => push_normalized_newline(bytes, &mut output, &mut index),
                _ => {
                    output.push(byte);
                    index += 1;
                }
            },
            State::LineComment => {
                if byte == b'\r' {
                    push_normalized_newline(bytes, &mut output, &mut index);
                    state = State::Normal;
                } else {
                    output.push(byte);
                    index += 1;
                    if byte == b'\n' {
                        state = State::Normal;
                    }
                }
            }
            State::BlockComment => {
                if byte == b'*' && next == Some(b'/') {
                    output.extend_from_slice(b"*/");
                    index += 2;
                    state = State::Normal;
                } else if byte == b'\r' {
                    push_normalized_newline(bytes, &mut output, &mut index);
                } else {
                    output.push(byte);
                    index += 1;
                }
            }
            State::SingleQuote | State::DoubleQuote | State::Backtick | State::Bracket => {
                let closing = match state {
                    State::SingleQuote => b'\'',
                    State::DoubleQuote => b'"',
                    State::Backtick => b'`',
                    State::Bracket => b']',
                    _ => unreachable!(),
                };
                output.push(byte);
                index += 1;
                if byte == closing {
                    if bytes.get(index) == Some(&closing) {
                        output.push(closing);
                        index += 1;
                    } else {
                        state = State::Normal;
                    }
                }
            }
        }
    }

    Cow::Owned(String::from_utf8(output).expect("normalizing line endings preserves UTF-8"))
}

fn push_normalized_newline(bytes: &[u8], output: &mut Vec<u8>, index: &mut usize) {
    output.push(b'\n');
    *index += 1;
    if bytes.get(*index) == Some(&b'\n') {
        *index += 1;
    }
}

fn ensure_plan_is_supported(db: &CliDatabase, plan: &MigrationPlan) -> anyhow::Result<()> {
    if !plan.errors.is_empty() {
        let mut error = CliError::failure(
            "Dinoco found ambiguous schema changes and stopped before writing or recording migration history.",
        );
        for message in &plan.errors {
            error = error.detail("Ambiguous", message);
        }
        return Err(error
            .hint("Change the schema in smaller steps, so each renamed table or field has a single candidate.")
            .into());
    }

    let primary_key_changes = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::AlterColumn(item) if item.current.primary_key != item.desired.primary_key => {
                Some(format!("`{}.{}`", item.table, item.desired.name))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if !db.is_sqlite() && !primary_key_changes.is_empty() {
        anyhow::bail!(
            "Changing primary-key membership on existing columns requires a reviewed custom migration so dependent foreign keys and duplicate/null data can be handled explicitly: {}. Dinoco stopped before writing or applying a partial migration.",
            primary_key_changes.join(", ")
        );
    }

    let unique_changes = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::AlterColumn(item) if item.current.unique != item.desired.unique => {
                Some(format!("`{}.{}`", item.table, item.desired.name))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if !db.is_sqlite() && !unique_changes.is_empty() {
        anyhow::bail!(
            "Changing @unique on existing columns requires a reviewed custom migration because constraint names and duplicate data must be verified explicitly: {}. Dinoco stopped before writing or applying a partial migration.",
            unique_changes.join(", ")
        );
    }

    let unsupported_enum_changes = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::AlterEnum(item)
                if item.desired_values.len() < item.current_values.len()
                    || item.desired_values[..item.current_values.len()] != item.current_values =>
            {
                Some(format!("`{}`", item.name))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if !unsupported_enum_changes.is_empty() {
        anyhow::bail!(
            "Removing, reordering, or inserting values before existing PostgreSQL enum values requires a reviewed custom migration: {}. Dinoco only generates safe append-only enum changes and stopped before writing migration history.",
            unsupported_enum_changes.join(", ")
        );
    }

    if matches!(db, CliDatabase::Postgres(_) | CliDatabase::PgBouncer(_)) {
        let identity_changes = plan
            .steps
            .iter()
            .filter_map(|step| match step {
                MigrationStep::AlterColumn(item)
                    if matches!(item.current.default, Some(dinoco_engine::MigrationDefault::AutoIncrement))
                        != matches!(item.desired.default, Some(dinoco_engine::MigrationDefault::AutoIncrement)) =>
                {
                    Some(format!("`{}.{}`", item.table, item.desired.name))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if !identity_changes.is_empty() {
            anyhow::bail!(
                "Adding or removing PostgreSQL identity generation on existing columns requires a reviewed custom migration: {}. Dinoco stopped before emitting invalid ALTER COLUMN SQL.",
                identity_changes.join(", ")
            );
        }
    }

    if !db.is_sqlite() {
        return Ok(());
    }

    let unsupported = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::RebuildTable(item) => item
                .desired
                .columns
                .iter()
                .filter(|column| !item.column_mappings.iter().any(|mapping| mapping.to == column.name))
                .find(|column| item.current.row_count > 0 && !column.nullable && column.default.is_none())
                .map(|column| {
                    format!(
                        "add required column `{}.{}` without a default to a table containing {} row(s)",
                        item.desired.name, column.name, item.current.row_count
                    )
                }),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !unsupported.is_empty() {
        anyhow::bail!(
            "SQLite cannot populate the following rebuilt columns without inventing data: {}. Add a default, make the column optional, or provide a reviewed custom migration. Dinoco stopped before writing or recording migration history.",
            unsupported.join(", ")
        );
    }

    Ok(())
}

fn mark_unvalidated_legacy_foreign_keys(db: &CliDatabase, plan: &mut MigrationPlan) {
    if !matches!(db, CliDatabase::Postgres(_) | CliDatabase::PgBouncer(_)) {
        return;
    }

    let renamed_tables = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::RenameTable(item) => Some(item.to.as_str()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let foreign_keys = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::AddForeignKey(item) if renamed_tables.contains(item.table.as_str()) => {
                Some(format!("{}.{}", item.table, item.foreign_key.name))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if foreign_keys.is_empty() {
        return;
    }

    plan.warnings.push(crate::sql::MigrationWarning {
        message: format!(
            "Legacy foreign keys will be installed as PostgreSQL NOT VALID constraints to preserve historical rows: {}. They protect new writes immediately; clean any orphan rows and run VALIDATE CONSTRAINT when ready.",
            foreign_keys.join(", ")
        ),
        destructive: false,
    });
}

/// Every statement that builds `schema` from an empty SQLite database, as
/// the automatic engine would plan it. Used by `dinoco::create_test_ambient`.
pub fn sqlite_schema_statements(
    schema: &dinoco_compiler::Schema,
    adapter: dinoco_engine::SqliteAdapter,
) -> Vec<String> {
    let db = CliDatabase::Sqlite(adapter);
    let plan = plan_sqlite_database_migration(&desired_database_schema(schema), &crate::db::DatabaseSchema::default());

    compile_plan(&db, plan)
}

fn compile_plan(db: &CliDatabase, plan: MigrationPlan) -> Vec<String> {
    let mut create_enums = Vec::new();
    let mut alter_enums = Vec::new();
    let mut drop_enums = Vec::new();
    let mut drop_foreign_keys = Vec::new();
    let mut drop_indexes = Vec::new();
    let mut create_tables = Vec::new();
    let mut rename_tables = Vec::new();
    let mut rename_columns = Vec::new();
    let mut add_columns = Vec::new();
    let mut alter_columns = Vec::new();
    let mut drop_columns = Vec::new();
    let mut add_foreign_keys = Vec::new();
    let mut create_indexes = Vec::new();
    let mut rebuild_tables = Vec::new();
    let mut drop_tables = Vec::new();
    // Rows move off removed enum values before any column stops accepting them.
    let mut statements = Vec::new();

    for step in plan.steps {
        match step {
            MigrationStep::ReplaceEnumValue(item) => statements.push(db.compile_replace_enum_value(&item)),
            MigrationStep::CreateEnum(item) => create_enums.push(item),
            MigrationStep::AlterEnum(item) => alter_enums.push(item),
            MigrationStep::DropEnum(item) => drop_enums.push(item),
            MigrationStep::DropForeignKey(item) => drop_foreign_keys.push(item),
            MigrationStep::DropIndex(item) => drop_indexes.push(item),
            MigrationStep::CreateTable(mut item) => {
                if !db.is_sqlite() {
                    let table = item.table.clone();
                    add_foreign_keys.extend(item.foreign_keys.drain(..).map(|foreign_key| {
                        dinoco_engine::AddForeignKeyMigration { table: table.clone(), foreign_key }
                    }));
                }
                create_tables.push(item);
            }
            MigrationStep::RenameTable(item) => rename_tables.push(item),
            MigrationStep::RenameColumn(item) => rename_columns.push(item),
            MigrationStep::AddColumn(item) => add_columns.push(item),
            MigrationStep::AlterColumn(item) => alter_columns.push(item),
            MigrationStep::DropColumn(item) => drop_columns.push(item),
            MigrationStep::AddForeignKey(item) => add_foreign_keys.push(item),
            MigrationStep::CreateIndex(item) => create_indexes.push(item),
            MigrationStep::RebuildTable(item) => rebuild_tables.push(item),
            MigrationStep::DropTable(item) => drop_tables.push(item),
        }
    }

    let renamed_tables = rename_tables.iter().map(|item| item.to.clone()).collect::<BTreeSet<_>>();
    for item in rename_tables {
        statements.extend(db.compile_rename_table_migration(item));
    }
    for item in drop_foreign_keys {
        statements.extend(db.compile_drop_foreign_key_migration(item));
    }
    for item in drop_indexes {
        statements.push(db.compile_drop_index_migration(item));
    }
    for item in create_enums {
        statements.extend(db.compile_create_enum_migration(item));
    }
    for item in alter_enums {
        statements.extend(db.compile_alter_enum_migration(item));
    }
    for item in create_tables {
        statements.push(db.compile_create_table_migration(item));
    }
    for item in rename_columns {
        statements.extend(db.compile_rename_column_migration(item));
    }
    for item in add_columns {
        statements.push(db.compile_add_column_migration(item));
    }
    for item in alter_columns {
        statements.extend(db.compile_alter_column_migration(item));
    }
    for item in drop_columns {
        statements.push(db.compile_drop_column_migration(item));
    }
    let mut foreign_key_checks = Vec::new();
    for item in rebuild_tables {
        foreign_key_checks.extend(item.foreign_key_checks.clone());
        statements.extend(compile_sqlite_table_rebuild(db, item));
    }
    for item in create_indexes {
        statements.push(db.compile_create_index_migration(item));
    }
    for item in add_foreign_keys {
        if renamed_tables.contains(item.table.as_str()) {
            statements.extend(db.compile_add_unvalidated_foreign_key_migration(item));
        } else {
            statements.extend(db.compile_add_foreign_key_migration(item));
        }
    }
    for item in drop_tables {
        statements.push(db.compile_drop_table_migration(item));
    }
    for item in drop_enums {
        statements.extend(db.compile_drop_enum_migration(item));
    }
    if db.is_sqlite() {
        foreign_key_checks
            .sort_by(|left, right| (&left.table, &left.foreign_key.name).cmp(&(&right.table, &right.foreign_key.name)));
        foreign_key_checks.dedup_by(|left, right| left.table == right.table && left.foreign_key == right.foreign_key);
        statements.extend(foreign_key_checks.into_iter().flat_map(compile_sqlite_foreign_key_check));
    }
    statements
}

fn compile_sqlite_table_rebuild(db: &CliDatabase, rebuild: SqliteTableRebuild) -> Vec<String> {
    let table = rebuild.desired.name.as_str();
    let temporary = format!("__dinoco_rebuild_{table}");
    let current_columns =
        rebuild.current.columns.iter().map(|column| (column.name.as_str(), column)).collect::<BTreeMap<_, _>>();
    let desired_columns =
        rebuild.desired.columns.iter().map(|column| (column.name.as_str(), column)).collect::<BTreeMap<_, _>>();
    let mappings =
        rebuild.column_mappings.iter().map(|mapping| (mapping.to.as_str(), mapping)).collect::<BTreeMap<_, _>>();
    let mut statements = vec![format!("/* dinoco-sqlite-table-rebuild: {} */", sqlite_identifier(table))];

    for mapping in &rebuild.column_mappings {
        let current = current_columns.get(mapping.from.as_str()).expect("mapped source column exists");
        let desired = desired_columns.get(mapping.to.as_str()).expect("mapped destination column exists");
        let source = sqlite_qualified_identifier(table, &mapping.from);
        if !desired.nullable {
            statements.extend(sqlite_rebuild_guard(
                table,
                &format!("{}_not_null", desired.name),
                format!("{source} IS NULL"),
                format!("Dinoco rebuild rejected NULL in required column {}.{}", table, desired.name),
                source.clone(),
            ));
        }
        if let dinoco_engine::MigrationColumnType::Enum { name, values } = &desired.ty {
            let allowed = values.iter().map(|value| sqlite_string(value)).collect::<Vec<_>>().join(", ");
            let enum_label = if name.is_empty() { "inline enum values" } else { name };
            let rejected_values = match &current.ty {
                dinoco_engine::MigrationColumnType::Enum { values: current_values, .. } => {
                    current_values.iter().filter(|value| !values.contains(value)).cloned().collect::<Vec<_>>()
                }
                _ => Vec::new(),
            };
            let detail = if rejected_values.is_empty() {
                format!("allowed: {}", values.join(", "))
            } else {
                format!("removed values: {}; allowed: {}", rejected_values.join(", "), values.join(", "))
            };
            statements.extend(sqlite_rebuild_guard(
                table,
                &format!("{}_enum", desired.name),
                format!("{source} IS NOT NULL AND CAST({source} AS TEXT) NOT IN ({allowed})"),
                format!(
                    "Dinoco rebuild rejected value in {}.{} for enum {} ({detail})",
                    table, desired.name, enum_label
                ),
                source.clone(),
            ));
        }
        if let Some(condition) = sqlite_type_validation(&source, &current.ty, &desired.ty) {
            statements.extend(sqlite_rebuild_guard(
                table,
                &format!("{}_type", desired.name),
                format!("{source} IS NOT NULL AND ({condition})"),
                format!(
                    "Dinoco rebuild cannot safely convert value in {}.{} from {:?} to {:?}",
                    table, desired.name, current.ty, desired.ty
                ),
                source,
            ));
        }
    }

    for desired in
        rebuild.desired.columns.iter().filter(|column| {
            !mappings.contains_key(column.name.as_str()) && !column.nullable && column.default.is_none()
        })
    {
        statements.extend(sqlite_rebuild_guard(
            table,
            &format!("{}_missing_default", desired.name),
            "1 = 1".to_string(),
            format!("Dinoco rebuild cannot populate new required column {}.{} without a default", table, desired.name),
            "'existing row'".to_string(),
        ));
    }

    let unique_sets = sqlite_unique_sets(&rebuild.desired);
    let copied_expression = |column: &str| {
        let mapping = mappings.get(column)?;
        let current = current_columns.get(mapping.from.as_str())?;
        let desired = desired_columns.get(mapping.to.as_str())?;
        Some(sqlite_copy_expression(&sqlite_qualified_identifier(table, &mapping.from), &current.ty, &desired.ty))
    };
    for (position, (columns, predicate)) in unique_sets.iter().enumerate() {
        let Some(expressions) = columns.iter().map(|column| copied_expression(column)).collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let mut non_null = expressions.iter().map(|expression| format!("{expression} IS NOT NULL")).collect::<Vec<_>>();
        // A partial unique index only rejects duplicates among the rows its
        // condition matches.
        if let Some(predicate) = predicate {
            if predicate.fields().into_iter().any(|field| copied_expression(field).is_none()) {
                continue;
            }
            non_null.push(format!(
                "({})",
                predicate.to_sql(&|field| copied_expression(field).unwrap_or_else(|| "NULL".to_string()), false)
            ));
        }
        let condition = format!(
            "{} GROUP BY {} HAVING COUNT(*) > 1",
            if non_null.is_empty() { String::new() } else { non_null.join(" AND ") },
            expressions.join(", ")
        );
        statements.extend(sqlite_rebuild_group_guard(
            table,
            &format!("unique_{position}"),
            &condition,
            format!("Dinoco rebuild found duplicate values for unique constraint on {}.{}", table, columns.join(",")),
        ));
    }

    let mut create = rebuild.desired.clone();
    create.name = temporary.clone();
    statements.push(db.compile_create_table_migration(dinoco_engine::CreateTableMigration {
        table: create.name,
        columns: create.columns,
        foreign_keys: create.foreign_keys,
        if_not_exists: false,
    }));

    let copied = rebuild
        .column_mappings
        .iter()
        .map(|mapping| {
            let current = current_columns.get(mapping.from.as_str()).expect("mapped source column exists");
            let desired = desired_columns.get(mapping.to.as_str()).expect("mapped destination column exists");
            (
                sqlite_identifier(&mapping.to),
                sqlite_copy_expression(&sqlite_qualified_identifier(table, &mapping.from), &current.ty, &desired.ty),
            )
        })
        .collect::<Vec<_>>();
    if !copied.is_empty() {
        statements.push(format!(
            "INSERT INTO {} ({}) SELECT {} FROM {};",
            sqlite_identifier(&temporary),
            copied.iter().map(|(column, _)| column.as_str()).collect::<Vec<_>>().join(", "),
            copied.iter().map(|(_, expression)| expression.as_str()).collect::<Vec<_>>().join(", "),
            sqlite_identifier(table),
        ));
    }
    statements.push(format!("DROP TABLE {};", sqlite_identifier(table)));
    statements.extend(db.compile_rename_table_migration(dinoco_engine::RenameTableMigration {
        from: temporary,
        to: table.to_string(),
    }));
    statements.extend(
        rebuild
            .desired
            .indexes
            .iter()
            .filter(|index| !crate::sql::index_is_primary_key(index, &rebuild.desired))
            .cloned()
            .map(|index| {
                db.compile_create_index_migration(dinoco_engine::CreateIndexMigration {
                    table: table.to_string(),
                    index,
                })
            }),
    );
    statements
}

/// Every set of columns `table` keeps unique, with the condition of a partial
/// unique index.
fn sqlite_unique_sets(table: &crate::db::DatabaseTable) -> Vec<(Vec<String>, Option<dinoco_engine::IndexPredicate>)> {
    let mut sets = table
        .columns
        .iter()
        .filter(|column| column.unique && !column.primary_key)
        .map(|column| (vec![column.name.clone()], None))
        .collect::<Vec<_>>();
    let primary =
        table.columns.iter().filter(|column| column.primary_key).map(|column| column.name.clone()).collect::<Vec<_>>();
    if !primary.is_empty() {
        sets.push((primary, None));
    }
    sets.extend(
        table
            .indexes
            .iter()
            .filter(|index| index.kind == dinoco_engine::MigrationIndexKind::Unique)
            .map(|index| (index.columns.clone(), index.predicate.clone())),
    );
    sets.sort_by(|left, right| {
        left.0.cmp(&right.0).then_with(|| format!("{:?}", left.1).cmp(&format!("{:?}", right.1)))
    });
    sets.dedup();
    sets
}

fn sqlite_copy_expression(
    source: &str,
    current: &dinoco_engine::MigrationColumnType,
    desired: &dinoco_engine::MigrationColumnType,
) -> String {
    use dinoco_engine::MigrationColumnType;
    if current == desired
        || matches!(
            (current, desired),
            (MigrationColumnType::String, MigrationColumnType::Text)
                | (MigrationColumnType::Text, MigrationColumnType::String)
        )
    {
        return source.to_string();
    }
    match desired {
        MigrationColumnType::Integer => format!("CAST({source} AS INTEGER)"),
        MigrationColumnType::Float => format!("CAST({source} AS REAL)"),
        MigrationColumnType::Boolean => format!(
            "CASE WHEN LOWER(CAST({source} AS TEXT)) = 'true' THEN 1 WHEN LOWER(CAST({source} AS TEXT)) = 'false' THEN 0 ELSE CAST({source} AS INTEGER) END"
        ),
        MigrationColumnType::Json => format!("CAST({source} AS BLOB)"),
        MigrationColumnType::String
        | MigrationColumnType::Text
        | MigrationColumnType::DateTime
        | MigrationColumnType::Date
        | MigrationColumnType::Enum { .. } => format!("CAST({source} AS TEXT)"),
    }
}

fn sqlite_type_validation(
    source: &str,
    current: &dinoco_engine::MigrationColumnType,
    desired: &dinoco_engine::MigrationColumnType,
) -> Option<String> {
    use dinoco_engine::MigrationColumnType;
    if current == desired || matches!(desired, MigrationColumnType::Enum { .. }) {
        return None;
    }
    match desired {
        MigrationColumnType::Integer => Some(format!(
            "NOT (typeof({source}) = 'integer' OR typeof({source}) = 'real' AND {source} = CAST({source} AS INTEGER) OR typeof({source}) = 'text' AND printf('%lld', CAST({source} AS INTEGER)) = trim({source}))"
        )),
        MigrationColumnType::Boolean => Some(format!(
            "NOT (typeof({source}) = 'integer' AND {source} IN (0, 1) OR typeof({source}) = 'text' AND LOWER(trim({source})) IN ('0', '1', 'true', 'false'))"
        )),
        MigrationColumnType::Float => Some(format!("typeof({source}) NOT IN ('integer', 'real')")),
        MigrationColumnType::String
        | MigrationColumnType::Text
        | MigrationColumnType::DateTime
        | MigrationColumnType::Date
        | MigrationColumnType::Json
        | MigrationColumnType::Enum { .. } => None,
    }
}

fn sqlite_rebuild_guard(table: &str, suffix: &str, condition: String, message: String, value: String) -> Vec<String> {
    let guard = format!("__dinoco_validate_{table}_{suffix}");
    vec![
        format!(
            "CREATE TEMP TABLE {} (value TEXT, CONSTRAINT {} CHECK (0));",
            sqlite_identifier(&guard),
            sqlite_identifier(&message)
        ),
        format!(
            "INSERT INTO {} (value) SELECT CAST({value} AS TEXT) FROM {} WHERE {condition} LIMIT 1;",
            sqlite_identifier(&guard),
            sqlite_identifier(table)
        ),
        format!("DROP TABLE {};", sqlite_identifier(&guard)),
    ]
}

fn sqlite_rebuild_group_guard(table: &str, suffix: &str, condition: &str, message: String) -> Vec<String> {
    let guard = format!("__dinoco_validate_{table}_{suffix}");
    vec![
        format!(
            "CREATE TEMP TABLE {} (value TEXT, CONSTRAINT {} CHECK (0));",
            sqlite_identifier(&guard),
            sqlite_identifier(&message)
        ),
        format!(
            "INSERT INTO {} (value) SELECT 'duplicate' FROM {} WHERE {condition} LIMIT 1;",
            sqlite_identifier(&guard),
            sqlite_identifier(table)
        ),
        format!("DROP TABLE {};", sqlite_identifier(&guard)),
    ]
}

fn compile_sqlite_foreign_key_check(check: SqliteForeignKeyCheck) -> Vec<String> {
    let foreign_key = check.foreign_key;
    let guard = format!("__dinoco_validate_{}_{}", check.table, foreign_key.name);
    let child = "child";
    let parent = "parent";
    let present = foreign_key
        .columns
        .iter()
        .map(|column| format!("{child}.{} IS NOT NULL", sqlite_identifier(column)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let matches = foreign_key
        .columns
        .iter()
        .zip(&foreign_key.references_columns)
        .map(|(column, reference)| {
            format!("{parent}.{} = {child}.{}", sqlite_identifier(reference), sqlite_identifier(column))
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    let message = format!(
        "Dinoco rebuild found invalid foreign key {} on {} ({}) referencing {} ({})",
        foreign_key.name,
        check.table,
        foreign_key.columns.join(","),
        foreign_key.references_table,
        foreign_key.references_columns.join(",")
    );
    vec![
        format!(
            "CREATE TEMP TABLE {} (value TEXT, CONSTRAINT {} CHECK (0));",
            sqlite_identifier(&guard),
            sqlite_identifier(&message)
        ),
        format!(
            "INSERT INTO {} (value) SELECT 'orphan' FROM {} AS {child} WHERE {present} AND NOT EXISTS (SELECT 1 FROM {} AS {parent} WHERE {matches}) LIMIT 1;",
            sqlite_identifier(&guard),
            sqlite_identifier(&check.table),
            sqlite_identifier(&foreign_key.references_table),
        ),
        format!("DROP TABLE {};", sqlite_identifier(&guard)),
    ]
}

fn sqlite_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn sqlite_qualified_identifier(table: &str, column: &str) -> String {
    format!("{}.{}", sqlite_identifier(table), sqlite_identifier(column))
}

fn sqlite_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn preexisting_created_tables(plan: &MigrationPlan, current: &crate::db::DatabaseSchema) -> BTreeSet<String> {
    let existing = current.tables.iter().map(|table| table.name.as_str()).collect::<BTreeSet<_>>();
    plan.steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::CreateTable(item) if existing.contains(item.table.as_str()) => Some(item.table.clone()),
            _ => None,
        })
        .collect()
}

fn compile_down_plan(
    db: &CliDatabase,
    plan: &MigrationPlan,
    migration_name: &str,
    preserved_tables: &BTreeSet<String>,
) -> Vec<String> {
    let irreversible = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::CreateTable(item) if preserved_tables.contains(&item.table) => {
                Some(format!("table `{}` existed before this migration and was only adopted", item.table))
            }
            MigrationStep::DropEnum(item) => Some(format!("enum `{}` was dropped", item.name)),
            MigrationStep::AlterEnum(item) => Some(format!("enum `{}` lost or changed values", item.name)),
            MigrationStep::DropTable(item) => Some(format!("table `{}` was dropped", item.table)),
            MigrationStep::DropColumn(item) => Some(format!("column `{}.{}` was dropped", item.table, item.column)),
            MigrationStep::DropForeignKey(item) => {
                Some(format!("foreign key `{}.{}` was dropped without its old definition", item.table, item.name))
            }
            MigrationStep::RebuildTable(item) => {
                Some(format!("table `{}` was rebuilt with a changed schema", item.desired.name))
            }
            MigrationStep::ReplaceEnumValue(item) => Some(format!(
                "rows of `{}.{}` were changed from `{}` to `{}`",
                item.table, item.column, item.from, item.to
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !irreversible.is_empty() {
        return vec![
            "-- Automatic down migration intentionally not generated: this migration cannot be reversed without risking existing data.".to_string(),
            format!("-- Non-reversible detail(s): {}.", irreversible.join("; ")),
            "-- The dinoco_migrations and checksum records are intentionally retained. Restore a backup or write and review a manual down migration.".to_string(),
        ];
    }

    let migration_name = migration_name.replace('\'', "''");
    let mut statements = Vec::new();
    let created_tables = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::CreateTable(table) => Some(table.table.as_str()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    if !db.is_sqlite() {
        for step in &plan.steps {
            if let MigrationStep::CreateTable(table) = step {
                for foreign_key in &table.foreign_keys {
                    statements.extend(db.compile_drop_foreign_key_migration(dinoco_engine::DropForeignKeyMigration {
                        table: table.table.clone(),
                        name: foreign_key.name.clone(),
                    }));
                }
            }
        }
    }
    for step in &plan.steps {
        if let MigrationStep::AddForeignKey(migration) = step {
            statements.extend(db.compile_drop_foreign_key_migration(dinoco_engine::DropForeignKeyMigration {
                table: migration.table.clone(),
                name: migration.foreign_key.name.clone(),
            }));
        }
    }
    for table in created_table_drop_order(plan) {
        statements.push(db.compile_drop_table_migration(dinoco_engine::DropTableMigration { table, if_exists: true }));
    }
    for step in plan.steps.iter().rev() {
        match step {
            MigrationStep::CreateEnum(migration) => {
                statements.extend(
                    db.compile_drop_enum_migration(dinoco_engine::DropEnumMigration { name: migration.name.clone() }),
                );
            }
            MigrationStep::DropEnum(migration) => {
                statements.push(format!(
                    "-- Dropping enum `{}` is not reversible without its previous values.",
                    migration.name
                ));
            }
            MigrationStep::AlterEnum(migration) => {
                statements
                    .push(format!("-- Altering enum `{}` is not safely reversible by generated SQL.", migration.name));
            }
            MigrationStep::CreateTable(_) => {}
            MigrationStep::RenameTable(migration) => {
                statements.extend(db.compile_rename_table_migration(dinoco_engine::RenameTableMigration {
                    from: migration.to.clone(),
                    to: migration.from.clone(),
                }));
            }
            MigrationStep::DropTable(migration) => {
                statements.push(format!("-- Dropping table `{}` is not reversible without a backup.", migration.table));
            }
            MigrationStep::AddColumn(migration) => {
                statements.push(db.compile_drop_column_migration(dinoco_engine::DropColumnMigration {
                    table: migration.table.clone(),
                    column: migration.column.name.clone(),
                }));
            }
            MigrationStep::DropColumn(migration) => {
                statements.push(format!(
                    "-- Dropping column `{}.{}` is not reversible without a backup.",
                    migration.table, migration.column
                ));
            }
            MigrationStep::AlterColumn(migration) => {
                statements.extend(db.compile_alter_column_migration(dinoco_engine::AlterColumnMigration {
                    table: migration.table.clone(),
                    current: migration.desired.clone(),
                    desired: migration.current.clone(),
                }));
            }
            MigrationStep::RenameColumn(migration) => {
                statements.extend(db.compile_rename_column_migration(dinoco_engine::RenameColumnMigration {
                    table: migration.table.clone(),
                    from: migration.to.clone(),
                    to: migration.from.clone(),
                }));
            }
            MigrationStep::AddForeignKey(_) => {}
            MigrationStep::DropForeignKey(migration) => {
                statements.push(format!(
                    "-- Dropping foreign key `{}.{}` is not reversible without the previous relation definition.",
                    migration.table, migration.name
                ));
            }
            MigrationStep::CreateIndex(migration) => {
                if !created_tables.contains(migration.table.as_str()) {
                    statements.push(db.compile_drop_index_migration(dinoco_engine::DropIndexMigration {
                        table: migration.table.clone(),
                        index: migration.index.clone(),
                    }));
                }
            }
            MigrationStep::DropIndex(migration) => {
                statements.push(db.compile_create_index_migration(dinoco_engine::CreateIndexMigration {
                    table: migration.table.clone(),
                    index: migration.index.clone(),
                }));
            }
            // Both make the migration irreversible, so no down SQL is generated.
            MigrationStep::RebuildTable(_) | MigrationStep::ReplaceEnumValue(_) => {}
        }
    }

    if !db.is_sqlite() {
        statements.push(format!("DELETE FROM dinoco_migration_schemas WHERE name = '{migration_name}';"));
    }
    statements.push(format!("DELETE FROM dinoco_migration_checksums WHERE name = '{migration_name}';"));
    statements.push(format!("DELETE FROM dinoco_migrations WHERE name = '{migration_name}';"));

    if db.is_sqlite() {
        let mut transactional = vec![
            "PRAGMA foreign_keys = ON;".to_string(),
            "BEGIN IMMEDIATE;".to_string(),
            "PRAGMA defer_foreign_keys = ON;".to_string(),
        ];
        transactional.extend(statements);
        transactional.push("COMMIT;".to_string());
        transactional
    } else {
        statements
    }
}

fn created_table_drop_order(plan: &MigrationPlan) -> Vec<String> {
    let tables = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::CreateTable(table) => Some((table.table.clone(), table)),
            _ => None,
        })
        .collect::<BTreeMap<_, _>>();
    let mut incoming = tables.keys().map(|name| (name.clone(), 0usize)).collect::<BTreeMap<_, _>>();
    let mut parents = BTreeMap::<String, BTreeSet<String>>::new();

    for (child, table) in &tables {
        for parent in table
            .foreign_keys
            .iter()
            .map(|foreign_key| &foreign_key.references_table)
            .filter(|parent| *parent != child && tables.contains_key(*parent))
        {
            if parents.entry(child.clone()).or_default().insert(parent.clone()) {
                *incoming.get_mut(parent).expect("created parent table has an incoming counter") += 1;
            }
        }
    }

    let mut ready =
        incoming.iter().filter(|(_, count)| **count == 0).map(|(name, _)| name.clone()).collect::<BTreeSet<_>>();
    let mut ordered = Vec::with_capacity(tables.len());
    while let Some(name) = ready.pop_first() {
        ordered.push(name.clone());
        for parent in parents.get(&name).into_iter().flatten() {
            let count = incoming.get_mut(parent).expect("created parent table has an incoming counter");
            *count -= 1;
            if *count == 0 {
                ready.insert(parent.clone());
            }
        }
    }

    let remaining = tables.keys().filter(|name| !ordered.contains(name)).cloned().collect::<Vec<_>>();
    ordered.extend(remaining);
    ordered
}

fn describe_step(step: &MigrationStep) -> String {
    match step {
        MigrationStep::CreateEnum(item) => format!("Create enum `{}`", item.name),
        MigrationStep::DropEnum(item) => format!("Drop enum `{}`", item.name),
        MigrationStep::AlterEnum(item) => format!("Alter enum `{}`", item.name),
        MigrationStep::CreateTable(item) => format!("Create table `{}`", item.table),
        MigrationStep::DropTable(item) => format!("Drop table `{}`", item.table),
        MigrationStep::RenameTable(item) => format!("Rename table `{}` to `{}`", item.from, item.to),
        MigrationStep::AddColumn(item) => format!("Add column `{}.{}`", item.table, item.column.name),
        MigrationStep::DropColumn(item) => format!("Drop column `{}.{}`", item.table, item.column),
        MigrationStep::AlterColumn(item) => format!("Alter column `{}.{}`", item.table, item.desired.name),
        MigrationStep::RenameColumn(item) => format!("Rename column `{}.{}` to `{}`", item.table, item.from, item.to),
        MigrationStep::AddForeignKey(item) => format!("Add foreign key `{}.{}`", item.table, item.foreign_key.name),
        MigrationStep::DropForeignKey(item) => format!("Drop foreign key `{}.{}`", item.table, item.name),
        MigrationStep::CreateIndex(item) => {
            format!("Create index `{}.{}`{}", item.table, item.index.name, index_condition(&item.index))
        }
        MigrationStep::DropIndex(item) => format!("Drop index `{}.{}`", item.table, item.index.name),
        MigrationStep::ReplaceEnumValue(item) => format!(
            "Replace `{}` with `{}` in `{}.{}` ({})",
            item.from,
            item.to,
            item.table,
            item.column,
            ui::plural(item.rows as usize, "row", "rows")
        ),
        MigrationStep::RebuildTable(item) => {
            let changes = item.changes.iter().map(describe_step).collect::<Vec<_>>().join("; ");
            if changes.is_empty() {
                format!("Rebuild table `{}`", item.desired.name)
            } else {
                format!("Rebuild table `{}`: {changes}", item.desired.name)
            }
        }
    }
}

fn migration_dirs(path: &Path) -> anyhow::Result<Vec<PathBuf>> {
    if !path.exists() {
        return Ok(Vec::new());
    }

    fs::read_dir(path)?
        .map(|entry| Ok(entry?.path()))
        .filter(|entry: &anyhow::Result<PathBuf>| entry.as_ref().map(|path| path.is_dir()).unwrap_or(true))
        // The database's saved models (and their staging folder) sit next to
        // the migrations but aren't migrations.
        .filter(|entry: &anyhow::Result<PathBuf>| {
            entry.as_ref().map_or(true, |path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_none_or(|name| name != SAVED_SCHEMA_DIR && !name.starts_with('.'))
            })
        })
        .collect()
}

fn write_migration_artifacts(directory: &Path, up: &str, down: &str) -> anyhow::Result<()> {
    write_atomic_file(&directory.join("up.sql"), up.as_bytes())?;
    write_atomic_file(&directory.join("down.sql"), down.as_bytes())?;
    OpenOptions::new().read(true).open(directory)?.sync_all().context("failed to sync migration directory")?;
    Ok(())
}

fn publish_migration_artifacts(
    migrations: &Path,
    database: &str,
    name: &str,
    up: &str,
    down: &str,
) -> anyhow::Result<PathBuf> {
    let destination = migrations.join(name);
    let staging_parent = Path::new("dinoco/.migration-staging");
    let staging_root = staging_parent.join(database);
    fs::create_dir_all(&staging_root).context("failed to create the migration staging directory")?;
    let staged = staging_root.join(name);
    fs::create_dir(&staged)
        .with_context(|| format!("failed to reserve unique migration staging directory {}", staged.display()))?;

    let publish = (|| -> anyhow::Result<()> {
        write_migration_artifacts(&staged, up, down)?;
        fs::rename(&staged, &destination).with_context(|| {
            format!("failed to atomically publish migration {} to {}", staged.display(), destination.display())
        })?;
        OpenOptions::new()
            .read(true)
            .open(migrations)?
            .sync_all()
            .context("failed to sync the migrations directory")?;
        Ok(())
    })();

    if publish.is_err() {
        let _ = fs::remove_dir_all(&staged);
    }
    let _ = fs::remove_dir(&staging_root);
    let _ = fs::remove_dir(staging_parent);
    publish?;
    Ok(destination)
}

fn write_atomic_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let file_name = path.file_name().and_then(|name| name.to_str()).context("invalid migration artifact name")?;
    let temporary = path.with_file_name(format!(".{file_name}.tmp"));
    let write = (|| -> anyhow::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .with_context(|| format!("failed to stage {}", path.display()))?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if write.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write
}

fn statements_sql(statements: &[String]) -> String {
    statements
        .iter()
        .map(|statement| {
            let statement = statement.trim();
            if statement.ends_with(';') { statement.to_string() } else { format!("{statement};") }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn migration_name(name: &str) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("{nanos}_{}_{name}", std::process::id())
}

#[doc(hidden)]
pub fn split_sql(sql: &str) -> anyhow::Result<Vec<String>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        SingleQuote,
        DoubleQuote,
        Backtick,
        Bracket,
        LineComment,
        BlockComment,
        DollarQuote,
    }

    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let mut state = State::Normal;
    let mut dollar_delimiter = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        match state {
            State::Normal => match (byte, next) {
                (b'-', Some(b'-')) => {
                    state = State::LineComment;
                    index += 2;
                }
                (b'/', Some(b'*')) => {
                    state = State::BlockComment;
                    index += 2;
                }
                (b'\'', _) => {
                    state = State::SingleQuote;
                    index += 1;
                }
                (b'"', _) => {
                    state = State::DoubleQuote;
                    index += 1;
                }
                (b'`', _) => {
                    state = State::Backtick;
                    index += 1;
                }
                (b'[', _) => {
                    state = State::Bracket;
                    index += 1;
                }
                (b'$', _) => {
                    if let Some(end) = dollar_quote_delimiter_end(bytes, index) {
                        dollar_delimiter = bytes[index..end].to_vec();
                        state = State::DollarQuote;
                        index = end;
                    } else {
                        index += 1;
                    }
                }
                (b';', _) => {
                    if !sql[start..index].trim().is_empty() {
                        statements.push(sql[start..index].trim().to_string());
                    }
                    start = index + 1;
                    index += 1;
                }
                _ => index += 1,
            },
            State::LineComment => {
                index += 1;
                if byte == b'\n' || byte == b'\r' {
                    state = State::Normal;
                }
            }
            State::BlockComment => {
                if byte == b'*' && next == Some(b'/') {
                    state = State::Normal;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            State::DollarQuote => {
                if bytes[index..].starts_with(&dollar_delimiter) {
                    index += dollar_delimiter.len();
                    state = State::Normal;
                } else {
                    index += 1;
                }
            }
            State::SingleQuote | State::DoubleQuote | State::Backtick | State::Bracket => {
                let closing = match state {
                    State::SingleQuote => b'\'',
                    State::DoubleQuote => b'"',
                    State::Backtick => b'`',
                    State::Bracket => b']',
                    _ => unreachable!(),
                };
                if byte == b'\\' && state != State::Bracket {
                    index = (index + 2).min(bytes.len());
                } else {
                    index += 1;
                    if byte == closing {
                        if bytes.get(index) == Some(&closing) {
                            index += 1;
                        } else {
                            state = State::Normal;
                        }
                    }
                }
            }
        }
    }
    if matches!(
        state,
        State::SingleQuote
            | State::DoubleQuote
            | State::Backtick
            | State::Bracket
            | State::BlockComment
            | State::DollarQuote
    ) {
        anyhow::bail!("Migration SQL contains an unterminated quote or block comment.");
    }
    if !sql[start..].trim().is_empty() {
        statements.push(sql[start..].trim().to_string());
    }
    Ok(statements)
}

fn dollar_quote_delimiter_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start + 1;
    while let Some(byte) = bytes.get(index).copied() {
        if byte == b'$' {
            return Some(index + 1);
        }
        if !(byte == b'_' || byte.is_ascii_alphanumeric()) {
            return None;
        }
        index += 1;
    }
    None
}

#[doc(hidden)]
pub fn validate_server_migration_sql(sql: &str) -> anyhow::Result<()> {
    for statement in split_sql(sql)? {
        let surface = sql_control_surface(&statement);
        let normalized = surface.split_whitespace().collect::<Vec<_>>().join(" ");
        let tokens = surface
            .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .filter(|token| !token.is_empty())
            .collect::<Vec<_>>();
        let forbidden_context = [
            "begin",
            "start transaction",
            "commit",
            "rollback",
            "savepoint",
            "release savepoint",
            "use",
            "set search_path",
            "set schema",
            "set foreign_key_checks",
            "set autocommit",
            "delimiter",
        ];
        let token_context_control = matches!(
            tokens.as_slice(),
            ["begin", ..]
                | ["commit", ..]
                | ["rollback", ..]
                | ["savepoint", ..]
                | ["release", "savepoint", ..]
                | ["start", "transaction", ..]
                | ["use", ..]
                | ["delimiter", ..]
                | ["set", ..]
        );
        if token_context_control
            || forbidden_context
                .iter()
                .any(|prefix| normalized == *prefix || normalized.starts_with(&format!("{prefix} ")))
        {
            anyhow::bail!(
                "Migration SQL may not control transactions, switch databases/schemas, disable integrity checks, or use client DELIMITER directives: `{}`.",
                statement.lines().next().unwrap_or_default().trim()
            );
        }
        let creates_dynamic_sql = tokens.first() == Some(&"create")
            && tokens.iter().any(|token| matches!(*token, "function" | "procedure" | "trigger" | "event"));
        if tokens.first().is_some_and(|token| matches!(*token, "do" | "call" | "prepare" | "execute"))
            || creates_dynamic_sql
        {
            anyhow::bail!(
                "Migration SQL may not define or invoke dynamic/procedural SQL because its effects cannot be validated safely: `{}`. Use explicit reviewable DDL/DML statements.",
                statement.lines().next().unwrap_or_default().trim()
            );
        }
        if [
            "dinoco_migrations",
            "dinoco_migration_checksums",
            "dinoco_migration_schemas",
            "dinoco_migrations_checksum_required",
            "dinoco_migrations_schema_snapshots_required",
            "get_lock",
            "release_lock",
            "pg_advisory_lock",
            "pg_advisory_xact_lock",
            "pg_advisory_unlock",
        ]
        .iter()
        .any(|reserved| {
            surface
                .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
                .any(|token| token == *reserved)
        }) {
            anyhow::bail!("Migration SQL may not read or mutate Dinoco history metadata or migration locks.");
        }
    }
    Ok(())
}

fn sql_control_surface(sql: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        SingleQuote,
        LineComment,
        BlockComment,
        DollarQuote,
    }
    let bytes = sql.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut state = State::Normal;
    let mut dollar_delimiter = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        match state {
            State::Normal => match (byte, next) {
                (b'-', Some(b'-')) => {
                    output.extend_from_slice(b"  ");
                    index += 2;
                    state = State::LineComment;
                }
                (b'/', Some(b'*')) => {
                    output.extend_from_slice(b"  ");
                    index += 2;
                    state = State::BlockComment;
                }
                (b'\'', _) => {
                    output.push(b' ');
                    index += 1;
                    state = State::SingleQuote;
                }
                (b'$', _) => {
                    if let Some(end) = dollar_quote_delimiter_end(bytes, index) {
                        output.resize(output.len() + end - index, b' ');
                        dollar_delimiter = bytes[index..end].to_vec();
                        state = State::DollarQuote;
                        index = end;
                    } else {
                        output.push(byte.to_ascii_lowercase());
                        index += 1;
                    }
                }
                _ => {
                    output.push(byte.to_ascii_lowercase());
                    index += 1;
                }
            },
            State::SingleQuote => {
                output.push(b' ');
                if byte == b'\\' {
                    index += 1;
                    if index < bytes.len() {
                        output.push(b' ');
                        index += 1;
                    }
                } else {
                    index += 1;
                    if byte == b'\'' {
                        if bytes.get(index) == Some(&b'\'') {
                            output.push(b' ');
                            index += 1;
                        } else {
                            state = State::Normal;
                        }
                    }
                }
            }
            State::LineComment => {
                output.push(if byte == b'\n' || byte == b'\r' { byte } else { b' ' });
                index += 1;
                if byte == b'\n' || byte == b'\r' {
                    state = State::Normal;
                }
            }
            State::BlockComment => {
                output.push(b' ');
                if byte == b'*' && next == Some(b'/') {
                    output.push(b' ');
                    index += 2;
                    state = State::Normal;
                } else {
                    index += 1;
                }
            }
            State::DollarQuote => {
                if bytes[index..].starts_with(&dollar_delimiter) {
                    output.resize(output.len() + dollar_delimiter.len(), b' ');
                    index += dollar_delimiter.len();
                    state = State::Normal;
                } else {
                    output.push(b' ');
                    index += 1;
                }
            }
        }
    }
    String::from_utf8(output).expect("SQL control surface preserves UTF-8 bytes").to_ascii_lowercase()
}

/// ` where <condition>` for a partial index, empty otherwise.
fn index_condition(index: &dinoco_engine::MigrationIndex) -> String {
    index.predicate.as_ref().map_or_else(String::new, |predicate| format!(" where {predicate}"))
}
