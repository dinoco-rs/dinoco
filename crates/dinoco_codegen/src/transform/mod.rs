//! The code Dinoco generates, as a syntax tree that `dinoco/transform.rs`
//! changes before it is written.
//!
//! Codegen builds a [`Schema`] from `schema.dinoco`: [`Model`]s with their
//! [`Field`]s and [`Relation`]s, and [`Enum`]s with their [`Variant`]s, each
//! carrying [`Attributes`], [`Type`]s, [`Impls`] and [`Imports`]. A
//! [`DinocoTransformer`] edits that tree, and only then is it rendered to Rust.
//!
//! ```ignore
//! use dinoco::codegen::*;
//!
//! pub fn transformer() -> impl DinocoTransformer {
//!     Transformer::new()
//!         .on_model(|model| {
//!             model.attrs().push(Attribute::derive("Hash"));
//!             model.attrs().push(Attribute::new("serde").meta("rename_all", "camelCase"));
//!         })
//!         .on_field(|_model, field| {
//!             if field.name().ends_with("_at") && !field.ty().is_option() {
//!                 field.attrs().push(Attribute::new("serde").meta("with", "chrono::serde::ts_seconds"));
//!             }
//!         })
//! }
//! ```

mod attribute;
mod imp;
mod imports;
mod item;
mod scan;
mod ty;

use std::collections::BTreeSet;

pub use attribute::{Attribute, AttributeArgs, Attributes, Meta, ParseError, Value};
pub use imp::{ImplBlock, ImplItem, Impls, Method, Param, Receiver, Visibility};
pub use imports::{Imports, normalize_import};
pub use item::{Column, ColumnDefault, ColumnKind, Enum, Field, FieldType, Model, Relation, RelationKind, Variant};
pub use ty::{GenericArg, PathSegment, Type, TypePath};

/// Everything codegen is about to write.
#[derive(Debug, Clone, Default)]
pub struct Schema {
    pub(crate) enums: Vec<Enum>,
    pub(crate) models: Vec<Model>,
    pub(crate) imports: Imports,
}

impl Schema {
    pub fn models(&self) -> std::slice::Iter<'_, Model> {
        self.models.iter()
    }

    pub fn models_mut(&mut self) -> std::slice::IterMut<'_, Model> {
        self.models.iter_mut()
    }

    pub fn model(&self, name: &str) -> Option<&Model> {
        self.models.iter().find(|model| model.name == name)
    }

    pub fn model_mut(&mut self, name: &str) -> Option<&mut Model> {
        self.models.iter_mut().find(|model| model.name == name)
    }

    pub fn enums(&self) -> std::slice::Iter<'_, Enum> {
        self.enums.iter()
    }

    pub fn enums_mut(&mut self) -> std::slice::IterMut<'_, Enum> {
        self.enums.iter_mut()
    }

    pub fn enum_(&self, name: &str) -> Option<&Enum> {
        self.enums.iter().find(|item| item.name == name)
    }

    pub fn enum_mut(&mut self, name: &str) -> Option<&mut Enum> {
        self.enums.iter_mut().find(|item| item.name == name)
    }

    /// The `use` statements written into every generated file.
    pub fn imports(&mut self) -> &mut Imports {
        &mut self.imports
    }

    /// The `use` statements of the file of `model`: the schema's and its own,
    /// sorted and once each.
    pub fn imports_for(&self, model: &Model) -> BTreeSet<String> {
        self.imports.iter().chain(model.imports.iter()).map(normalize_import).collect()
    }

    /// Renames models and enums, and every reference to them, to the names
    /// `renames` holds.
    pub(crate) fn rename(&mut self, renames: &std::collections::HashMap<String, String>) {
        self.enums.iter_mut().for_each(|item| item.rename(renames));
        self.models.iter_mut().for_each(|model| model.rename(renames));
    }
}

/// Hooks that change the generated code. Every hook does nothing by default,
/// so implement only the ones you need.
///
/// They run in this order: `transform_schema`; for every enum
/// `transform_enum`, then `transform_variant` for each variant; for every
/// model `transform_model`, then `transform_field` for each field and
/// `transform_relation` for each relation.
pub trait DinocoTransformer {
    fn transform_schema(&self, _schema: &mut Schema) {}

    fn transform_enum(&self, _item: &mut Enum) {}

