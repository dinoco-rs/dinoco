//! The generated items: models (structs) with their fields and relations,
//! and enums with their variants.

use std::collections::HashMap;
use std::fmt::{self, Display};

use super::attribute::{Attribute, Attributes, Meta, Value};
use super::imp::Impls;
use super::imports::Imports;
use super::scan::escape_str;
use super::ty::{GenericArg, Type};

const SOME: &str = "::core::option::Option::Some(";

/// The attribute methods every item, field and variant shares.
macro_rules! attribute_methods {
    ($($item:ty),* $(,)?) => {
        $(
            impl $item {
                /// The attributes, to change: `attrs().push(Attribute::derive("Hash"))`.
                pub fn attrs(&mut self) -> &mut Attributes {
                    &mut self.attrs
                }

                /// The attributes, to read.
                pub fn attributes(&self) -> &Attributes {
                    &self.attrs
                }

                /// Whether an attribute's path is `path`: `has_attribute("serde")`.
                pub fn has_attribute(&self, path: &str) -> bool {
                    self.attrs.contains(path)
                }

                /// The first attribute whose path is `path`.
                pub fn attribute(&self, path: &str) -> Option<&Attribute> {
                    self.attrs.get(path)
                }

                pub fn attribute_mut(&mut self, path: &str) -> Option<&mut Attribute> {
                    self.attrs.get_mut(path)
                }

                /// Removes every attribute whose path is `path`. Returns
                /// whether there was one.
                pub fn remove_attribute(&mut self, path: &str) -> bool {
                    self.attrs.remove(path)
                }
            }
        )*
    };
}

attribute_methods!(Field, Relation, Variant, Model, Enum);

/// What kind of column a field maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    /// `String`, `Integer`, `Float`, `Boolean`, `DateTime`, `Date` or `Json`.
    Scalar,
    /// A schema `enum`.
    Enum,
    /// The key list Dinoco adds for a many-to-many relation; it has no column
    /// of its own.
    ManyToManyKey,
}

/// A schema `@default(...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnDefault {
    /// `@default("text")`
    Str(String),
    /// `@default(5)`, `@default(2.5)`, as written.
    Number(String),
    /// `@default(true)`
    Bool(bool),
    /// `@default(active)` on an enum field: the Rust variant, `Active`.
    Enum(String),
    /// `@default(now())`
    Now,
    /// `@default(uuid())`
    Uuid,
    /// `@default(snowflake())`
    Snowflake,
    /// `@default(autoincrement())`
    Autoincrement,
    /// Any other value, as written.
    Expr(String),
}

/// What a field is in `schema.dinoco`. It describes the database column and
/// does not change with the generated Rust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub(crate) name: String,
    pub(crate) schema_type: String,
    pub(crate) kind: ColumnKind,
    pub(crate) list: bool,
    pub(crate) nullable: bool,
    pub(crate) primary_key: bool,
    pub(crate) unique: bool,
    pub(crate) default: Option<ColumnDefault>,
}

impl Column {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The type in the schema: `String`, `DateTime`, or the enum's name.
    pub fn schema_type(&self) -> &str {
        &self.schema_type
    }

    pub fn kind(&self) -> ColumnKind {
        self.kind
    }

    /// A scalar list, such as `String[]`.
    pub fn is_list(&self) -> bool {
        self.list
    }

    /// Declared with `?`.
    pub fn is_nullable(&self) -> bool {
        self.nullable
    }

    pub fn is_primary_key(&self) -> bool {
        self.primary_key
    }

    pub fn is_unique(&self) -> bool {
        self.unique
    }

    pub fn default(&self) -> Option<&ColumnDefault> {
        self.default.as_ref()
    }

