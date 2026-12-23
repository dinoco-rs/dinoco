use std::collections::BTreeSet;
use std::path::Path;

use dinoco_compiler::{AttributeValue, ConfigValue, Model, ModelField, Schema};

pub mod transform;
mod workspace;

pub use quote::quote;
pub use transform::{DinocoTransformer, NoTransform, Transformer, apply_transformer};
pub use workspace::{
    DatabaseModels, TransformModule, Transformers, compile_workspace, generate_workspace, render_dinoco_mod,
    render_workspace, transform_modules,
};

use transform as tf;

/// Everything a `dinoco/transform.rs` needs, in one import.
pub mod prelude {
    pub use crate::quote;
    pub use crate::transform::*;
}

/// The two layouts of the project's seeds, relative to the project root: one
/// file, or a directory whose `mod.rs` runs the others.
pub const SEED_PATHS: [&str; 2] = ["dinoco/seed.rs", "dinoco/seed/mod.rs"];

/// The seed file present in the current directory, if any.
pub fn seed_path() -> Option<&'static str> {
    SEED_PATHS.into_iter().find(|path| Path::new(path).is_file())
}

/// Builds the structured view of the generated code, before any transformer
/// has touched it.
pub fn build_schema(schema: &Schema) -> tf::Schema {
    tf::Schema {
        enums: schema.enums().map(build_enum).collect(),
        models: schema.models().map(|model| build_model(model, schema)).collect(),
        imports: tf::Imports::default(),
    }
}

pub fn render_models(schema: &Schema) -> String {
    let mut out = String::new();
    out.push_str(&render_models_mod(schema));
    for model in schema.models() {
        out.push('\n');
        out.push_str(&render_model_file(model, schema));
    }
    out
}

pub fn render_models_mod(schema: &Schema) -> String {
    render_models_mod_from(&build_schema(schema))
}

/// Renders `dinoco/models/mod.rs` (the enums and the module list) from an
/// already transformed [`tf::Schema`].
pub fn render_models_mod_from(schema: &tf::Schema) -> String {
    let imports = schema
        .imports
        .iter()
        .chain(schema.enums.iter().flat_map(|item| item.imports.iter()))
        .map(tf::normalize_import)
        .collect::<BTreeSet<_>>();

    let mut out = String::new();
    for import in &imports {
        out.push_str(import);
        out.push('\n');
    }
    if !imports.is_empty() {
        out.push('\n');
    }

    for item in &schema.enums {
        item.render(&mut out);
        out.push('\n');
    }

    for model in &schema.models {
        let module = to_snake_case(&model.name);
        out.push_str(&format!("mod {module};\n"));
        out.push_str(&format!("pub use {module}::*;\n"));
    }
    out
}

pub fn render_model_file(model: &Model, schema: &Schema) -> String {
    render_model_source(&build_model(model, schema), &BTreeSet::new())
}

/// Renders one `dinoco/models/<name>.rs` file from a transformed model.
pub fn render_model_source(model: &tf::Model, imports: &BTreeSet<String>) -> String {
    let mut out = String::new();
    out.push_str("#[allow(unused_imports)]\n");
    out.push_str("use super::*;\n");
    out.push_str("use dinoco::Entity;\n");
    for import in imports {
        out.push_str(import);
        out.push('\n');
    }
    out.push('\n');
    model.render(&mut out);
    out
}

fn build_enum(item: &dinoco_compiler::EnumDef) -> tf::Enum {
    let variants = item
        .values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let mut attrs = tf::Attributes::new();
            if index == 0 {
                attrs.push(tf::Attribute::new("default"));
            }
            attrs.push(tf::Attribute::new("dinoco").meta("value", value.as_str()));
            attrs.push(tf::Attribute::new("serde").meta("rename", value.as_str()));
            tf::Variant { name: to_pascal_case(value), value: value.clone(), attrs }
        })
        .collect();

    let mut attrs = tf::Attributes::new();
    attrs.push(tf::Attribute::derives([
        "Debug",
        "Clone",
        "Copy",
        "PartialEq",
        "Eq",
        "Default",
        "::dinoco::serde::Serialize",
        "::dinoco::serde::Deserialize",
        "::dinoco::DinocoEnum",
    ]));
    attrs.push(tf::Attribute::new("serde").meta("crate", "::dinoco::serde"));

    tf::Enum { name: item.name.clone(), attrs, variants, impls: tf::Impls::default(), imports: tf::Imports::default() }
}

