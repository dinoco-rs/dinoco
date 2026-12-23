//! `dinoco db reset`: deletes every table and enum of the workspace's
//! databases.

use std::hash::{BuildHasher, Hasher};

use crate::db::{CliDatabase, ResetContents, redact_database_url};
use crate::error::CliError;
use crate::prompt;
use crate::schema::{Questions, RuntimeConfig, select_target};
use crate::ui;

const QUESTIONS: Questions = Questions {
    workspace: "Which workspace's databases do you want to reset?",
    database: Some("Which database do you want to reset?"),
    schema: None,
};

pub async fn run(workspace: Option<String>) -> anyhow::Result<()> {
    run_with(workspace, None).await
}

/// `dinoco db reset`, on every database of the workspace or on `database`.
pub async fn run_with(workspace: Option<String>, database: Option<String>) -> anyhow::Result<()> {
    let target = select_target(workspace.as_deref(), database.as_deref(), None, QUESTIONS)?;
    let configs = target
        .databases
        .iter()
        .map(|database| target.runtime_config(&database.name))
        .collect::<anyhow::Result<Vec<_>>>()?;

    ui::heading("Target");
    let mut fields = Vec::new();
    if let Some(workspace) = target.workspace() {
        fields.push(("Workspace", workspace.to_string()));
    }
    for config in &configs {
        fields.push(("Database", format!("{}  {}", config.title(), redact_database_url(&config.database_url))));
    }
    ui::fields(&fields);
    ui::blank();

    let mut resets: Vec<(&RuntimeConfig, CliDatabase, ResetContents)> = Vec::with_capacity(configs.len());
    for config in &configs {
        let db = CliDatabase::connect(config).await?;
        let contents = db.reset_contents().await?;
        if contents.is_empty() {
            ui::info(format!("`{}` has no tables or enums.", config.name));
            continue;
        }
        resets.push((config, db, contents));
    }
    if resets.is_empty() {
        ui::info("Nothing was changed.");
        return Ok(());
    }
    let several = configs.len() > 1;
    for (config, _, contents) in &resets {
        render_contents(several.then_some(config.name.as_str()), contents);
    }

    if !prompt::is_interactive() {
        return Err(CliError::decision_required("`dinoco db reset` must be confirmed in an interactive terminal.")
            .reason("It permanently deletes every table and enum, so it never runs unattended.")
            .hint("Run the command in an interactive terminal.")
            .into());
    }

    let names = resets.iter().map(|(config, _, _)| format!("`{}`", config.name)).collect::<Vec<_>>().join(", ");
    let target_label = match (resets.as_slice(), target.workspace()) {
        ([(config, _, _)], Some(workspace)) => {
            format!("the `{}` {} database of `{workspace}`", config.name, config.database_label())
        }
        ([(config, _, _)], None) => format!("the {} database `{}`", config.database_label(), config.name),
        (_, Some(workspace)) => format!("the databases {names} of `{workspace}`"),
        (_, None) => format!("the databases {names}"),
    };
    let code = confirmation_code();
    confirm_reset(
        || prompt::confirm(&format!("Delete every table and enum of {target_label}? This cannot be undone."), false),
        |question| {
            ui::line(format!("Confirmation code: {code}"));
            prompt::text(question)
        },
        &code,
    )?;

    for (config, db, contents) in &resets {
        db.reset(contents).await?;
        let scope = if several { format!("`{}` reset", config.name) } else { "Database reset".to_string() };
        ui::success(format!(
            "{scope}: {} and {} deleted.",
            ui::plural(contents.tables.len(), "table", "tables"),
            ui::plural(contents.enums.len(), "enum", "enums")
        ));
    }
    let mut command = super::command_line("migrate run", target.workspace());
    if let Some(database) = &database {
        command.push_str(&format!(" --database {database}"));
    }
    ui::text(format!("Run `{command}` to create the schema again."));
    Ok(())
}

/// What a reset drops; `database` names the database when several are reset.
fn render_contents(database: Option<&str>, contents: &ResetContents) {
    match database {
        Some(name) => ui::heading(&format!("Reset `{name}`")),
        None => ui::heading("Reset"),
    }
    ui::impact(true, "Every table and enum below is dropped, with all of its rows. This cannot be undone.");
    for table in &contents.tables {
        ui::change(ui::Change::Remove, format!("Table `{table}`"));
    }
    for name in &contents.enums {
        ui::change(ui::Change::Remove, format!("Enum `{name}`"));
    }
    for publication in &contents.publications {
        ui::change(ui::Change::Remove, format!("Watch publication `{publication}`"));
    }
    ui::blank();
}

/// The two confirmations of a reset: a yes/no question, then the
/// confirmation `code`, typed back. Either refusal cancels it.
#[doc(hidden)]
pub fn confirm_reset(
    confirm: impl FnOnce() -> Result<bool, CliError>,
    ask_code: impl FnOnce(&str) -> Result<String, CliError>,
    code: &str,
) -> Result<(), CliError> {
    if !confirm()? {
        return Err(CliError::cancelled("Reset cancelled. Nothing was changed."));
    }
    let typed = ask_code("Type the confirmation code to reset the database:")?;
    if typed.trim() != code {
        return Err(CliError::cancelled("The confirmation code did not match. Nothing was changed."));
    }
    Ok(())
}

/// A random 8-digit code.
#[doc(hidden)]
pub fn confirmation_code() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher
        .write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    format!("{:08}", hasher.finish() % 100_000_000)
}