    /// The Rust expression of the default, for the column's own type and
    /// without the `Some(..)` of a nullable field; `None` without a default,
    /// and for the generated ones (`uuid()`, `snowflake()`, `autoincrement()`).
    pub(crate) fn default_expression(&self) -> Option<String> {
        Some(match self.default.as_ref()? {
            ColumnDefault::Str(value) => format!("::std::string::String::from(\"{}\")", escape_str(value)),
            // A whole number on a `Float` field must be an `f64` literal in Rust.
            ColumnDefault::Number(value)
                if self.schema_type == "Float" && value.trim_start_matches('-').bytes().all(|b| b.is_ascii_digit()) =>
            {
                format!("{value}.0")
            }
            ColumnDefault::Number(value) | ColumnDefault::Expr(value) => value.clone(),
            ColumnDefault::Bool(value) => value.to_string(),
            ColumnDefault::Enum(variant) => format!("{}::{variant}", self.schema_type),
            ColumnDefault::Now if self.schema_type == "Date" => "::dinoco::chrono::Utc::now().date_naive()".to_string(),
            ColumnDefault::Now => "::dinoco::chrono::Utc::now()".to_string(),
            ColumnDefault::Uuid | ColumnDefault::Snowflake | ColumnDefault::Autoincrement => return None,
        })
    }
}

/// A scalar, enum or many-to-many key field of a model.
#[derive(Debug, Clone)]
pub struct Field {
    pub(crate) name: String,
    pub(crate) ty: Type,
    pub(crate) attrs: Attributes,
    pub(crate) column: Column,
}

impl Field {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The field in `schema.dinoco`: its column type, nullability and default.
    pub fn column(&self) -> &Column {
        &self.column
    }

