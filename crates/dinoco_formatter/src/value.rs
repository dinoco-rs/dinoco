use dinoco_compiler::{AttributeArgument, AttributeValue, ConfigValue};

use crate::FormatterConfig;
use crate::config::{format_entries, indent_width, takes_equals};

/// `value` as written in `schema.dinoco`, starting at `column` of a line
/// indented `indent_level` times. Arrays of simple values, and objects of one
/// simple entry, stay on that line when they fit `max_width`.
pub fn format_config_value(
    value: &ConfigValue,
    config: &FormatterConfig,
    indent_level: usize,
    column: usize,
) -> String {
    match value {
        ConfigValue::String(value) => format!("\"{}\"", escape_string(value)),
        ConfigValue::Env(value) => format!("env(\"{}\")", escape_string(value)),
        ConfigValue::Boolean(value) => value.to_string(),
        ConfigValue::Integer(value) => value.to_string(),
        ConfigValue::Ident(value) => value.clone(),
        ConfigValue::Array(values) => format_config_array(values, config, indent_level, column),
        ConfigValue::Object(entries) => format_config_object(entries, config, indent_level, column),
    }
}

fn is_simple(value: &ConfigValue) -> bool {
    !matches!(value, ConfigValue::Array(_) | ConfigValue::Object(_))
}

fn format_config_object(
    entries: &[dinoco_compiler::ConfigEntry],
    config: &FormatterConfig,
    indent_level: usize,
    column: usize,
) -> String {
    if entries.is_empty() {
        return "{}".to_string();
    }
    // `{ file_name = "..." }` reads well on one line; with more entries, one
    // per line does.
    if let [entry] = entries
        && is_simple(&entry.value)
    {
        let inline = entries
            .iter()
            .map(|entry| {
                let separator = if takes_equals(&entry.value) { " = " } else { " " };
                format!("{}{separator}{}", entry.key, format_config_value(&entry.value, config, indent_level, 0))
            })
            .collect::<Vec<_>>()
            .join(", ");
        let inline = format!("{{ {inline} }}");
        if column + inline.len() <= config.max_width {
            return inline;
        }
    }

    let mut out = String::from("{\n");
    format_entries(&mut out, entries, config, indent_level + 1);
    out.push_str(&config.indent().repeat(indent_level));
    out.push('}');
    out
}

pub fn format_attribute_value(value: &AttributeValue) -> String {
    match value {
        AttributeValue::String(value) => format!("\"{}\"", escape_string(value)),
        AttributeValue::Ident(value) => value.clone(),
        AttributeValue::Array(values) => {
            let values = values.iter().map(format_attribute_value).collect::<Vec<_>>();
            format!("[{}]", values.join(", "))
        }
        AttributeValue::Call { name, arguments } => {
            let arguments = arguments.iter().map(format_attribute_argument).collect::<Vec<_>>();
            format!("{name}({})", arguments.join(", "))
        }
    }
}

pub fn format_attribute_argument(argument: &AttributeArgument) -> String {
    match argument {
        AttributeArgument::Named { key, value } => format!("{key}: {}", format_attribute_value(value)),
        AttributeArgument::Value(value) => format_attribute_value(value),
    }
}

fn format_config_array(values: &[ConfigValue], config: &FormatterConfig, indent_level: usize, column: usize) -> String {
    if values.is_empty() {
        return "[]".to_string();
    }
    if values.iter().all(is_simple) {
        let inline = values
            .iter()
            .map(|value| format_config_value(value, config, indent_level, 0))
            .collect::<Vec<_>>()
            .join(", ");
        let inline = format!("[{inline}]");
        if column + inline.len() <= config.max_width {
            return inline;
        }
    }

    let inner_indent = config.indent().repeat(indent_level + 1);
    let inner_column = indent_width(config, indent_level + 1);
    let mut out = String::from("[\n");
    for (index, value) in values.iter().enumerate() {
        out.push_str(&inner_indent);
        out.push_str(&format_config_value(value, config, indent_level + 1, inner_column));
        if index + 1 != values.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str(&config.indent().repeat(indent_level));
    out.push(']');
    out
}

fn escape_string(value: &str) -> String {
    value
        .chars()
        .flat_map(|ch| match ch {
            '"' => "\\\"".chars().collect::<Vec<_>>(),
            '\\' => "\\\\".chars().collect::<Vec<_>>(),
            '\n' => "\\n".chars().collect::<Vec<_>>(),
            '\r' => "\\r".chars().collect::<Vec<_>>(),
            '\t' => "\\t".chars().collect::<Vec<_>>(),
            ch => vec![ch],
        })
        .collect()
}
