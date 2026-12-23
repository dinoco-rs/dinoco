use std::cell::RefCell;
use std::rc::Rc;

use dinoco_codegen::prelude::*;
use dinoco_codegen::{build_schema, render_model_file, render_model_source, render_models_mod, render_models_mod_from};

const SCHEMA: &str = r#"
enum Status { active inactive }

model User {
    id         String   @id
    name       String
    nickname   String?  @default("anon")
    status     Status
    deleted_at DateTime?
    created_at DateTime @default(now())
    role       String   @default("admin")
    posts      Post[]
}

model Post {
    id     String @id
    title  String
    author User?  @relation(fields: [author_id], references: [id])
    author_id String?
}
"#;

fn schema() -> dinoco_compiler::Schema {
    dinoco_compiler::compile(SCHEMA).expect("schema")
}

fn transformed(transformer: &dyn DinocoTransformer) -> Schema {
    let mut generated = build_schema(&schema());
    apply_transformer(&mut generated, transformer);
    generated
}

fn render_model(transformer: &dyn DinocoTransformer, name: &str) -> String {
    let generated = transformed(transformer);
    let model = generated.model(name).expect("model");
    render_model_source(model, &generated.imports_for(model))
}

fn render_mod(transformer: &dyn DinocoTransformer) -> String {
    render_models_mod_from(&transformed(transformer))
}

#[test]
fn no_transform_renders_exactly_what_the_plain_renderers_do() {
    let schema = schema();
    let generated = transformed(&NoTransform);

    assert_eq!(render_models_mod_from(&generated), render_models_mod(&schema));
    for model in schema.models() {
        let built = generated.model(&model.name).expect("model");
        assert_eq!(render_model_source(built, &Default::default()), render_model_file(model, &schema));
    }
    // An empty `Transformer` changes nothing either.
    assert_eq!(render_model(&Transformer::new(), "User"), render_model(&NoTransform, "User"));
}

#[test]
fn the_tree_reads_what_the_schema_declares() {
    let generated = transformed(&NoTransform);

    let user = generated.model("User").expect("user");
    assert_eq!(user.name(), "User");
    assert_eq!(user.table_name(), "user");
    assert_eq!(
        user.fields().map(Field::name).collect::<Vec<_>>(),
        ["id", "name", "nickname", "status", "deleted_at", "created_at", "role"]
    );
    assert_eq!(user.relations().map(Relation::name).collect::<Vec<_>>(), ["posts"]);
    assert!(user.attributes().has_derive("Entity"));
    assert!(user.attributes().has_derive("serde::Serialize"), "derives compare by their last segment");

    let id = user.field("id").expect("id");
    assert!(id.column().is_primary_key());
    assert_eq!(id.column().schema_type(), "String");
    assert_eq!(id.column().kind(), ColumnKind::Scalar);
    assert!(id.ty().is("String"));

    let nickname = user.field("nickname").expect("nickname");
    assert!(nickname.is_nullable() && nickname.ty().is_option());
    assert_eq!(nickname.ty().inner_type().map(ToString::to_string).as_deref(), Some("String"));
    assert_eq!(nickname.column().default(), Some(&ColumnDefault::Str("anon".into())));

    let status = user.field("status").expect("status");
    assert!(status.ty().is_enum());
    assert_eq!(status.column().kind(), ColumnKind::Enum);
    assert_eq!(user.field("created_at").and_then(|field| field.column().default()), Some(&ColumnDefault::Now));

    let posts = user.relation("posts").expect("posts");
    assert_eq!(posts.target(), "Post");
    assert_eq!(posts.kind(), RelationKind::OneToMany);
    assert!(posts.is_list() && posts.ty().is_vec());
    let author = generated.model("Post").and_then(|post| post.relation("author")).expect("author");
    assert_eq!(author.kind(), RelationKind::ManyToOne);
    assert!(!author.is_list());

    let status = generated.enum_("Status").expect("enum");
    assert_eq!(
        status.variants().map(|variant| (variant.name(), variant.value())).collect::<Vec<_>>(),
        [("Active", "active"), ("Inactive", "inactive")]
    );
    assert_eq!(status.variant("inactive").map(Variant::name), Some("Inactive"));
    assert_eq!(status.variant("Inactive").map(Variant::value), Some("inactive"));
}