    /// The field's Rust type, with the `Option<..>` of a nullable field.
    pub fn ty(&self) -> FieldType<'_> {
        FieldType { field: self }
    }

    /// The field's Rust type, to edit the syntax tree in place.
    pub fn ty_mut(&mut self) -> &mut Type {
        &mut self.ty
    }

    /// Replaces the field's type. A nullable field stays nullable:
    /// `Option<String>` becomes `Option<ty>`.
    pub fn set_type(&mut self, ty: impl Into<Type>) {
        let ty = ty.into();
        self.ty = if self.is_nullable() { Type::option(ty) } else { ty };
    }

    /// Wraps the field's type: `wrap_type("Vec")` turns `String` into
    /// `Vec<String>`, and `Option<String>` into `Vec<Option<String>>`.
    pub fn wrap_type(&mut self, wrapper: impl AsRef<str>) {
        self.ty.wrap(wrapper);
    }

    /// Takes the field's type out of its outer wrapper (`Option`, `Vec`,
    /// `Box`, ...). Returns whether it had one.
    pub fn unwrap_type(&mut self) -> bool {
        self.ty.unwrap_inner()
    }

    /// Whether the field holds an `Option<..>`.
    pub fn is_nullable(&self) -> bool {
        self.ty.is_option()
    }

    /// Wraps the type in `Option<..>`, or takes it out. The schema default in
    /// `#[dinoco(default = ..)]` follows, wrapped in `Some(..)` or taken out.
    pub fn set_nullable(&mut self, nullable: bool) {
        if nullable == self.is_nullable() {
            return;
        }
        if nullable {
            self.ty.wrap("Option");
        } else {
            self.ty.unwrap_inner();
        }

        for attribute in self.attrs.iter_mut().filter(|attribute| attribute.is("dinoco")) {
            let Some(value) = attribute.get_value("default").cloned() else {
                continue;
            };
            let value = if nullable { wrap_some(&value.to_string()) } else { unwrap_some(&value) };
            attribute.set("default", value);
        }
    }

    /// Whether serde may leave the field out: `#[serde(default)]`.
    pub fn is_optional(&self) -> bool {
        self.attrs.all("serde").any(|attribute| attribute.has("default"))
    }

    /// Lets serde leave the field out: deserializing fills a missing field
    /// with its `Default` (`None` for a nullable field), and serializing
    /// skips a nullable field that is `None`. Adds or removes
    /// `#[serde(default, skip_serializing_if = "::core::option::Option::is_none")]`.
    pub fn set_optional(&mut self, optional: bool) {
        const SKIP: &str = "skip_serializing_if";

        if optional {
            let nullable = self.is_nullable();
            let serde = self.attrs.get_or_insert("serde");
            serde.push(Meta::path("default"));
            if nullable {
                serde.set(SKIP, "::core::option::Option::is_none");
            }
            return;
        }

        for attribute in self.attrs.iter_mut().filter(|attribute| attribute.is("serde")) {
            attribute.remove("default");
            if attribute.get_value(SKIP).and_then(Value::as_str) == Some("::core::option::Option::is_none") {
                attribute.remove(SKIP);
            }
        }
        self.attrs.retain(|attribute| !attribute.is("serde") || !attribute.metas().is_empty());
    }

    /// Makes a `String` field hold `ty`, an enum deriving
    /// `dinoco::DinocoRuntimeEnum`, while the column stays a string.
    ///
    /// Marks the field `#[dinoco(enum)]`, so `Option<ty>` is not taken for a
    /// relation, and turns a string `@default("...")` into the variant
    /// stored as that string.
    pub fn set_runtime_enum(&mut self, ty: impl Into<Type>) {
        let ty = ty.into();
        let default = match self.column.default() {
            Some(ColumnDefault::Str(value)) => Some(format!(
                "<{ty} as ::dinoco::DinocoRuntimeEnum>::from_column(\"{}\").expect(\"the @default of a runtime enum \
                 field must be a value of `{}`\")",
                escape_str(value),
                escape_str(&ty.to_string())
            )),
            _ => None,
        };
        self.mark_runtime_type("enum", default);
        self.set_type(ty);
    }

    /// Makes the field hold `ty`, a struct deriving
    /// `dinoco::DinocoRuntimeStruct`, while the column keeps its schema type:
    /// a newtype such as `crate::Amount` over an `Integer` column, or a serde
    /// struct over a `Json` column.
    ///
    /// Marks the field `#[dinoco(scalar)]`, so `Option<ty>` is not taken for a
    /// relation, and turns the schema `@default(...)` into the struct read
    /// from that value.
    pub fn set_runtime_struct(&mut self, ty: impl Into<Type>) {
        let ty = ty.into();
        let default = self.column.default_expression().map(|value| {
            format!(
                "<{ty} as ::dinoco::DinocoRuntimeStruct>::from_column(::core::convert::Into::into({value})).expect(\"the \
                 @default of a runtime struct field must be a value of `{}`\")",
                escape_str(&ty.to_string())
            )
        });
        self.mark_runtime_type("scalar", default);
        self.set_type(ty);
    }

    fn mark_runtime_type(&mut self, flag: &str, default: Option<String>) {
        let nullable = self.is_nullable();
        let dinoco = self.attrs.get_or_insert("dinoco");
        dinoco.push(Meta::path(flag));
        if let Some(default) = default {
            let default = if nullable { wrap_some(&default) } else { Value::Expr(default) };
            dinoco.set("default", default);
        }
    }
}

fn wrap_some(value: &str) -> Value {
    Value::Expr(format!("{SOME}{value})"))
}

fn unwrap_some(value: &Value) -> Value {
    match value {
        Value::Expr(expr) => match expr.strip_prefix(SOME).and_then(|rest| rest.strip_suffix(')')) {
            Some(inner) => Value::parse(inner),
            None => value.clone(),
        },
        _ => value.clone(),
    }
}

/// A field's type, as [`Field::ty`] returns it: the [`Type`] plus what the
/// schema knows about it.
#[derive(Debug, Clone, Copy)]
pub struct FieldType<'a> {
    field: &'a Field,
}

