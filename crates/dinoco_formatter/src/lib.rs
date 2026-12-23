mod comments;
mod config;
mod layout;
mod model;
mod utils;
mod value;

use dinoco_compiler::{CompileError, Schema, SchemaItem};

use crate::config::{format_config, format_database, format_workspace};
use crate::layout::LayoutHints;
use crate::model::{format_enum, format_model, format_model_with_layout};

#[derive(Debug, Clone)]
pub struct FormatterConfig {
    pub indent_width: usize,
    pub final_newline: bool,
    /// Indent using a single tab per level instead of `indent_width` spaces.
    pub use_tabs: bool,
    /// Maximum preferred line width before wrappable constructs (imports,
    /// attributes with named arguments) are broken into multiple lines.
    pub max_width: usize,
    /// Drop all `#`/`//` comments instead of reattaching them to the
    /// formatted output.
    pub strip_comments: bool,
}

impl Default for FormatterConfig {
    fn default() -> Self {
        Self { indent_width: 4, final_newline: true, use_tabs: false, max_width: 100, strip_comments: false }
    }
}

impl FormatterConfig {
    pub fn indent(&self) -> String {
        if self.use_tabs { "\t".to_string() } else { " ".repeat(self.indent_width) }
    }
}

pub fn format_from_raw(source: &str) -> Result<String, CompileError> {
    format_from_raw_with_config(source, &FormatterConfig::default())
}

pub fn format_from_raw_with_config(source: &str, config: &FormatterConfig) -> Result<String, CompileError> {
    // Syntax only: a file of a models folder refers to models of the other
    // files, and `schema.dinoco` to folders, so neither validates alone.
    let schema = dinoco_compiler::parse(source)?;
    let layout = LayoutHints::from_source(source, &schema);
    let formatted = format_schema_with_layout(&schema, config, &layout);

    Ok(if config.strip_comments { formatted } else { comments::restore(source, &formatted) })
}

/// Formats a file of a models folder. The same as [`format_from_raw_with_config`],
/// kept for editors that format fragments through it.
pub fn format_fragment_from_raw_with_config(source: &str, config: &FormatterConfig) -> Result<String, CompileError> {
    let schema = dinoco_compiler::parse(source)?;
    let layout = LayoutHints::from_source(source, &schema);
    let formatted = format_schema_with_layout(&schema, config, &layout);

    Ok(if config.strip_comments { formatted } else { comments::restore(source, &formatted) })
}

pub fn format_schema(schema: &Schema, config: &FormatterConfig) -> String {
    let mut blocks = Vec::new();

    for item in &schema.items {
        blocks.push((
            matches!(item, SchemaItem::Import(_)),
            match item {
                SchemaItem::Import(import) => format_import(import, config),
                SchemaItem::Config(config_block) => format_config(config_block, config),
                SchemaItem::Database(database) => format_database(database, config),
                SchemaItem::Workspace(workspace) => format_workspace(workspace, config),
                SchemaItem::Enum(enum_def) => format_enum(enum_def, config),
                SchemaItem::Model(model) => format_model(model, config),
            },
        ));
    }

    let mut output = join_blocks(blocks);

    if config.final_newline {
        output.push('\n');
    }

    output
}

fn format_schema_with_layout(schema: &Schema, config: &FormatterConfig, layout: &LayoutHints) -> String {
    let mut blocks = Vec::new();

    for item in &schema.items {
        blocks.push((
            matches!(item, SchemaItem::Import(_)),
            match item {
                SchemaItem::Import(import) => format_import(import, config),
                SchemaItem::Config(config_block) => format_config(config_block, config),
                SchemaItem::Database(database) => format_database(database, config),
                SchemaItem::Workspace(workspace) => format_workspace(workspace, config),
                SchemaItem::Enum(enum_def) => format_enum(enum_def, config),
                SchemaItem::Model(model) => {
                    format_model_with_layout(model, config, layout.model_blank_lines(&model.name))
                }
            },
        ));
    }

    let mut output = join_blocks(blocks);
    if config.final_newline {
        output.push('\n');
    }
    output
}

fn format_import(import: &dinoco_compiler::Import, config: &FormatterConfig) -> String {
    let path = import.path.replace('\\', "\\\\").replace('"', "\\\"");
    let single_line = format!("import {{ {} }} from \"{path}\"", import.symbols.join(", "));
    if single_line.len() <= config.max_width {
        return single_line;
    }

    let indent = config.indent();
    let mut output = String::from("import {\n");
    for symbol in &import.symbols {
        output.push_str(&indent);
        output.push_str(symbol);
        output.push_str(",\n");
    }
    output.push_str(&format!("}} from \"{path}\""));
    output
}

fn join_blocks(blocks: Vec<(bool, String)>) -> String {
    let mut output = String::new();
    let mut previous_import = false;
    for (index, (is_import, block)) in blocks.into_iter().enumerate() {
        if index > 0 {
            output.push_str(if previous_import && is_import { "\n" } else { "\n\n" });
        }
        output.push_str(&block);
        previous_import = is_import;
    }
    output
}
