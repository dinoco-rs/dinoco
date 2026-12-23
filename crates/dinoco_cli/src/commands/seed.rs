use std::path::Path;

use crate::error::CliError;
use crate::schema::{Questions, select_target};
use crate::ui;

const QUESTIONS: Questions =
    Questions { workspace: "Which workspace do you want to seed?", database: None, schema: None };

/// `dinoco seed`: runs the project's seed with a client for every database
/// of the workspace.
pub async fn run(workspace: Option<String>) -> anyhow::Result<()> {
    let [file, directory] = dinoco_codegen::SEED_PATHS;
    let seed = match (Path::new(file).is_file(), Path::new(directory).is_file()) {
        (true, true) => {
            return Err(CliError::usage("The seed is defined twice.")
                .reason(format!("Both {file} and {directory} exist, and Rust accepts only one of them."))
                .hint(format!("Keep one: move {file} into {directory}, or delete the directory."))
                .into());
        }
        (true, false) => file,
        (false, true) => directory,
        (false, false) => {
            return Err(CliError::usage("There is no seed to run.")
                .reason(format!("Neither {file} nor {directory} exists."))
                .hint(format!(
                    "Create {file} with `pub async fn seed(client: &dinoco::DinocoClient) -> dinoco::anyhow::Result<()>`, then run `dinoco models generate`."
                ))
                .into());
        }
    };
    // The runner builds the seed with the generated `dinoco/mod.rs`, which
    // declares the models and the seed.
    let generated = std::fs::read_to_string("dinoco/mod.rs").unwrap_or_default();
    if !Path::new("dinoco/models/mod.rs").is_file() || generated.is_empty() {
        return Err(CliError::usage("The models have not been generated yet.")
            .reason(format!("The seed in {seed} runs with dinoco/mod.rs and dinoco/models/, which do not exist."))
            .hint("Run `dinoco models generate`, then `dinoco seed` again.")
            .into());
    }
    if !generated.lines().any(|line| line.trim() == "pub mod seed;") {
        return Err(CliError::usage("dinoco/mod.rs does not declare the seed yet.")
            .reason(format!("{seed} was created after the models were last generated."))
            .hint("Run `dinoco models generate`, then `dinoco seed` again.")
            .into());
    }

    let target = select_target(workspace.as_deref(), None, None, QUESTIONS)?;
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
        fields.push((
            "Database",
            format!("{}  {}", config.title(), crate::db::redact_database_url(&config.database_url)),
        ));
    }
    fields.push(("Seed", seed.to_string()));
    ui::fields(&fields);
    ui::blank();

    ui::progress(format!("Running {seed} (building the Dinoco runner)..."));
    crate::runner::seed(&configs)?;
    ui::success("Seed applied");
    Ok(())
}
