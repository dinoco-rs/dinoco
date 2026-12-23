mod ast;
mod error;
mod parser;
mod project;

pub use ast::*;
pub use error::*;
pub use project::{Project, SCHEMA_FILE, compile_project, prefixed_name};

pub type CompileResult<T> = Result<T, CompileError>;

/// Parses a `.dinoco` source without running semantic validation.
///
/// Editors can use this to report every semantic issue in a syntactically valid
/// document instead of stopping at the compiler's first validation error.
pub fn parse(source: &str) -> CompileResult<Schema> {
    parser::parse_schema(source)
}

/// Compiles models and enums given as text, without a database: what a file
/// of a models folder holds. Projects compile through [`compile_project`] and
/// [`Project::compile_database`].
pub fn compile(source: &str) -> CompileResult<Schema> {
    let schema = parse(source)?;
    for item in &schema.items {
        let origin = match item {
            SchemaItem::Model(_) | SchemaItem::Enum(_) => continue,
            SchemaItem::Import(import) => &import.origin,
            SchemaItem::Config(config) => &config.origin,
            SchemaItem::Database(database) => &database.origin,
            SchemaItem::Workspace(workspace) => &workspace.origin,
        };
        return Err(CompileError::at(
            "Only models and enums can be compiled from text; databases and workspaces are read from \
             `schema.dinoco` with `compile_project`",
            origin,
        ));
    }
    parser::validate_schema(&schema)?;
    Ok(schema)
}
