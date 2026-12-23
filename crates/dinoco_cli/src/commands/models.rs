use crate::schema::{Questions, select_target};
use crate::ui;

const QUESTIONS: Questions = Questions {
    workspace: "Which workspace do you want to generate the models for?",
    database: Some("Which database's models do you want to generate?"),
    schema: Some("Which models do you want to generate from?"),
};

pub async fn generate(workspace: Option<String>) -> anyhow::Result<()> {
    generate_with(workspace, None, None).await
}

/// `dinoco models generate`: the models of every database of the workspace.
/// `schema_from` makes `database` (or the workspace's only database) use the
/// models saved for another database.
pub async fn generate_with(
    workspace: Option<String>,
    database: Option<String>,
    schema_from: Option<String>,
) -> anyhow::Result<()> {
    let target = select_target(workspace.as_deref(), database.as_deref(), schema_from.as_deref(), QUESTIONS)?;
    if target.workspace().is_some() || target.databases.len() > 1 {
        ui::heading("Target");
        let mut fields = Vec::new();
        if let Some(workspace) = target.workspace() {
            fields.push(("Workspace", workspace.to_string()));
        }
        for database in &target.databases {
            fields.push((
                "Database",
                format!("{}  ←  {}", database.name, target.source_label(&database.name, &database.source)),
            ));
        }
        ui::fields(&fields);
        ui::blank();
    }
    crate::runner::generate_models(&target)?;
    ui::success("Rust models generated at dinoco/models/");
    Ok(())
}