fn build_model(model: &Model, schema: &Schema) -> tf::Model {
    let mut derives = vec!["Debug", "Clone"];
    if model_supports_copy(model, schema) {
        derives.push("Copy");
    }
    derives.extend(["Entity", "::dinoco::serde::Serialize", "::dinoco::serde::Deserialize"]);

    let mut fields = Vec::new();
    let mut relations = Vec::new();
    for field in &model.fields {
        let (ty, nullable) = rust_type_parts(model, field, schema);
        let ty = tf::Type::parse(ty);
        if field.is_relation(schema) {
            let (attrs, kind) = field_attributes(model, field, schema, None);
            let ty = if field.ty.list { tf::Type::vec(ty) } else { tf::Type::option(ty) };
            relations.push(tf::Relation {
                name: field.name.clone(),
                target: field.ty.name.clone(),
                kind: kind.unwrap_or(tf::RelationKind::ManyToOne),
                ty,
                attrs,
            });
        } else {
            let column = build_column(model, field, schema);
            let (attrs, _) = field_attributes(model, field, schema, Some(&column));
            let ty = if nullable { tf::Type::option(ty) } else { ty };
            fields.push(tf::Field { name: field.name.clone(), ty, attrs, column });
        }
    }
    for field in many_to_many_virtual_fields(model, schema) {
        let mut attrs = tf::Attributes::new();
        attrs.push(
            tf::Attribute::new("dinoco")
                .flag("many_to_many_key")
                .meta("join_table", field.join_table.as_str())
                .meta("parent_field", field.parent_field.as_str())
                .meta("join_parent_field", field.join_parent_field.as_str())
                .meta("join_child_field", field.join_child_field.as_str()),
        );
        let column = tf::Column {
            name: field.name.clone(),
            schema_type: field.target,
            kind: tf::ColumnKind::ManyToManyKey,
            list: false,
            nullable: true,
            primary_key: false,
            unique: false,
            default: None,
        };
        fields.push(tf::Field { name: field.name, ty: tf::Type::option(tf::Type::parse(field.ty)), attrs, column });
    }

    let table_name = model_table_name(model);
    let mut attrs = tf::Attributes::new();
    attrs.push(tf::Attribute::derives(derives));
    attrs.push(tf::Attribute::new("serde").meta("crate", "::dinoco::serde"));
    attrs.push(tf::Attribute::new("dinoco").meta("table_name", table_name.as_str()));
    if model.watches_changes() {
        attrs.push(tf::Attribute::new("dinoco").flag("watch_changes"));
    }

    tf::Model {
        name: model.name.clone(),
        table_name,
        attrs,
        fields,
        relations,
        impls: tf::Impls::default(),
        imports: tf::Imports::default(),
    }
}

/// What `field` is in the schema, for a scalar or enum field.
fn build_column(model: &Model, field: &ModelField, schema: &Schema) -> tf::Column {
    tf::Column {
        name: field.name.clone(),
        schema_type: field.ty.name.clone(),
        kind: if field.is_enum(schema) { tf::ColumnKind::Enum } else { tf::ColumnKind::Scalar },
        list: field.ty.list,
        nullable: field.ty.optional,
        primary_key: is_primary_key_field(model, field),
        unique: field.attributes.iter().any(|attribute| attribute.name == "unique" && attribute.is_unconditional()),
        default: column_default(field, schema),
    }
}