    /// `item` is a snapshot taken after `transform_enum` ran on it.
    fn transform_variant(&self, _item: &Enum, _variant: &mut Variant) {}

    fn transform_model(&self, _model: &mut Model) {}

    /// `model` is a snapshot taken after `transform_model` ran on it.
    fn transform_field(&self, _model: &Model, _field: &mut Field) {}

    /// `model` is a snapshot taken after `transform_model` ran on it.
    fn transform_relation(&self, _model: &Model, _relation: &mut Relation) {}
}

/// The transformer that changes nothing.
pub struct NoTransform;

impl DinocoTransformer for NoTransform {}

type SchemaHook = Box<dyn Fn(&mut Schema)>;
type EnumHook = Box<dyn Fn(&mut Enum)>;
type VariantHook = Box<dyn Fn(&Enum, &mut Variant)>;
type ModelHook = Box<dyn Fn(&mut Model)>;
type FieldHook = Box<dyn Fn(&Model, &mut Field)>;
type RelationHook = Box<dyn Fn(&Model, &mut Relation)>;

/// A [`DinocoTransformer`] built from closures. Each `on_*` call adds a hook,
/// and hooks of the same kind run in the order they were added.
///
/// ```ignore
/// Transformer::new()
///     .on_enum(|item| item.attrs().push(Attribute::derive("Hash")))
///     .on_field(|model, field| {
///         if model.name() == "User" && field.name() == "password_hash" {
///             field.attrs().push(Attribute::new("serde").flag("skip_serializing"));
///         }
///     })
/// ```
#[derive(Default)]
pub struct Transformer {
    schema: Vec<SchemaHook>,
    enums: Vec<EnumHook>,
    variants: Vec<VariantHook>,
    models: Vec<ModelHook>,
    fields: Vec<FieldHook>,
    relations: Vec<RelationHook>,
}

impl Transformer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs once, with every model and enum.
    pub fn on_schema(mut self, hook: impl Fn(&mut Schema) + 'static) -> Self {
        self.schema.push(Box::new(hook));
        self
    }

    pub fn on_enum(mut self, hook: impl Fn(&mut Enum) + 'static) -> Self {
        self.enums.push(Box::new(hook));
        self
    }

    pub fn on_variant(mut self, hook: impl Fn(&Enum, &mut Variant) + 'static) -> Self {
        self.variants.push(Box::new(hook));
        self
    }

    pub fn on_model(mut self, hook: impl Fn(&mut Model) + 'static) -> Self {
        self.models.push(Box::new(hook));
        self
    }

    pub fn on_field(mut self, hook: impl Fn(&Model, &mut Field) + 'static) -> Self {
        self.fields.push(Box::new(hook));
        self
    }

    pub fn on_relation(mut self, hook: impl Fn(&Model, &mut Relation) + 'static) -> Self {
        self.relations.push(Box::new(hook));
        self
    }
}

impl DinocoTransformer for Transformer {
    fn transform_schema(&self, schema: &mut Schema) {
        self.schema.iter().for_each(|hook| hook(schema));
    }

    fn transform_enum(&self, item: &mut Enum) {
        self.enums.iter().for_each(|hook| hook(item));
    }

    fn transform_variant(&self, item: &Enum, variant: &mut Variant) {
        self.variants.iter().for_each(|hook| hook(item, variant));
    }

    fn transform_model(&self, model: &mut Model) {
        self.models.iter().for_each(|hook| hook(model));
    }

    fn transform_field(&self, model: &Model, field: &mut Field) {
        self.fields.iter().for_each(|hook| hook(model, field));
    }

    fn transform_relation(&self, model: &Model, relation: &mut Relation) {
        self.relations.iter().for_each(|hook| hook(model, relation));
    }
}

/// Runs `transformer` over `schema` in the documented order.
pub fn apply_transformer(schema: &mut Schema, transformer: &dyn DinocoTransformer) {
    transformer.transform_schema(schema);

    for item in &mut schema.enums {
        transformer.transform_enum(item);
        let snapshot = item.clone();
        for variant in &mut item.variants {
            transformer.transform_variant(&snapshot, variant);
        }
    }

    for model in &mut schema.models {
        transformer.transform_model(model);
        let snapshot = model.clone();
        for field in &mut model.fields {
            transformer.transform_field(&snapshot, field);
        }
        for relation in &mut model.relations {
            transformer.transform_relation(&snapshot, relation);
        }
    }
}