#[test]
fn attributes_are_built_parsed_and_rendered() {
    assert_eq!(Attribute::derive("Hash").to_string(), "#[derive(Hash)]");
    assert_eq!(Attribute::derives(["Hash", "PartialOrd"]).to_string(), "#[derive(Hash, PartialOrd)]");
    assert_eq!(
        Attribute::new("serde").meta("rename_all", "camelCase").to_string(),
        "#[serde(rename_all = \"camelCase\")]"
    );
    assert_eq!(Attribute::new("serde").flag("skip").to_string(), "#[serde(skip)]");
    assert_eq!(Attribute::new("deprecated").value("use `name`").to_string(), "#[deprecated = \"use `name`\"]");
    assert_eq!(
        Attribute::new("validate")
            .list("length", [Meta::name_value("min", 1), Meta::name_value("max", 64)])
            .to_string(),
        "#[validate(length(min = 1, max = 64))]"
    );
    assert_eq!(
        Attribute::new("dinoco").meta("default", Value::expr("Status::Active")).to_string(),
        "#[dinoco(default = Status::Active)]"
    );
    assert_eq!(Attribute::new("x").meta("on", true).meta("weight", 1.5).to_string(), "#[x(on = true, weight = 1.5)]");

    let parsed = Attribute::parse(r#"#[serde(default, rename = "full_name", with = "ts")]"#).expect("attribute");
    assert!(parsed.is("serde"));
    assert!(parsed.has("default"));
    assert_eq!(parsed.get_value("rename").and_then(Value::as_str), Some("full_name"));
    assert_eq!(parsed.to_string(), r#"#[serde(default, rename = "full_name", with = "ts")]"#);
    let from_quote = Attribute::parse(quote! { #[serde(skip_serializing)] }).expect("quote! attribute");
    assert_eq!(from_quote.to_string(), "#[serde(skip_serializing)]");
    let raw = Attribute::parse("#[cfg_attr(test, derive(Default))]").expect("nested attribute");
    assert_eq!(raw.to_string(), "#[cfg_attr(test, derive(Default))]");
    assert_eq!("#[rustfmt::skip]".parse::<Attribute>().expect("path attribute").path(), "rustfmt::skip");
    assert!(Attribute::parse("serde(skip)").is_err());
    assert!(Attribute::parse("#[serde(skip)").is_err());

    let mut serde = Attribute::new("serde").flag("default").meta("rename", "a").meta("rename", "b");
    serde.set("rename", "c");
    assert_eq!(serde.to_string(), "#[serde(default, rename = \"c\")]", "set replaces every entry of the name");
    assert!(serde.remove("default"));
    assert!(!serde.remove("default"));
    serde.push(Meta::path("skip"));
    serde.push(Meta::path("skip"));
    assert_eq!(serde.to_string(), "#[serde(rename = \"c\", skip)]", "an equal entry is added once");

    let mut attributes = Attributes::new();
    attributes.push(Attribute::new("serde").flag("skip"));
    attributes.push(Attribute::doc("The user.\n\nShown on the profile."));
    attributes.push(Attribute::derive("Debug"));
    attributes.push(Attribute::derives(["::dinoco::serde::Serialize", "Clone"]));
    attributes.push(Attribute::derive("serde::Serialize"));
    attributes.push(Attribute::new("serde").flag("skip"));
    assert_eq!(attributes.derives().collect::<Vec<_>>(), ["Debug", "::dinoco::serde::Serialize", "Clone"]);
    assert_eq!(attributes.all("serde").count(), 1, "an equal attribute is added once");
    assert!(attributes.remove_derive("Serialize"));
    assert!(!attributes.has_derive("serde::Serialize"));
    attributes.get_or_insert("validate").push(Meta::path("nested"));
    assert_eq!(attributes.get("validate").map(ToString::to_string).as_deref(), Some("#[validate(nested)]"));
    assert!(attributes.remove("validate") && !attributes.contains("validate"));
}

#[test]
fn transformer_adds_derives_imports_and_attributes() {
    struct Serde;
    impl DinocoTransformer for Serde {
        fn transform_model(&self, model: &mut Model) {
            model.attrs().push(Attribute::derive("validator::Validate"));
            // Already generated as `::dinoco::serde::Serialize`.
            model.attrs().push(Attribute::derive("serde::Serialize"));
            model.imports().push("use validator::Validate");
            model.imports().push("validator::Validate;");
            model.attrs().push(Attribute::new("serde").meta("rename_all", "camelCase"));
            model.attrs().push(Attribute::doc("A generated model."));
        }

        fn transform_field(&self, _model: &Model, field: &mut Field) {
            if field.name().ends_with("_at") {
                field.attrs().push(Attribute::new("serde").meta("with", "chrono::serde::ts_seconds"));
            }
        }
    }

    let user = render_model(&Serde, "User");

    assert!(user.contains("::dinoco::serde::Deserialize, validator::Validate)]"), "{user}");
    assert_eq!(user.matches("Serialize").count(), 1, "same-named derives must not be duplicated");
    assert_eq!(user.matches("use validator::Validate;").count(), 1, "imports are normalized and deduplicated");
    assert!(user.contains("/// A generated model.\n#[derive("), "doc comments go above the derive: {user}");
    assert!(user.contains("#[serde(rename_all = \"camelCase\")]\npub struct User"), "{user}");
    assert!(
        user.contains(
            "    #[dinoco(default = ::dinoco::chrono::Utc::now())]\n    #[serde(with = \"chrono::serde::ts_seconds\")]\n    pub created_at:"
        ),
        "{user}"
    );
    assert!(!render_model(&Serde, "Post").contains("ts_seconds"));
}

#[test]
fn fields_change_type_nullability_and_serde_presence() {
    let transformer = Transformer::new().on_field(|model, field| {
        if model.name() != "User" {
            return;
        }
        match field.name() {
            // `Option<String>` with a default: the default follows.
            "nickname" => field.set_nullable(false),
            "name" => {
                field.set_nullable(true);
                field.set_optional(true);
            }
            "deleted_at" => field.set_type("crate::Timestamp"),
            "created_at" => field.wrap_type("Box"),
            _ => {}
        }
    });

    let generated = transformed(&transformer);
    let user = generated.model("User").expect("user");
    let nickname = user.field("nickname").expect("nickname");
    assert!(!nickname.is_nullable());
    let default = nickname.attribute("dinoco").and_then(|attribute| attribute.get_value("default"));
    let default = default.map(ToString::to_string).expect("the default stays");
    assert!(!default.contains("Option::Some("), "a non-nullable default is not wrapped: {default}");
    assert!(default.contains("anon"), "{default}");
    let name = user.field("name").expect("name");
    assert!(name.is_nullable() && name.is_optional());
    assert!(user.field("deleted_at").expect("deleted_at").ty().is("Option"));
    assert_eq!(user.field("deleted_at").expect("deleted_at").ty().to_string(), "Option<crate::Timestamp>");
    assert_eq!(
        user.field("created_at").expect("created_at").ty().to_string(),
        "Box<::dinoco::chrono::DateTime<::dinoco::chrono::Utc>>"
    );

    let source = render_model(&transformer, "User");
    assert!(
        source.contains(
            "    #[serde(default, skip_serializing_if = \"::core::option::Option::is_none\")]\n    pub name: Option<String>,"
        ),
        "{source}"
    );
    assert!(source.contains("    pub nickname: String,"), "{source}");
    assert!(source.contains("    pub deleted_at: Option<crate::Timestamp>,"), "{source}");

    // Going back removes what `set_optional(true)` added.
    let reverted = Transformer::new().on_field(|model, field| {
        if model.name() == "User" && field.name() == "name" {
            field.set_optional(true);
            field.set_optional(false);
        }
    });
    assert!(!render_model(&reverted, "User").contains("skip_serializing_if"));
}

#[test]
fn a_nullable_default_is_wrapped_in_some_and_unwrapped_back() {
    let transformer = Transformer::new().on_field(|model, field| {
        if model.name() == "User" && field.name() == "role" {
            field.set_nullable(true);
        }
    });
    let generated = transformed(&transformer);
    let role = generated.model("User").and_then(|user| user.field("role")).expect("role");
    let default =
        role.attribute("dinoco").and_then(|attribute| attribute.get_value("default")).map(ToString::to_string);
    let default = default.expect("a default");
    assert!(default.starts_with("::core::option::Option::Some("), "{default}");

    let back = Transformer::new().on_field(|model, field| {
        if model.name() == "User" && field.name() == "role" {
            field.set_nullable(true);
            field.set_nullable(false);
        }
    });
    let plain = transformed(&NoTransform);
    let round_trip = transformed(&back);
    let attribute = |schema: &Schema| {
        schema.model("User").and_then(|user| user.field("role")).and_then(|field| field.attribute("dinoco")).cloned()
    };
    assert_eq!(attribute(&round_trip), attribute(&plain));
}

#[test]
fn runtime_enums_and_structs_mark_the_field_and_convert_the_default() {
    let transformer = Transformer::new().on_field(|model, field| {
        if model.name() != "User" {
            return;
        }
        match field.name() {
            "role" => field.set_runtime_enum("crate::Role"),
            "nickname" => field.set_runtime_struct("crate::Nickname"),
            _ => {}
        }
    });

    let generated = transformed(&transformer);
    let user = generated.model("User").expect("user");
    let role = user.field("role").expect("role");
    assert!(role.ty().is_enum());
    assert!(role.ty().is("crate::Role"));
    assert_eq!(role.column().schema_type(), "String", "the column keeps its schema type");
    let nickname = user.field("nickname").expect("nickname");
    assert!(nickname.ty().is_runtime_struct());
    assert_eq!(nickname.ty().to_string(), "Option<crate::Nickname>");

    let source = render_model(&transformer, "User");
    assert!(source.contains("enum"), "{source}");
    assert!(
        source.contains("<crate::Role as ::dinoco::DinocoRuntimeEnum>::from_column(\"admin\")"),
        "the string default becomes the variant stored as it: {source}"
    );
    assert!(source.contains("pub role: crate::Role,"), "{source}");
    assert!(source.contains("<crate::Nickname as ::dinoco::DinocoRuntimeStruct>::from_column("), "{source}");
    assert!(
        source.contains("::core::option::Option::Some(<crate::Nickname"),
        "a nullable default is wrapped: {source}"
    );
    assert!(source.contains("pub nickname: Option<crate::Nickname>,"), "{source}");
}

#[test]
fn types_parse_wrap_and_compare() {
    let ty = Type::parse("Option<Vec<crate::Tag>>");
    assert!(ty.is_option());
    assert_eq!(ty.inner_type().map(ToString::to_string).as_deref(), Some("Vec<crate::Tag>"));
    assert_eq!(ty.innermost_type().to_string(), "crate::Tag");
    assert!(ty.innermost_type().is("Tag"), "paths compare by their last segment");
    assert_eq!(Type::option("String").to_string(), "Option<String>");
    assert_eq!(Type::vec(Type::boxed("User")).to_string(), "Vec<Box<User>>");
    assert_eq!(Type::generic("HashMap", ["String", "i64"]).to_string(), "HashMap<String, i64>");
    assert_eq!(Type::reference("str").to_string(), "&str");
    assert!(Type::parse("()").is_unit());
    assert!(Type::parse("i64").is_primitive());
    assert!(!Type::parse("String").is_primitive());

    let mut wrapped = Type::parse("String");
    wrapped.wrap("Option");
    assert_eq!(wrapped.to_string(), "Option<String>");
    assert!(wrapped.unwrap_inner());
    assert!(!wrapped.unwrap_inner());
    assert_eq!(wrapped.to_string(), "String");
    assert_eq!("Box<dyn std::error::Error>".parse::<Type>().expect("type").to_string(), "Box<dyn std::error::Error>");
}

#[test]
fn transformer_adds_inherent_methods_and_trait_impls() {
    let transformer = Transformer::new().on_model(|model| {
        if model.name() != "User" {
            return;
        }

        model
            .impls()
            .inherent()
            .push(Method::new("is_active").returns("bool").body(quote! { self.deleted_at.is_none() }));
        model.impls().inherent().push(
            Method::new("with_name")
                .visibility(Visibility::Crate)
                .receiver(Receiver::Owned)
                .param("name", "String")
                .returns("Self")
                .body("Self { name, ..self }")
                .attr(Attribute::new("must_use"))
                .doc("A copy with another name."),
        );
        model.impls().inherent().push(Method::function("table").returns("&'static str").body("\"user\""));
        model.impls().inherent().push(Method::new("load").asynchronous().receiver(Receiver::RefMut));
        model.imports().push("std::fmt");
        model.impls().push(
            ImplBlock::for_trait("fmt::Display").method(
                Method::new("fmt")
                    .param("formatter", "&mut fmt::Formatter<'_>")
                    .returns("fmt::Result")
                    .body("write!(formatter, \"{}\", self.name)"),
            ),
        );
        model.impls().push(
            ImplBlock::for_trait("TryFrom<&str>")
                .assoc_type("Error", "String")
                .constant("KIND", "&'static str", "\"user\"")
                .raw("// parsed elsewhere"),
        );
    });

    let user = render_model(&transformer, "User");

    assert!(user.contains("use std::fmt;"), "{user}");
    assert!(user.contains("impl User {\n    pub fn is_active(&self) -> bool {"), "{user}");
    assert!(user.contains("self . deleted_at . is_none ()") || user.contains("self.deleted_at.is_none()"), "{user}");
    assert!(
        user.contains(
            "    /// A copy with another name.\n    #[must_use]\n    pub(crate) fn with_name(self, name: String) -> Self {\n        Self { name, ..self }\n    }"
        ),
        "{user}"
    );
    assert!(user.contains("    pub fn table() -> &'static str {\n        \"user\"\n    }"), "{user}");
    assert!(user.contains("    pub async fn load(&mut self) {\n    }"), "{user}");
    assert_eq!(user.matches("impl User {").count(), 1, "methods share one inherent impl block");
    assert!(
        user.contains(
            "impl fmt::Display for User {\n    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {"
        ),
        "trait methods have no visibility: {user}"
    );
    assert!(
        user.contains(
            "impl TryFrom<&str> for User {\n    type Error = String;\n\n    const KIND: &'static str = \"user\";\n\n    // parsed elsewhere\n}"
        ),
        "{user}"
    );
    assert!(!render_model(&transformer, "Post").contains("impl "));

    let generated = transformed(&transformer);
    let mut user = generated.model("User").expect("user").clone();
    assert!(user.impls().implements("fmt::Display"));
    assert!(user.impls().implements("Display"));
    assert_eq!(user.impls().len(), 3);
    let method = user.impls().inherent().method_mut("is_active").expect("method");
    method.name = "active".into();
    assert!(user.impls().inherent().methods().any(|method| method.name == "active"));
    user.impls().retain(ImplBlock::is_inherent);
    assert_eq!(user.impls().len(), 1);
}

#[test]
fn transformer_customizes_enums_variants_and_schema_wide_imports() {
    struct Enums;
    impl DinocoTransformer for Enums {
        fn transform_schema(&self, schema: &mut Schema) {
            schema.imports().push("use strum::Display");
        }

        fn transform_enum(&self, item: &mut Enum) {
            item.attrs().push(Attribute::derive("Hash"));
            item.attrs().push(Attribute::derive("strum::Display"));
            item.imports().push("use std::hash::Hash;");
            item.impls().inherent().push(
                Method::new("is_active").receiver(Receiver::Owned).returns("bool").body("matches!(self, Self::Active)"),
            );
        }

        fn transform_variant(&self, item: &Enum, variant: &mut Variant) {
            if item.name() == "Status" && variant.value() == "inactive" {
                variant.attrs().push(Attribute::new("strum").meta("serialize", "off"));
            }
        }
    }

    let models_mod = render_mod(&Enums);
    assert!(models_mod.starts_with("use std::hash::Hash;\nuse strum::Display;\n\n"), "{models_mod}");
    assert!(models_mod.contains("::dinoco::DinocoEnum, Hash, strum::Display)]"), "{models_mod}");
    assert!(models_mod.contains("    #[strum(serialize = \"off\")]\n    Inactive,"), "{models_mod}");
    assert!(models_mod.contains("impl Status {\n    pub fn is_active(self) -> bool {"), "{models_mod}");

    // Schema imports reach every model file too.
    assert!(render_model(&Enums, "User").contains("use strum::Display;"));
}

#[test]
fn hooks_run_in_the_documented_order_on_snapshots() {
    let log = Rc::new(RefCell::new(Vec::<String>::new()));
    let entry = |log: &Rc<RefCell<Vec<String>>>| {
        let log = Rc::clone(log);
        move |text: String| log.borrow_mut().push(text)
    };

    let (schema_log, enum_log, variant_log, model_log, field_log, relation_log) =
        (entry(&log), entry(&log), entry(&log), entry(&log), entry(&log), entry(&log));
    let second_model_log = entry(&log);
    let transformer = Transformer::new()
        .on_schema(move |schema| schema_log(format!("schema {}", schema.models().count())))
        .on_enum(move |item| enum_log(format!("enum {}", item.name())))
        .on_variant(move |item, variant| variant_log(format!("variant {}.{}", item.name(), variant.name())))
        .on_model(move |model| {
            model.attrs().push(Attribute::new("marked"));
            model_log(format!("model {}", model.name()));
        })
        .on_model(move |model| second_model_log(format!("again {}", model.name())))
        .on_field(move |model, field| {
            if field.name() == "id" {
                // The snapshot already holds what `on_model` added.
                field_log(format!("field {}.{} {}", model.name(), field.name(), model.has_attribute("marked")));
            }
        })
        .on_relation(move |model, relation| relation_log(format!("relation {}.{}", model.name(), relation.name())));

    transformed(&transformer);

    assert_eq!(
        *log.borrow(),
        [
            "schema 2",
            "enum Status",
            "variant Status.Active",
            "variant Status.Inactive",
            "model User",
            "again User",
            "field User.id true",
            "relation User.posts",
            "model Post",
            "again Post",
            "field Post.id true",
            "relation Post.author",
        ]
    );
}

#[test]
fn transformers_can_edit_the_schema_by_name() {
    let transformer = Transformer::new().on_schema(|schema| {
        let user = schema.model_mut("User").expect("user");
        user.remove_attribute("serde");
        user.field_mut("name")
            .expect("name")
            .attrs()
            .push(Attribute::new("validate").meta("length", Value::expr("1..=64")));
        for model in schema.models_mut() {
            model.attrs().push(Attribute::derive("Default"));
        }
        schema.enum_mut("Status").expect("status").variant_mut("active").expect("variant").attrs().remove("default");
        for item in schema.enums_mut() {
            item.attrs().push(Attribute::new("non_exhaustive"));
        }
    });

    let user = render_model(&transformer, "User");
    assert!(!user.contains("#[serde(crate"), "{user}");
    assert!(user.contains("#[validate(length = 1..=64)]\n    pub name: String,"), "{user}");
    assert!(user.contains(", Default)]"), "{user}");
    assert!(render_model(&transformer, "Post").contains(", Default)]"));
    let models_mod = render_mod(&transformer);
    assert!(models_mod.contains("#[non_exhaustive]\npub enum Status"), "{models_mod}");
    assert!(!models_mod.contains("#[default]"), "{models_mod}");
}