fn column_default(field: &ModelField, schema: &Schema) -> Option<tf::ColumnDefault> {
    let default = field.attributes.iter().find(|attr| attr.name == "default")?;
    let dinoco_compiler::AttributeArgument::Value(value) = default.arguments.first()? else {
        return None;
    };

    Some(match value {
        AttributeValue::Call { name, .. } => match name.as_str() {
            "uuid" => tf::ColumnDefault::Uuid,
            "snowflake" => tf::ColumnDefault::Snowflake,
            "autoincrement" => tf::ColumnDefault::Autoincrement,
            "now" => tf::ColumnDefault::Now,
            _ => return None,
        },
        AttributeValue::Ident(value) if value == "true" || value == "false" => tf::ColumnDefault::Bool(value == "true"),
        AttributeValue::Ident(value) if field.is_enum(schema) => tf::ColumnDefault::Enum(to_pascal_case(value)),
        AttributeValue::Ident(value) if value.parse::<f64>().is_ok() => tf::ColumnDefault::Number(value.clone()),
        AttributeValue::Ident(value) => tf::ColumnDefault::Expr(value.clone()),
        AttributeValue::String(value) => tf::ColumnDefault::Str(value.clone()),
        _ => return None,
    })
}

pub fn render_schema_snapshot(schema: &Schema) -> String {
    dinoco_formatter_like(schema)
}

pub fn render_many_to_many_join_file(join: &ManyToManyJoin, schema: &Schema) -> String {
    let mut out = String::new();
    out.push_str("#[allow(unused_imports)]\n");
    out.push_str("use super::*;\n");
    out.push_str("use dinoco::Entity;\n\n");
    if many_to_many_join_supports_copy(join, schema) {
        out.push_str(
            "#[derive(Debug, Clone, Copy, Entity, ::dinoco::serde::Serialize, ::dinoco::serde::Deserialize)]\n",
        );
    } else {
        out.push_str("#[derive(Debug, Clone, Entity, ::dinoco::serde::Serialize, ::dinoco::serde::Deserialize)]\n");
    }
    out.push_str("#[serde(crate = \"::dinoco::serde\")]\n");
    out.push_str(&format!("#[dinoco(table_name = \"{}\")]\n", escape_rust_string(&join.table_name)));
    out.push_str(&format!("pub struct {} {{\n", join.rust_name));
    out.push_str("    #[dinoco(primary_key)]\n");
    out.push_str(&format!("    pub {}: {},\n\n", join.left_column, model_primary_rust_type(schema, &join.left_model)));
    out.push_str("    #[dinoco(primary_key)]\n");
    out.push_str(&format!(
        "    pub {}: {},\n\n",
        join.right_column,
        model_primary_rust_type(schema, &join.right_model)
    ));
    out.push_str("}\n");
    out
}

/// Returns the base Rust type and whether it must be wrapped in `Option`.
/// Scalar lists come back already wrapped in `Vec`; relation lists keep the
/// element type (see [`tf::Relation::list`]).
///
/// A singular relation is always `Box<T>` (rendered `Option<Box<T>>`): a model
/// never holds another model by value, so its size stays that of its own
/// columns plus 8 bytes per relation, whether the relation is loaded or not,
/// and every future that keeps the model across an `.await` stays small.
fn rust_type_parts(model: &Model, field: &ModelField, schema: &Schema) -> (String, bool) {
    let relation_default = referenced_relation_default(model, field, schema);
    let base = if has_default_call(field, "uuid") || relation_default == Some("uuid") {
        "::dinoco::Uuid".to_string()
    } else if has_default_call(field, "snowflake") || relation_default == Some("snowflake") {
        "::dinoco::Snowflake".to_string()
    } else {
        match field.ty.name.as_str() {
            "String" => "String".to_string(),
            "DateTime" => "::dinoco::chrono::DateTime<::dinoco::chrono::Utc>".to_string(),
            "Date" => "::dinoco::chrono::NaiveDate".to_string(),
            "Json" => "::dinoco::serde_json::Value".to_string(),
            "Boolean" => "bool".to_string(),
            "Integer" => "i64".to_string(),
            "Float" => "f64".to_string(),
            other => other.to_string(),
        }
    };

    if field.ty.list {
        if field.is_relation(schema) { (base, false) } else { (format!("Vec<{base}>"), false) }
    } else if field.is_relation(schema) {
        // The compiler rejects a singular relation that is not optional.
        (format!("Box<{base}>"), true)
    } else {
        (base, field.ty.optional)
    }
}

