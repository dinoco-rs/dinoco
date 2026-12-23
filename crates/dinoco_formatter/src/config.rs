//! `database` and `workspace` blocks of `schema.dinoco`, and the removed
//! `config` block.
//!
//! Each entry takes one line. Strings, `env(...)`, numbers and objects are
//! written `key = value`, with the `=` of consecutive one-line entries
//! aligned; references, booleans and arrays read as `key value`:
//! `fallback Replica`, `with_multi_database true`, `databases [Main, Billing]`.
//! A value that spans lines is set apart by blank lines.

use dinoco_compiler::{ConfigBlock, ConfigEntry, ConfigValue, DatabaseBlock, WorkspaceBlock};

use crate::FormatterConfig;
use crate::value::format_config_value;

/// A `config { ... }` block, removed in v3: kept as written so formatting
/// never drops it, and reported by the compiler.
pub fn format_config(block: &ConfigBlock, config: &FormatterConfig) -> String {
    let mut out = String::from("config {\n");
    format_entries(&mut out, &block.entries, config, 1);
    out.push('}');
    out
}

pub fn format_database(block: &DatabaseBlock, config: &FormatterConfig) -> String {
    let mut out = format!("database {} {{\n", block.name);
    format_entries(&mut out, &block.entries, config, 1);
    out.push('}');
    out
}

pub fn format_workspace(block: &WorkspaceBlock, config: &FormatterConfig) -> String {
    let indent = config.indent();
    let mut out = String::from("workspace {\n");
    for (index, workspace) in block.workspaces.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&indent);
        out.push_str(&workspace.name);
        out.push_str(" {\n");
        format_entries(&mut out, &workspace.entries, config, 2);
        out.push_str(&indent);
        out.push_str("}\n");
    }
    out.push('}');
    out
}

/// Whether `value` is written after `key = ` rather than `key `.
pub(crate) fn takes_equals(value: &ConfigValue) -> bool {
    !matches!(value, ConfigValue::Ident(_) | ConfigValue::Boolean(_) | ConfigValue::Array(_))
}

/// `entries`, one per line at `indent_level`.
pub(crate) fn format_entries(out: &mut String, entries: &[ConfigEntry], config: &FormatterConfig, indent_level: usize) {
    let indent = config.indent().repeat(indent_level);
    let column = indent_width(config, indent_level);
    let values = entries
        .iter()
        .map(|entry| {
            let prefix = entry.key.len() + if takes_equals(&entry.value) { 3 } else { 1 };
            format_config_value(&entry.value, config, indent_level, column + prefix)
        })
        .collect::<Vec<_>>();
    let aligned = |index: usize| takes_equals(&entries[index].value) && !values[index].contains('\n');

    let mut index = 0;
    while index < entries.len() {
        // A run of one-line `key = value` entries shares the column of `=`.
        let run_end = if aligned(index) {
            (index..entries.len()).find(|&next| !aligned(next)).unwrap_or(entries.len())
        } else {
            index + 1
        };
        let width = entries[index..run_end].iter().map(|entry| entry.key.len()).max().unwrap_or_default();

        for current in index..run_end {
            let multiline = values[current].contains('\n');
            let after_multiline = current > 0 && values[current - 1].contains('\n');
            if current > 0 && (multiline || after_multiline) {
                out.push('\n');
            }
            out.push_str(&indent);
            if takes_equals(&entries[current].value) {
                let width = if aligned(current) { width } else { entries[current].key.len() };
                out.push_str(&format!("{:<width$} = ", entries[current].key));
            } else {
                out.push_str(&entries[current].key);
                out.push(' ');
            }
            out.push_str(&values[current]);
            out.push('\n');
        }
        index = run_end;
    }
}

pub(crate) fn indent_width(config: &FormatterConfig, indent_level: usize) -> usize {
    indent_level * if config.use_tabs { 4 } else { config.indent_width }
}