impl<'a> FieldType<'a> {
    /// The type's syntax tree.
    pub fn as_type(self) -> &'a Type {
        &self.field.ty
    }

    /// Whether the field holds an enum: a schema enum, or a runtime enum set
    /// with [`Field::set_runtime_enum`].
    pub fn is_enum(self) -> bool {
        self.field.attrs.all("dinoco").any(|attribute| attribute.has("enum"))
    }

    /// Whether the field holds a runtime struct set with
    /// [`Field::set_runtime_struct`].
    pub fn is_runtime_struct(self) -> bool {
        self.field.attrs.all("dinoco").any(|attribute| attribute.has("scalar"))
    }

    pub fn is_option(self) -> bool {
        self.field.ty.is_option()
    }

    pub fn is_vec(self) -> bool {
        self.field.ty.is_vec()
    }

    pub fn is_box(self) -> bool {
        self.field.ty.is_box()
    }

    /// See [`Type::is_primitive`].
    pub fn is_primitive(self) -> bool {
        self.field.ty.is_primitive()
    }

    /// See [`Type::is`].
    pub fn is(self, path: &str) -> bool {
        self.field.ty.is(path)
    }

    /// See [`Type::name`].
    pub fn name(self) -> Option<&'a str> {
        self.field.ty.name()
    }

    /// See [`Type::inner_type`]: `String` for an `Option<String>` field.
    pub fn inner_type(self) -> Option<&'a Type> {
        self.field.ty.inner_type()
    }

    /// See [`Type::innermost_type`].
    pub fn innermost_type(self) -> &'a Type {
        self.field.ty.innermost_type()
    }

    /// See [`Type::generic_args`].
    pub fn generic_args(self) -> &'a [GenericArg] {
        self.field.ty.generic_args()
    }
}

impl Display for FieldType<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.field.ty)
    }
}

impl PartialEq<Type> for FieldType<'_> {
    fn eq(&self, other: &Type) -> bool {
        &self.field.ty == other
    }
}

/// How a relation connects two models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationKind {
    OneToOne,
    ManyToOne,
    OneToMany,
    ManyToMany,
}

/// A field that points to another model: `Option<Box<T>>` for a to-one
/// relation, `Vec<T>` for a list.
#[derive(Debug, Clone)]
pub struct Relation {
    pub(crate) name: String,
    pub(crate) target: String,
    pub(crate) kind: RelationKind,
    pub(crate) ty: Type,
    pub(crate) attrs: Attributes,
}

impl Relation {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The schema name of the model the relation points to.
    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn kind(&self) -> RelationKind {
        self.kind
    }

    /// One-to-many and many-to-many relations hold a `Vec<T>`.
    pub fn is_list(&self) -> bool {
        matches!(self.kind, RelationKind::OneToMany | RelationKind::ManyToMany)
    }

    /// The relation's Rust type. Dinoco's `Entity` derive reads relations
    /// from it, so it cannot be changed.
    pub fn ty(&self) -> &Type {
        &self.ty
    }
}

/// One variant of a generated enum.
#[derive(Debug, Clone)]
pub struct Variant {
    pub(crate) name: String,
    pub(crate) value: String,
    pub(crate) attrs: Attributes,
}

impl Variant {
    /// The Rust variant name, in PascalCase.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The value stored in the database.
    pub fn value(&self) -> &str {
        &self.value
    }
}

/// A generated `enum`.
#[derive(Debug, Clone)]
pub struct Enum {
    pub(crate) name: String,
    pub(crate) attrs: Attributes,
    pub(crate) variants: Vec<Variant>,
    pub(crate) impls: Impls,
    pub(crate) imports: Imports,
}

impl Enum {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn variants(&self) -> std::slice::Iter<'_, Variant> {
        self.variants.iter()
    }

    pub fn variants_mut(&mut self) -> std::slice::IterMut<'_, Variant> {
        self.variants.iter_mut()
    }

    /// The variant whose Rust name or stored value is `name`.
    pub fn variant(&self, name: &str) -> Option<&Variant> {
        self.variants.iter().find(|variant| variant.name == name || variant.value == name)
    }

    pub fn variant_mut(&mut self, name: &str) -> Option<&mut Variant> {
        self.variants.iter_mut().find(|variant| variant.name == name || variant.value == name)
    }

    /// The `impl` blocks written after the enum.
    pub fn impls(&mut self) -> &mut Impls {
        &mut self.impls
    }

    /// The `use` statements this enum needs, written into
    /// `dinoco/models/mod.rs`, where the enums live.
    pub fn imports(&mut self) -> &mut Imports {
        &mut self.imports
    }

    pub(crate) fn render(&self, out: &mut String) {
        self.attrs.render("", out);
        out.push_str(&format!("pub enum {} {{\n", self.name));
        for variant in &self.variants {
            variant.attrs.render("    ", out);
            out.push_str(&format!("    {},\n", variant.name));
        }
        out.push_str("}\n");
        self.impls.render(&self.name, out);
    }
}