fn referenced_relation_default<'a>(model: &'a Model, field: &ModelField, schema: &'a Schema) -> Option<&'a str> {
    for relation_field in &model.fields {
        if !relation_field.is_relation(schema) || relation_field.ty.list {
            continue;
        }
        let Some(relation) = relation_field.attributes.iter().find(|attr| attr.name == "relation") else {
            continue;
        };
        let Some(local_fields) = relation.argument("fields").and_then(array_idents) else {
            continue;
        };
        let Some(references) = relation.argument("references").and_then(array_idents) else {
            continue;
        };

        for (local, reference) in local_fields.iter().zip(references.iter()) {
            if local != &field.name {
                continue;
            }

            let Some(target) = schema.models().find(|candidate| candidate.name == relation_field.ty.name) else {
                continue;
            };
            let Some(referenced) = target.fields.iter().find(|candidate| candidate.name == *reference) else {
                continue;
            };

            if has_default_call(referenced, "uuid") {
                return Some("uuid");
            }
            if has_default_call(referenced, "snowflake") {
                return Some("snowflake");
            }
        }
    }

    None
}

fn model_primary_rust_type(schema: &Schema, model_name: &str) -> String {
    let Some(model) = schema.models().find(|model| model.name == model_name) else {
        return "String".to_string();
    };
    let Some(field) = model.fields.iter().find(|field| is_primary_key_field(model, field)) else {
        return "String".to_string();
    };

    let (base, nullable) = rust_type_parts(model, field, schema);
    if nullable { format!("Option<{base}>") } else { base }
}

fn model_supports_copy(model: &Model, schema: &Schema) -> bool {
    model.fields.iter().all(|field| field_supports_copy(field, schema))
}

fn field_supports_copy(field: &ModelField, schema: &Schema) -> bool {
    if field.ty.list || field.is_relation(schema) {
        return false;
    }

    match field.ty.name.as_str() {
        // `::dinoco::Uuid` is currently an alias for `String`, so UUID-backed
        // fields are cloneable but not copyable as well.
        "String" => false,
        "Json" => false,
        "Boolean" | "Integer" | "Float" | "DateTime" | "Date" => true,
        _ => field.is_enum(schema),
    }
}

fn many_to_many_join_supports_copy(join: &ManyToManyJoin, schema: &Schema) -> bool {
    [&join.left_model, &join.right_model].into_iter().all(|model_name| {
        let Some(model) = schema.models().find(|model| model.name == *model_name) else {
            return false;
        };
        let Some(field) = model.fields.iter().find(|field| is_primary_key_field(model, field)) else {
            return false;
        };

        field_supports_copy(field, schema)
    })
}

fn has_default_call(field: &ModelField, name: &str) -> bool {
    field.attributes.iter().find(|attr| attr.name == "default").and_then(|attr| attr.arguments.first()).is_some_and(
        |argument| {
            matches!(
                argument,
                dinoco_compiler::AttributeArgument::Value(AttributeValue::Call { name: call_name, .. })
                    if call_name == name
            )
        },
    )
}

