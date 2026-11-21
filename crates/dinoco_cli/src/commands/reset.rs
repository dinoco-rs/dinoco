//! `dinoco db reset`: deletes every table and enum of a database.

use std::hash::{BuildHasher, Hasher};

use crate::db::{CliDatabase, ResetContents, redact_database_url};
use crate::error::CliError;
use crate::prompt;
use crate::schema::{read_schema_for_workspace, runtime_config};
use crate::ui;

const WORKSPACE_QUESTION: &str = "Which workspace's database do you want to reset?";

pub async fn run(workspace: Option<String>) -> anyhow::Result<()> {
    let (_, schema, workspace) = read_schema_for_workspace(workspace.as_deref(), WORKSPACE_QUESTION)?;
    let config = runtime_config(&schema)?;

    ui::heading("Target");
    let mut fields = vec![("Database", config.database_label().to_string())];
    if let Some(workspace) = &workspace {
        fields.push(("Workspace", workspace.clone()));
    }
    fields.push(("Location", redact_database_url(&config.database_url)));
    ui::fields(&fields);
    ui::blank();

    let db = CliDatabase::connect(&config).await?;
    let contents = db.reset_contents().await?;
    if contents.is_empty() {
        ui::info("The database has no tables or enums. Nothing was changed.");
        return Ok(());
    }
    render_contents(&contents);

    if !prompt::is_interactive() {
        return Err(CliError::decision_required("`dinoco db reset` must be confirmed in an interactive terminal.")
            .reason("It permanently deletes every table and enum, so it never runs unattended.")
            .hint("Run the command in an interactive terminal.")
            .into());
    }

    let target = match &workspace {
        Some(workspace) => format!("the `{workspace}` {} database", config.database_label()),
        None => format!("the {} database", config.database_label()),
    };
    let code = confirmation_code();
    confirm_reset(
        || prompt::confirm(&format!("Delete every table and enum of {target}? This cannot be undone."), false),
        |question| {
            ui::line(format!("Confirmation code: {code}"));
            prompt::text(question)
        },
        &code,
    )?;

    db.reset(&contents).await?;
    ui::success(format!(
        "Database reset: {} and {} deleted.",
        ui::plural(contents.tables.len(), "table", "tables"),
        ui::plural(contents.enums.len(), "enum", "enums")
    ));
    ui::text(format!("Run `{}` to create the schema again.", super::command_line("migrate run", workspace.as_deref())));
    Ok(())
}

fn render_contents(contents: &ResetContents) {
    ui::heading("Reset");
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