/// A generated model `struct`.
#[derive(Debug, Clone)]
pub struct Model {
    pub(crate) name: String,
    pub(crate) table_name: String,
    pub(crate) attrs: Attributes,
    pub(crate) fields: Vec<Field>,
    pub(crate) relations: Vec<Relation>,
    pub(crate) impls: Impls,
    pub(crate) imports: Imports,
}

impl Model {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn table_name(&self) -> &str {
        &self.table_name
    }

    /// The scalar, enum and many-to-many key fields, in schema order.
    pub fn fields(&self) -> std::slice::Iter<'_, Field> {
        self.fields.iter()
    }

    pub fn fields_mut(&mut self) -> std::slice::IterMut<'_, Field> {
        self.fields.iter_mut()
    }

    pub fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|field| field.name == name)
    }

    pub fn field_mut(&mut self, name: &str) -> Option<&mut Field> {
        self.fields.iter_mut().find(|field| field.name == name)
    }

    pub fn has_field(&self, name: &str) -> bool {
        self.field(name).is_some()
    }

    /// The fields that point to other models, in schema order.
    pub fn relations(&self) -> std::slice::Iter<'_, Relation> {
        self.relations.iter()
    }

    pub fn relations_mut(&mut self) -> std::slice::IterMut<'_, Relation> {
        self.relations.iter_mut()
    }

    pub fn relation(&self, name: &str) -> Option<&Relation> {
        self.relations.iter().find(|relation| relation.name == name)
    }

    pub fn relation_mut(&mut self, name: &str) -> Option<&mut Relation> {
        self.relations.iter_mut().find(|relation| relation.name == name)
    }

    pub fn has_relation(&self, name: &str) -> bool {
        self.relation(name).is_some()
    }

    /// The `impl` blocks written after the struct.
    pub fn impls(&mut self) -> &mut Impls {
        &mut self.impls
    }

    /// The `use` statements written into this model's file.
    pub fn imports(&mut self) -> &mut Imports {
        &mut self.imports
    }

    pub(crate) fn render(&self, out: &mut String) {
        self.attrs.render("", out);
        out.push_str(&format!("pub struct {} {{\n", self.name));
        // A blank line between members, none after the last.
        let members = self
            .fields
            .iter()
            .map(|field| (&field.attrs, &field.name, &field.ty))
            .chain(self.relations.iter().map(|relation| (&relation.attrs, &relation.name, &relation.ty)));
        for (index, (attrs, name, ty)) in members.enumerate() {
            if index > 0 {
                out.push('\n');
            }
            attrs.render("    ", out);
            out.push_str(&format!("    pub {name}: {ty},\n"));
        }
        out.push_str("}\n");
        self.impls.render(&self.name, out);
    }
}

impl Model {
    /// Gives the model, and every model and enum it names, the names
    /// `renames` holds.
    pub(crate) fn rename(&mut self, renames: &HashMap<String, String>) {
        if let Some(name) = renames.get(&self.name) {
            self.name.clone_from(name);
        }
        for field in &mut self.fields {
            field.ty.rename_paths(renames);
            field.attrs.rename_paths(renames);
        }
        for relation in &mut self.relations {
            if let Some(name) = renames.get(&relation.target) {
                relation.target.clone_from(name);
            }
            relation.ty.rename_paths(renames);
            relation.attrs.rename_paths(renames);
        }
    }
}

impl Enum {
    pub(crate) fn rename(&mut self, renames: &HashMap<String, String>) {
        if let Some(name) = renames.get(&self.name) {
            self.name.clone_from(name);
        }
    }
}