/// The `#[dinoco(...)]` attribute of a field, and for a relation its kind.
/// `column` is the field's column, for a scalar or enum field.
fn field_attributes(
    model: &Model,
    field: &ModelField,
    schema: &Schema,
    column: Option<&tf::Column>,
) -> (tf::Attributes, Option<tf::RelationKind>) {
    let mut dinoco = tf::Attribute::new("dinoco");
    let mut kind = None;

    if is_primary_key_field(model, field) {
        dinoco.push(tf::Meta::path("primary_key"));
    }

    // The derive cannot discover whether an arbitrary Rust path names an enum.
    // Preserve that schema information explicitly so `Option<MyEnum>` is not
    // mistaken for an optional relation by the generated Entity implementation.
    if field.is_enum(schema) {
        dinoco.push(tf::Meta::path("enum"));
    }

    if field.attributes.iter().any(|attr| attr.name == "updated_at") {
        dinoco.push(tf::Meta::path("updated_at"));
    }

    if field.attributes.iter().any(|attr| attr.name == "fulltext") {
        dinoco.push(tf::Meta::path("fulltext"));
    } else if let Some(fields) = model
        .attributes("fulltexts")
        .filter_map(|attribute| attribute.field_names())
        .find(|fields| fields.contains(&field.name.as_str()))
    {
        dinoco.push(tf::Meta::name_value("fulltext", fields.join(",")));
    }

    if let Some(column) = column {
        match column.default() {
            Some(tf::ColumnDefault::Uuid) => {
                dinoco.push(tf::Meta::name_value("auto_generate", tf::Value::expr("uuid")))
            }
            Some(tf::ColumnDefault::Snowflake) => {
                dinoco.push(tf::Meta::name_value("auto_generate", tf::Value::expr("snowflake")))
            }
            Some(tf::ColumnDefault::Autoincrement) => {
                dinoco.push(tf::Meta::name_value("auto_generate", tf::Value::expr("autoincrement")))
            }
            Some(default) => {
                if let Some(value) = column.default_expression() {
                    let wrap =
                        column.is_nullable() && matches!(default, tf::ColumnDefault::Now | tf::ColumnDefault::Enum(_));
                    let value = if wrap { format!("::core::option::Option::Some({value})") } else { value };
                    dinoco.push(tf::Meta::name_value("default", tf::Value::Expr(value)));
                }
            }
            None => {}
        }
    }

    if field.is_relation(schema) {
        let relation = field.attributes.iter().find(|attr| attr.name == "relation");
        let fields = relation.and_then(|relation| relation.argument("fields")).and_then(first_array_ident);
        let references = relation.and_then(|relation| relation.argument("references")).and_then(first_array_ident);
        let many_to_many = implicit_many_to_many_field(model, field, schema);
        let mut inverse = false;
        let (relation_kind, foreign_key, relation_reference) = if field.ty.list {
            if let (Some(parent_field), Some(child_field)) = (fields, references) {
                (tf::RelationKind::OneToMany, Some(child_field), Some(parent_field))
            } else if let Some((child_field, parent_field)) = inverse_relation_fields(model, field, schema) {
                (tf::RelationKind::OneToMany, Some(child_field), Some(parent_field))
            } else if let Some(many_to_many) = &many_to_many {
                let (child_field, parent_field) = (many_to_many.child_field.clone(), many_to_many.parent_field.clone());
                (tf::RelationKind::ManyToMany, Some(child_field), Some(parent_field))
            } else {
                (tf::RelationKind::ManyToMany, None, None)
            }
        } else if fields.is_none()
            && let Some((foreign_key, references)) = inverse_relation_fields(model, field, schema)
        {
            // The opposite side owns the foreign key: the only singular relation
            // without fields/references the compiler accepts is the non-owning
            // side of a one-to-one.
            inverse = true;
            (tf::RelationKind::OneToOne, Some(foreign_key), Some(references))
        } else if relation_is_unique(model, field, fields.as_deref()) {
            (tf::RelationKind::OneToOne, fields, references)
        } else {
            (tf::RelationKind::ManyToOne, fields, references)
        };

        dinoco.push(tf::Meta::path(match relation_kind {
            tf::RelationKind::OneToOne => "one_to_one",
            tf::RelationKind::ManyToOne => "many_to_one",
            tf::RelationKind::OneToMany => "one_to_many",
            tf::RelationKind::ManyToMany => "many_to_many",
        }));
        if inverse {
            dinoco.push(tf::Meta::path("inverse"));
        }
        kind = Some(relation_kind);
        if let Some(name) = relation.and_then(relation_name) {
            dinoco.push(tf::Meta::name_value("relation_name", name));
        }
        if let Some(many_to_many) = many_to_many {
            dinoco.push(tf::Meta::name_value("join_table", many_to_many.join_table));
            dinoco.push(tf::Meta::name_value("parent_field", many_to_many.parent_field));
            dinoco.push(tf::Meta::name_value("join_parent_field", many_to_many.join_parent_field));
            dinoco.push(tf::Meta::name_value("join_child_field", many_to_many.join_child_field));
        }
        if let (Some(foreign_key), Some(references)) = (foreign_key, relation_reference) {
            dinoco.push(tf::Meta::name_value("foreign_key", foreign_key));
            dinoco.push(tf::Meta::name_value("references", references));
        }
    }

    let mut attrs = tf::Attributes::new();
    if !dinoco.metas().is_empty() {
        attrs.push(dinoco);
    }
    (attrs, kind)
}

fn is_primary_key_field(model: &Model, field: &ModelField) -> bool {
    field.attributes.iter().any(|attribute| attribute.name == "id")
        || model
            .attribute("ids")
            .and_then(|attribute| attribute.field_names())
            .is_some_and(|fields| fields.contains(&field.name.as_str()))
}

fn model_table_name(model: &Model) -> String {
    model
        .attribute("table_name")
        .and_then(|attribute| attribute.arguments.first())
        .and_then(|argument| match argument {
            dinoco_compiler::AttributeArgument::Value(AttributeValue::String(value)) => Some(value.clone()),
            _ => None,
        })
        .unwrap_or_else(|| to_snake_case(&model.name))
}

fn inverse_relation_fields(model: &Model, field: &ModelField, schema: &Schema) -> Option<(String, String)> {
    let target = schema.models().find(|candidate| candidate.name == field.ty.name)?;
    let expected_name = field.attributes.iter().find(|attr| attr.name == "relation").and_then(relation_name);
    let mut candidates = target.fields.iter().filter_map(|candidate| {
        if candidate.ty.list || candidate.ty.name != model.name {
            return None;
        }
        let relation = candidate.attributes.iter().find(|attr| attr.name == "relation")?;
        if relation_name(relation) != expected_name {
            return None;
        }
        let child_field = relation.argument("fields").and_then(first_array_ident)?;
        let parent_field = relation.argument("references").and_then(first_array_ident)?;
        Some((child_field, parent_field))
    });

    let candidate = candidates.next()?;
    candidates.next().is_none().then_some(candidate)
}

fn relation_is_unique(model: &Model, field: &ModelField, foreign_key: Option<&str>) -> bool {
    field.attributes.iter().any(|attr| attr.name == "unique" && attr.is_unconditional())
        || foreign_key.is_some_and(|foreign_key| {
            model.fields.iter().find(|candidate| candidate.name == foreign_key).is_some_and(|candidate| {
                candidate.attributes.iter().any(|attr| attr.name == "unique" && attr.is_unconditional())
            })
        })
}

fn escape_rust_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn first_array_ident(value: &AttributeValue) -> Option<String> {
    let AttributeValue::Array(values) = value else {
        return None;
    };

    values.first().and_then(|value| match value {
        AttributeValue::Ident(value) => Some(value.clone()),
        _ => None,
    })
}

fn array_idents(value: &AttributeValue) -> Option<Vec<String>> {
    let AttributeValue::Array(values) = value else {
        return None;
    };

    values
        .iter()
        .map(|value| match value {
            AttributeValue::Ident(value) | AttributeValue::String(value) => Some(value.clone()),
            _ => None,
        })
        .collect()
}

fn relation_name(attribute: &dinoco_compiler::Attribute) -> Option<String> {
    attribute.argument("name").and_then(string_or_ident).or_else(|| {
        attribute.arguments.iter().find_map(|argument| match argument {
            dinoco_compiler::AttributeArgument::Value(value) => string_or_ident(value),
            _ => None,
        })
    })
}

fn string_or_ident(value: &AttributeValue) -> Option<String> {
    match value {
        AttributeValue::String(value) | AttributeValue::Ident(value) => Some(value.clone()),
        _ => None,
    }
}

fn dinoco_formatter_like(schema: &Schema) -> String {
    let mut out = String::new();
    if let Some(config) = schema.config() {
        out.push_str("config {\n");
        for entry in &config.entries {
            out.push_str("    ");
            out.push_str(&entry.key);
            out.push_str(" = ");
            let value = match &entry.value {
                ConfigValue::String(value) | ConfigValue::Ident(value) => value.clone(),
                ConfigValue::Env(value) => value.clone(),
                ConfigValue::Array(_) | ConfigValue::Object(_) => "[]".to_string(),
                ConfigValue::Boolean(value) => value.to_string(),
                ConfigValue::Integer(value) => value.to_string(),
            };
            out.push_str(&value);
            out.push('\n');
        }
        out.push_str("}\n\n");
    }
    out
}

fn to_pascal_case(value: &str) -> String {
    let mut out = String::new();
    let mut upper = true;
    for ch in value.chars() {
        if ch == '_' || ch == '-' {
            upper = true;
            continue;
        }
        if upper {
            out.extend(ch.to_uppercase());
            upper = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn to_snake_case(value: &str) -> String {
    let mut out = String::new();
    let chars = value.chars().collect::<Vec<_>>();
    for (index, ch) in chars.iter().copied().enumerate() {
        if ch.is_ascii_uppercase() {
            let previous_is_lowercase_or_digit =
                index > 0 && (chars[index - 1].is_ascii_lowercase() || chars[index - 1].is_ascii_digit());
            let starts_word_after_acronym = index > 0
                && chars[index - 1].is_ascii_uppercase()
                && chars.get(index + 1).is_some_and(|next| next.is_ascii_lowercase());
            if previous_is_lowercase_or_digit || starts_word_after_acronym {
                out.push('_');
            }
            out.extend(ch.to_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManyToManyJoin {
    pub rust_name: String,
    pub table_name: String,
    pub left_model: String,
    pub right_model: String,
    pub left_column: String,
    pub right_column: String,
}

#[derive(Debug, Clone)]
struct ManyToManyField {
    join_table: String,
    parent_field: String,
    child_field: String,
    join_parent_field: String,
    join_child_field: String,
}

#[derive(Debug, Clone)]
struct ManyToManyVirtualField {
    name: String,
    ty: String,
    /// The related model.
    target: String,
    join_table: String,
    parent_field: String,
    join_parent_field: String,
    join_child_field: String,
}

fn many_to_many_virtual_fields(model: &Model, schema: &Schema) -> Vec<ManyToManyVirtualField> {
    let mut used = model.fields.iter().map(|field| field.name.clone()).collect::<BTreeSet<_>>();
    let mut fields = Vec::new();

    for relation in &model.fields {
        let Some(metadata) = implicit_many_to_many_field(model, relation, schema) else {
            continue;
        };
        let Some(target) = schema.models().find(|target| target.name == relation.ty.name) else {
            continue;
        };

        let mut name = metadata.join_child_field.clone();
        if !used.insert(name.clone()) {
            name = format!("{}_id", to_snake_case(&relation.name));
            let mut suffix = 2usize;
            while !used.insert(name.clone()) {
                name = format!("{}_id_{suffix}", to_snake_case(&relation.name));
                suffix += 1;
            }
        }

        fields.push(ManyToManyVirtualField {
            name,
            ty: model_primary_rust_type(schema, &target.name),
            target: target.name.clone(),
            join_table: metadata.join_table,
            parent_field: metadata.parent_field,
            join_parent_field: metadata.join_parent_field,
            join_child_field: metadata.join_child_field,
        });
    }

    fields
}

fn implicit_many_to_many_field(model: &Model, field: &ModelField, schema: &Schema) -> Option<ManyToManyField> {
    if !field.ty.list || !field.is_relation(schema) {
        return None;
    }
    let relation = field.attributes.iter().find(|attr| attr.name == "relation");
    if relation.and_then(|attr| attr.argument("fields")).is_some() {
        return None;
    }

    let target = schema.models().find(|target| target.name == field.ty.name)?;
    let relation_label = relation.and_then(relation_name);
    let mut opposites = target.fields.iter().filter(|candidate| {
        (model.name != target.name || candidate.name != field.name)
            && candidate.ty.list
            && candidate.ty.name == model.name
            && candidate.attributes.iter().find(|attr| attr.name == "relation").and_then(relation_name)
                == relation_label
    });
    let opposite = opposites.next()?;
    if opposites.next().is_some() {
        return None;
    }

    let mut names = [model.name.as_str(), target.name.as_str()];
    names.sort();
    let join_table = many_to_many_table_name(schema, names[0], names[1], relation_label.as_deref());
    let (join_parent_field, join_child_field) = if model.name != target.name {
        (many_to_many_column_name(schema, &model.name), many_to_many_column_name(schema, &target.name))
    } else if field.name.as_str() <= opposite.name.as_str() {
        ("a_id".to_string(), "b_id".to_string())
    } else {
        ("b_id".to_string(), "a_id".to_string())
    };

    Some(ManyToManyField {
        join_table,
        parent_field: model.fields.iter().find(|field| is_primary_key_field(model, field))?.name.clone(),
        child_field: target.fields.iter().find(|field| is_primary_key_field(target, field))?.name.clone(),
        join_parent_field,
        join_child_field,
    })
}

/// The join tables of the schema's implicit many-to-many relations, each
/// renderable with [`render_many_to_many_join_file`].
pub fn implicit_many_to_many_joins(schema: &Schema) -> Vec<ManyToManyJoin> {
    let mut seen = BTreeSet::new();
    let mut joins = Vec::new();
    let model_names = schema.models().map(|model| model.name.as_str()).collect::<BTreeSet<_>>();

    for model in schema.models() {
        for field in &model.fields {
            if !field.ty.list {
                continue;
            }
            let Some(target) = schema.models().find(|target| target.name == field.ty.name) else {
                continue;
            };
            if field
                .attributes
                .iter()
                .find(|attr| attr.name == "relation")
                .and_then(|attr| attr.argument("fields"))
                .is_some()
            {
                continue;
            }

            let relation_label = field.attributes.iter().find(|attr| attr.name == "relation").and_then(relation_name);
            let has_opposite = target.fields.iter().any(|candidate| {
                (model.name != target.name || candidate.name != field.name)
                    && candidate.ty.list
                    && candidate.ty.name == model.name
                    && candidate.attributes.iter().find(|attr| attr.name == "relation").and_then(relation_name)
                        == relation_label
            });
            if !has_opposite {
                continue;
            }

            let mut names = [model.name.as_str(), target.name.as_str()];
            names.sort();
            let key = relation_label
                .as_deref()
                .map(|name| format!("{}:{}:{name}", names[0], names[1]))
                .unwrap_or_else(|| format!("{}:{}", names[0], names[1]));
            if !seen.insert(key) {
                continue;
            }

            let table_name = many_to_many_table_name(schema, names[0], names[1], relation_label.as_deref());
            let mut rust_name = format!("{}{}", names[0], names[1]);
            if let Some(label) = relation_label.as_deref() {
                rust_name.push_str(&to_pascal_case(label));
            }
            if model_names.contains(rust_name.as_str()) {
                rust_name.push_str("Relation");
            }

            joins.push(ManyToManyJoin {
                rust_name,
                table_name,
                left_model: names[0].to_string(),
                right_model: names[1].to_string(),
                left_column: if names[0] == names[1] {
                    "a_id".to_string()
                } else {
                    many_to_many_column_name(schema, names[0])
                },
                right_column: if names[0] == names[1] {
                    "b_id".to_string()
                } else {
                    many_to_many_column_name(schema, names[1])
                },
            });
        }
    }

    joins
}

/// Names are cut to the database's identifier limit, matching the join
/// tables `dinoco migrate` creates.
fn many_to_many_table_name(schema: &Schema, left: &str, right: &str, relation_name: Option<&str>) -> String {
    let base = format!("_{}_to_{}", to_snake_case(left), to_snake_case(right));
    let name = relation_name.map(|name| format!("{base}_{}", to_snake_case(name))).unwrap_or(base);
    fit_identifier(schema, name)
}

fn many_to_many_column_name(schema: &Schema, model: &str) -> String {
    fit_identifier(schema, format!("{}_id", to_snake_case(model)))
}

fn fit_identifier(schema: &Schema, name: String) -> String {
    match schema.identifier_limit() {
        Some(limit) => limit.fit(name),
        None => name,
    }
}

