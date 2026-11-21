#[test]
fn codegen_generates_entities_enums_defaults_and_relations() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "postgresql"
            database_url = env("DATABASE_URL")
        }

        enum OfficeType {
            admin
            member
        }

        model User {
            id      String      @id @default(uuid())
            email   String @fulltext
            office  OfficeType
            tokens  UserToken[] @relation(fields: [id], references: [userId])
        }

        model UserToken {
            id         String   @id @default(uuid())
            isExpired  Boolean  @default(false)
            userId     String?
            user       User?    @relation(fields: [userId], references: [id])
        }
        "#,
    )
    .expect("schema");

    let models = dinoco_codegen::render_models(&schema);
    let dinoco_mod = dinoco_codegen::render_dinoco_mod(&schema);

    assert!(models.contains("pub enum OfficeType"));
    assert!(models.contains("#[dinoco(value = \"admin\")]\n    #[serde(rename = \"admin\")]\n    Admin,"));
    assert!(models.contains("#[dinoco(value = \"member\")]\n    #[serde(rename = \"member\")]\n    Member,"));
    assert!(models.contains("Admin,"));
    assert!(
        models.contains("#[derive(Debug, Clone, Entity, ::dinoco::serde::Serialize, ::dinoco::serde::Deserialize)]")
    );
    assert!(models.contains("#[serde(crate = \"::dinoco::serde\")]\n#[dinoco(table_name = \"user\")]"));
    assert!(models.contains("pub struct User"));
    assert!(models.contains("#[dinoco(primary_key, auto_generate = uuid)]"));
    assert!(models.contains("#[dinoco(fulltext)]\n    pub email: String"));
    assert!(models.contains("pub tokens: Vec<UserToken>"));
    assert!(models.contains("pub user: Option<Box<User>>"));
    assert!(dinoco_mod.starts_with("#![allow(unused)]\n\n"));
    assert!(dinoco_mod.contains("pub mod models;"));
    assert!(!dinoco_mod.contains("MIGRATIONS"), "generated code must not embed a runtime migration table");
    assert!(!dinoco_mod.contains("pub async fn migrate("), "generated code must not emit a runtime migrate() function");
    assert!(dinoco_mod.contains("pub async fn connect()"));
    assert!(dinoco_mod.contains("PostgresAdapter::direct_with_pool(database_url, 2, 10)"));
    assert!(dinoco_mod.contains("with_read_replicas(read_replicas)"));
    assert!(dinoco_mod.contains("with_logger(false)"));
}

#[test]
fn codegen_routes_connect_to_the_test_ambient_under_cfg_test() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "postgresql"
            database_url = env("DATABASE_URL")
        }

        model User {
            id String @id
        }
        "#,
    )
    .expect("schema");

    let dinoco_mod = dinoco_codegen::render_dinoco_mod(&schema);

    assert!(dinoco_mod.contains(
        "pub async fn connect() -> ::dinoco::anyhow::Result<::dinoco::DinocoClient> {\n    if cfg!(test) {\n        return connect_test().await;\n    }\n\n    connect_database().await\n}"
    ));
    assert!(dinoco_mod.contains(
        "pub async fn connect_test() -> ::dinoco::anyhow::Result<::dinoco::DinocoClient> {\n    ::dinoco::TestAmbient::new()\n        .schema(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/dinoco/schema.dinoco\"))\n        .create()\n        .await\n}"
    ));
    let database = dinoco_mod.split("pub async fn connect_database()").nth(1).expect("connect_database");
    assert!(database.contains("std::env::var(\"DATABASE_URL\")?"));
    assert!(database.contains("PostgresAdapter::direct_with_pool(database_url, 2, 10)"));
    assert!(!database.contains("TestAmbient"), "the real connection never uses the test ambient");
}

#[test]
fn codegen_passes_the_workspace_to_the_test_ambient() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            workspace {
                dev {
                    database     = "sqlite"
                    database_url = env("DEV_DATABASE_URL")
                }

                prod {
                    database     = "postgresql"
                    database_url = env("PROD_DATABASE_URL")
                }
            }
        }

        model User {
            id String @id
        }
        "#,
    )
    .expect("schema")
    .for_workspace("prod")
    .expect("prod workspace");

    let dinoco_mod = dinoco_codegen::render_dinoco_mod_for_workspace(&schema, Some("prod"));

    assert!(dinoco_mod.contains(
        ".schema(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/dinoco/schema.dinoco\"))\n        .workspace(\"prod\")\n        .create()"
    ));
    assert!(dinoco_mod.contains("std::env::var(\"PROD_DATABASE_URL\")?"));
}

#[test]
fn codegen_keeps_model_acronyms_together_in_generated_names() {
    let schema = dinoco_compiler::compile(
        r#"
        model BusinessCNAE {
            id String @id
        }

        model BusinessOffice {
            id String @id
        }
        "#,
    )
    .expect("schema");

    let models = dinoco_codegen::render_models(&schema);

    assert!(models.contains("mod business_cnae;"));
    assert!(models.contains("#[dinoco(table_name = \"business_cnae\")]"));
    assert!(models.contains("mod business_office;"));
    assert!(models.contains("#[dinoco(table_name = \"business_office\")]"));
    assert!(!models.contains("business_c_n_a_e"));
}

#[test]
fn codegen_applies_logger_and_custom_postgres_pool_settings() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "postgresql"
            connection = "direct"
            database_url = env("DATABASE_URL")
            with_logger = true
            min_connection = 4
            max_connection = 24
            read_replicas = [env("DATABASE_REPLICA_1"), env("DATABASE_REPLICA_2")]
        }
        "#,
    )
    .expect("schema");

    let dinoco_mod = dinoco_codegen::render_dinoco_mod(&schema);
    assert!(dinoco_mod.contains("PostgresAdapter::direct_with_pool(database_url, 4, 24)"));
    assert!(dinoco_mod.contains("PostgresAdapter::direct_with_pool(std::env::var(\"DATABASE_REPLICA_1\")?, 4, 24)"));
    assert!(dinoco_mod.contains("PostgresAdapter::direct_with_pool(std::env::var(\"DATABASE_REPLICA_2\")?, 4, 24)"));
    assert!(dinoco_mod.contains("with_read_replicas(read_replicas).with_logger(true)"));
    assert!(dinoco_mod.contains("with_logger(true)"));
}

#[test]
fn codegen_preserves_composite_primary_and_fulltext_capabilities() {
    let schema = dinoco_compiler::compile(
        r#"
        model Article {
            tenantId String
            id       String
            title    String
            body     String?

            @@ids([tenantId, id])
            @@fulltexts([title, body])
            @@table_name("search_articles")
        }
        "#,
    )
    .expect("composite schema");

    let models = dinoco_codegen::render_models(&schema);
    assert!(models.contains("#[dinoco(table_name = \"search_articles\")]"));
    assert!(models.contains("#[dinoco(primary_key)]\n    pub tenantId: String"));
    assert!(models.contains("#[dinoco(primary_key)]\n    pub id: String"));
    assert!(models.contains("#[dinoco(fulltext = \"title,body\")]\n    pub title: String"));
    assert!(models.contains("#[dinoco(fulltext = \"title,body\")]\n    pub body: Option<String>"));
}

#[test]
fn codegen_respects_uuid_snowflake_enum_defaults_and_implicit_relations() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "postgresql"
            database_url = env("DATABASE_URL")
            snowflake_node_id = env("SNOWFLAKE_NODE_ID")
        }

        enum Role {
            USER
            ADMIN
        }

        model User {
            id         String    @id @default(uuid())
            sequence   Integer   @default(snowflake())
            role       Role      @default(USER)
            createdAt  DateTime  @default(now())
            birthday   Date
            metadata   Json
            posts      Post[]
        }

        model Post {
            id     String @id @default(uuid())
            users  User[]
        }
        "#,
    )
    .expect("schema");

    let models = dinoco_codegen::render_models(&schema);

    assert!(models.contains("pub id: ::dinoco::Uuid"));
    assert!(models.contains("pub sequence: ::dinoco::Snowflake"));
    assert!(models.contains(
        "#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ::dinoco::serde::Serialize, ::dinoco::serde::Deserialize, ::dinoco::DinocoEnum)]"
    ));
    assert!(models.contains("#[serde(crate = \"::dinoco::serde\")]"));
    assert!(models.contains("#[dinoco(value = \"USER\")]"));
    assert!(models.contains("#[default]\n    #[dinoco(value = \"USER\")]\n    #[serde(rename = \"USER\")]\n    USER,"));
    assert!(models.contains("pub createdAt: ::dinoco::chrono::DateTime<::dinoco::chrono::Utc>"));
    assert!(models.contains("pub birthday: ::dinoco::chrono::NaiveDate"));
    assert!(models.contains("pub metadata: ::dinoco::serde_json::Value"));
    assert!(models.contains("#[dinoco(enum, default = Role::USER)]"));
    assert!(models.contains("#[dinoco(many_to_many, join_table = \"_post_to_user\""));
    assert!(models.contains("#[dinoco(many_to_many_key, join_table = \"_post_to_user\""));
    assert!(models.contains("pub post_id: Option<::dinoco::Uuid>"));
    assert!(models.contains("pub user_id: Option<::dinoco::Uuid>"));
    assert!(!models.contains("pub struct PostUser"));
    assert!(!models.contains("dinoco_engine"));

    let dinoco_mod = dinoco_codegen::render_dinoco_mod(&schema);
    assert!(dinoco_mod.contains("::dinoco::DinocoClient"));
    assert!(dinoco_mod.contains("::dinoco::anyhow::Result"));
    assert!(!dinoco_mod.contains("dinoco_engine"));
}

#[test]
fn codegen_preserves_uuid_and_snowflake_types_on_relation_keys() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "sqlite"
            database_url = env("DATABASE_URL")
            snowflake_node_id = env("SNOWFLAKE_NODE_ID")
        }

        model Organization {
            id      String   @id @default(uuid())
            members Member[]
        }

        model Member {
            id              String        @id @default(uuid())
            organization_id String?
            organization    Organization? @relation(fields: [organization_id], references: [id])
        }

        model Account {
            id       Integer   @id @default(snowflake())
            sessions Session[]
            systems  System[]
        }

        model Session {
            id         Integer  @id @default(snowflake())
            account_id Integer
            account    Account?  @relation(fields: [account_id], references: [id])
        }

        model System {
            id       Integer   @id @default(snowflake())
            accounts Account[]
        }
        "#,
    )
    .expect("schema");

    let models = dinoco_codegen::render_models(&schema);

    assert!(models.contains("pub organization_id: Option<::dinoco::Uuid>"));
    assert!(models.contains("pub account_id: ::dinoco::Snowflake"));
    assert!(models.contains("pub account: Option<Box<Account>>"));
    assert!(!models.contains("pub struct AccountSystem"));
    assert!(models.contains("pub account_id: Option<::dinoco::Snowflake>"));
    assert!(models.contains("pub system_id: Option<::dinoco::Snowflake>"));
}

#[test]
fn codegen_infers_one_to_many_from_the_owning_relation_side() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "sqlite"
            database_url = env("DATABASE_URL")
        }

        model Device {
            id      String        @id @default(uuid())
            unlocks OrixaUnlock[]
        }

        model OrixaUnlock {
            id        String  @id @default(uuid())
            device_id String?
            device    Device? @relation(fields: [device_id], references: [id])
        }
        "#,
    )
    .expect("schema");

    let device = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "Device").expect("device model"),
        &schema,
    );
    let unlock = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "OrixaUnlock").expect("unlock model"),
        &schema,
    );

    assert!(device.contains("#[dinoco(one_to_many, foreign_key = \"device_id\", references = \"id\")]"));
    assert!(!device.contains("#[dinoco(many_to_many)]"));
    assert!(unlock.contains("#[dinoco(many_to_one, foreign_key = \"device_id\", references = \"id\")]"));
}

#[test]
fn codegen_reverses_explicit_list_relation_keys_for_the_derive() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "sqlite"
            database_url = env("DATABASE_URL")
        }

        model User {
            id     String      @id @default(uuid())
            tokens UserToken[] @relation(fields: [id], references: [user_id])
        }

        model UserToken {
            id      String @id @default(uuid())
            user_id String?
            user    User?  @relation(fields: [user_id], references: [id])
        }
        "#,
    )
    .expect("schema");

    let user = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "User").expect("user model"),
        &schema,
    );

    assert!(user.contains("#[dinoco(one_to_many, foreign_key = \"user_id\", references = \"id\")]"));
}

#[test]
fn codegen_preserves_multiple_named_relations_to_the_same_model() {
    let schema = dinoco_compiler::compile(
        r#"
        model Business {
            id                   Integer           @id @default(snowflake())
            analyses             BusinessAnalyse[] @relation(name: "owned")
            registration_changes BusinessAnalyse[] @relation(name: "changes")
        }

        model BusinessAnalyse {
            id                  Integer   @id @default(snowflake())
            _type               String
            owned_business_id   Integer?
            owned_business      Business? @relation(name: "owned", fields: [owned_business_id], references: [id])
            changes_business_id Integer?
            changes_business    Business? @relation(name: "changes", fields: [changes_business_id], references: [id])
        }

        config {
            database = "sqlite"
            database_url = env("DATABASE_URL")
            snowflake_node_id = env("SNOWFLAKE_NODE_ID")
        }
        "#,
    )
    .expect("named relations to the same model must compile");

    let business = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "Business").expect("business model"),
        &schema,
    );
    let analyse = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "BusinessAnalyse").expect("analysis model"),
        &schema,
    );

    assert!(business.contains(
        "#[dinoco(one_to_many, relation_name = \"owned\", foreign_key = \"owned_business_id\", references = \"id\")]"
    ));
    assert!(business.contains(
        "#[dinoco(one_to_many, relation_name = \"changes\", foreign_key = \"changes_business_id\", references = \"id\")]"
    ));
    assert!(analyse.contains(
        "#[dinoco(many_to_one, relation_name = \"owned\", foreign_key = \"owned_business_id\", references = \"id\")]"
    ));
    assert!(analyse.contains(
        "#[dinoco(many_to_one, relation_name = \"changes\", foreign_key = \"changes_business_id\", references = \"id\")]"
    ));
    assert!(analyse.contains("pub _type: String"));
}

#[test]
fn codegen_generates_copy_only_for_models_whose_fields_are_copy() {
    let schema = dinoco_compiler::compile(
        r#"
        enum BeaconMode {
            steady
            pulse
        }

        model BeaconReading {
            id          Integer    @id
            mode        BeaconMode
            acknowledged Boolean
            sampled_at  DateTime
        }

        model BeaconLabel {
            id    Integer @id
            label String
        }

        model BeaconUuid {
            id String @id @default(uuid())
        }
        "#,
    )
    .expect("copy derive schema");

    let enums_and_modules = dinoco_codegen::render_models_mod(&schema);
    let reading = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "BeaconReading").expect("reading model"),
        &schema,
    );
    let label = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "BeaconLabel").expect("label model"),
        &schema,
    );
    let uuid = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "BeaconUuid").expect("uuid model"),
        &schema,
    );

    assert!(enums_and_modules.contains(
        "#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ::dinoco::serde::Serialize, ::dinoco::serde::Deserialize, ::dinoco::DinocoEnum)]"
    ));
    assert!(
        reading.contains(
            "#[derive(Debug, Clone, Copy, Entity, ::dinoco::serde::Serialize, ::dinoco::serde::Deserialize)]"
        )
    );
    assert!(
        label.contains("#[derive(Debug, Clone, Entity, ::dinoco::serde::Serialize, ::dinoco::serde::Deserialize)]")
    );
    assert!(!label.contains("Debug, Clone, Copy, Entity"));
    assert!(uuid.contains("#[derive(Debug, Clone, Entity, ::dinoco::serde::Serialize, ::dinoco::serde::Deserialize)]"));
    assert!(!uuid.contains("Debug, Clone, Copy, Entity"));
}

#[test]
fn codegen_keeps_named_inverse_relations_bound_to_their_distinct_foreign_keys() {
    let schema = dinoco_compiler::compile(
        r#"
        model GalleryMember {
            id             Integer       @id
            collected     ArtworkLoan[] @relation(name: "collector")
            authenticated ArtworkLoan[] @relation(name: "curator")
        }

        model ArtworkLoan {
            id           Integer        @id
            collector_id Integer?
            collector    GalleryMember? @relation(name: "collector", fields: [collector_id], references: [id])
            curator_id   Integer?
            curator      GalleryMember? @relation(name: "curator", fields: [curator_id], references: [id])
        }
        "#,
    )
    .expect("named inverse relation schema");

    let member = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "GalleryMember").expect("member model"),
        &schema,
    );
    let loan = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "ArtworkLoan").expect("loan model"),
        &schema,
    );

    assert!(member.contains(
        "#[dinoco(one_to_many, relation_name = \"collector\", foreign_key = \"collector_id\", references = \"id\")]"
    ));
    assert!(member.contains(
        "#[dinoco(one_to_many, relation_name = \"curator\", foreign_key = \"curator_id\", references = \"id\")]"
    ));
    assert!(loan.contains(
        "#[dinoco(many_to_one, relation_name = \"collector\", foreign_key = \"collector_id\", references = \"id\")]"
    ));
    assert!(loan.contains(
        "#[dinoco(many_to_one, relation_name = \"curator\", foreign_key = \"curator_id\", references = \"id\")]"
    ));
}

#[test]
fn codegen_qualifies_try_from_error_when_enum_has_error_variant() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "mysql"
            database_url = env("DATABASE_URL")
        }

        enum AudioStatus {
            generated
            building
            error
        }
        "#,
    )
    .expect("schema");

    let models = dinoco_codegen::render_models_mod(&schema);

    assert!(models.contains("Error,"));
    assert!(models.contains("::dinoco::DinocoEnum"));
    assert!(models.contains("#[dinoco(value = \"error\")]"));
    assert!(!models.contains("impl ::core::convert::TryFrom<::dinoco::mysql_async::Value>"));
}

#[test]
fn codegen_marks_optional_enums_as_scalars_and_wraps_optional_defaults() {
    let schema = dinoco_compiler::compile(
        r#"
        enum Status {
            Active
            Disabled
        }

        model Example {
            id Integer @id
            status Status?
            default_status Status? @default(Active)
            required_status Status
            required_default Status @default(Disabled)
        }
        "#,
    )
    .expect("schema");
    let model = schema.models().find(|model| model.name == "Example").expect("model");
    let generated = dinoco_codegen::render_model_file(model, &schema);

    assert!(generated.contains("pub status: Option<Status>"));
    assert!(generated.contains("#[dinoco(enum)]\n    pub status: Option<Status>"));
    assert!(generated.contains(
        "#[dinoco(enum, default = ::core::option::Option::Some(Status::Active))]\n    pub default_status: Option<Status>"
    ));
    assert!(generated.contains("#[dinoco(enum)]\n    pub required_status: Status"));
    assert!(generated.contains("#[dinoco(enum, default = Status::Disabled)]"));
}

#[test]
fn codegen_writes_whole_number_float_defaults_as_float_literals() {
    let schema = dinoco_compiler::compile(
        r#"
        model Rate {
            id       Integer @id
            zero     Float   @default(0)
            negative Float   @default(-2)
            fraction Float   @default(1.5)
            count    Integer @default(0)
        }
        "#,
    )
    .expect("schema");
    let generated = dinoco_codegen::render_model_file(schema.models().next().expect("model"), &schema);

    // `default = 0` on an `f64` field does not compile.
    assert!(generated.contains("#[dinoco(default = 0.0)]\n    pub zero: f64"), "{generated}");
    assert!(generated.contains("#[dinoco(default = -2.0)]\n    pub negative: f64"), "{generated}");
    assert!(generated.contains("#[dinoco(default = 1.5)]\n    pub fraction: f64"), "{generated}");
    assert!(generated.contains("#[dinoco(default = 0)]\n    pub count: i64"), "{generated}");
}

#[test]
fn codegen_boxes_every_singular_relation() {
    let schema = dinoco_compiler::compile(
        r#"
        model Topic {
            id        Integer @id
            parent_id Integer?
            parent    Topic?  @relation(name: "TopicTree", fields: [parent_id], references: [id])
            children  Topic[] @relation(name: "TopicTree")
            audits    TopicAudit[]
        }

        model TopicAudit {
            id       Integer @id
            topic_id Integer
            topic    Topic? @relation(fields: [topic_id], references: [id])
        }
        "#,
    )
    .expect("self relation schema");
    let topic = schema.models().find(|model| model.name == "Topic").expect("topic");
    let audit = schema.models().find(|model| model.name == "TopicAudit").expect("audit");
    let topic = dinoco_codegen::render_model_file(topic, &schema);
    let audit = dinoco_codegen::render_model_file(audit, &schema);

    assert!(topic.contains("pub parent: Option<Box<Topic>>"), "{topic}");
    assert!(topic.contains("pub children: Vec<Topic>"), "{topic}");
    assert!(topic.contains("pub audits: Vec<TopicAudit>"), "{topic}");
    // Outside any cycle too: a model never holds another one by value.
    assert!(audit.contains("pub topic: Option<Box<Topic>>"), "{audit}");
}

#[test]
fn generated_self_relation_model_compiles_with_public_orm_builders_and_serde() {
    let schema = dinoco_compiler::compile(
        r#"
        model Topic {
            id        Integer @id
            parent_id Integer?
            parent    Topic?  @relation(name: "TopicTree", fields: [parent_id], references: [id])
            children  Topic[] @relation(name: "TopicTree")
        }
        "#,
    )
    .expect("self relation schema");
    let topic = schema.models().next().expect("topic");
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("workspace");
    let fixture = tempfile::tempdir().expect("fixture");
    std::fs::create_dir_all(fixture.path().join("src/models")).expect("models directory");
    std::fs::write(
        fixture.path().join("Cargo.toml"),
        format!(
            "[package]\nname = \"dinoco_self_relation_compile\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\ndinoco = {{ path = {:?} }}\n",
            workspace.join("crates/dinoco")
        ),
    )
    .expect("manifest");
    std::fs::write(fixture.path().join("src/models/mod.rs"), dinoco_codegen::render_models_mod(&schema))
        .expect("models module");
    std::fs::write(fixture.path().join("src/models/topic.rs"), dinoco_codegen::render_model_file(topic, &schema))
        .expect("topic model");
    std::fs::write(
        fixture.path().join("src/main.rs"),
        r#"
mod models;

use models::Topic;

fn main() {
    let mut root = Topic::new(1);
    root.children.push(Topic::new(2));
    root.parent = Some(Box::new(Topic::new(3)));
    let json = dinoco::serde_json::to_string(&root).unwrap();
    let _: Topic = dinoco::serde_json::from_str(&json).unwrap();

    let _ = dinoco::find_first::<Topic>().where_(|node| node.parent_id.eq(1)).includes(|node| node.parent());
    let _ = dinoco::find_many::<Topic>().where_complex(|node, logic| logic.or(node.parent_id.null(), node.id.eq(1))).includes(|node| node.children());
    let _ = dinoco::insert_into::<Topic>().values(&root);
    let _ = dinoco::insert_many::<Topic>().values([root.clone()]);
    let _ = dinoco::update::<Topic>().where_(|node| node.id.eq(2)).update(|node| node.parent_id.set(Some(1)));
    let _ = dinoco::update_many::<Topic>().where_(|node| node.parent_id.not_null()).update(|node| node.parent_id.set(None));
    let _ = dinoco::find_and_update::<Topic>().where_(|node| node.id.eq(2)).update(|node| node.parent_id.set(None));
    let _ = dinoco::delete::<Topic>().where_(|node| node.id.eq(2));
    let _ = dinoco::delete_many::<Topic>().where_(|node| node.parent_id.null());
    let _ = dinoco::count::<Topic>().includes(|node| node.children());
}
"#,
    )
    .expect("main source");

    let output = std::process::Command::new("cargo")
        .args(["check", "--quiet", "--offline"])
        .env("CARGO_TARGET_DIR", workspace.join("target"))
        .current_dir(fixture.path())
        .output()
        .expect("cargo check generated self relation");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn codegen_generates_both_sides_of_a_one_to_one_relation() {
    let schema = dinoco_compiler::compile(
        r#"
        model Account {
            id      Integer  @id @default(autoincrement())
            email   String   @unique
            profile Profile?
        }

        model Profile {
            id         String   @id @default(uuid())
            account_id Integer  @unique
            account    Account? @relation(fields: [account_id], references: [id], onDelete: Cascade)
        }
        "#,
    )
    .expect("one-to-one schema");
    let account = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "Account").expect("account model"),
        &schema,
    );
    let profile = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "Profile").expect("profile model"),
        &schema,
    );

    assert!(
        account.contains("#[dinoco(one_to_one, inverse, foreign_key = \"account_id\", references = \"id\")]"),
        "{account}"
    );
    assert!(!account.contains("many_to_one"), "{account}");
    assert!(account.contains("pub profile: Option<Box<Profile>>"), "{account}");
    assert!(profile.contains("#[dinoco(one_to_one, foreign_key = \"account_id\", references = \"id\")]"), "{profile}");
    assert!(profile.contains("pub account: Option<Box<Account>>"), "{profile}");
}

#[test]
fn codegen_binds_named_and_self_one_to_one_inverses_to_their_owner() {
    let schema = dinoco_compiler::compile(
        r#"
        model Step {
            id          Integer @id
            next_id     Integer? @unique
            next        Step?    @relation(name: "Chain", fields: [next_id], references: [id])
            previous    Step?    @relation(name: "Chain")
            reviewer_id Integer? @unique
            reviewer    Reviewer? @relation(name: "Review", fields: [reviewer_id], references: [id])
        }

        model Reviewer {
            id     Integer @id
            step   Step?   @relation(name: "Review")
        }
        "#,
    )
    .expect("named one-to-one schema");
    let step = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "Step").expect("step model"),
        &schema,
    );
    let reviewer = dinoco_codegen::render_model_file(
        schema.models().find(|model| model.name == "Reviewer").expect("reviewer model"),
        &schema,
    );

    assert!(
        step.contains(
            "#[dinoco(one_to_one, relation_name = \"Chain\", foreign_key = \"next_id\", references = \"id\")]"
        )
    );
    assert!(step.contains(
        "#[dinoco(one_to_one, inverse, relation_name = \"Chain\", foreign_key = \"next_id\", references = \"id\")]"
    ));
    assert!(step.contains("pub previous: Option<Box<Step>>"), "{step}");
    assert!(step.contains("pub reviewer: Option<Box<Reviewer>>"), "{step}");
    assert!(reviewer.contains(
        "#[dinoco(one_to_one, inverse, relation_name = \"Review\", foreign_key = \"reviewer_id\", references = \"id\")]"
    ));
    assert!(reviewer.contains("pub step: Option<Box<Step>>"), "{reviewer}");
}

#[test]
fn codegen_boxes_singular_relations_in_and_out_of_cycles_across_models() {
    let schema = dinoco_compiler::compile(
        r#"
        model Warehouse {
            id         Integer    @id
            manager_id Integer?
            manager    Employee?  @relation(fields: [manager_id], references: [id])
            employees  Employee[] @relation(name: "Staff")
            trucks     Truck[]
        }

        model Employee {
            id           Integer     @id
            warehouse_id Integer?
            warehouse    Warehouse?  @relation(name: "Staff", fields: [warehouse_id], references: [id])
            managed      Warehouse[]
        }

        model Truck {
            id           Integer    @id
            warehouse_id Integer
            warehouse    Warehouse? @relation(fields: [warehouse_id], references: [id])
        }
        "#,
    )
    .expect("cyclic many-to-one schema");
    let render = |name: &str| {
        dinoco_codegen::render_model_file(schema.models().find(|model| model.name == name).expect("model"), &schema)
    };
    let warehouse = render("Warehouse");
    let employee = render("Employee");
    let truck = render("Truck");

    assert!(warehouse.contains("pub manager: Option<Box<Employee>>"), "{warehouse}");
    assert!(employee.contains("pub warehouse: Option<Box<Warehouse>>"), "{employee}");
    assert!(truck.contains("pub warehouse: Option<Box<Warehouse>>"), "{truck}");
}

#[test]
fn generated_one_to_one_models_compile_with_includes_and_nested_inserts() {
    let schema = dinoco_compiler::compile(
        r#"
        model Account {
            id      Integer  @id
            profile Profile?
        }

        model Profile {
            id         Integer  @id
            account_id Integer  @unique
            account    Account? @relation(fields: [account_id], references: [id])
        }
        "#,
    )
    .expect("one-to-one schema");
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("workspace");
    let fixture = tempfile::tempdir().expect("fixture");
    std::fs::create_dir_all(fixture.path().join("src/models")).expect("models directory");
    std::fs::write(
        fixture.path().join("Cargo.toml"),
        format!(
            "[package]\nname = \"dinoco_one_to_one_compile\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\ndinoco = {{ path = {:?} }}\n",
            workspace.join("crates/dinoco")
        ),
    )
    .expect("manifest");
    std::fs::write(fixture.path().join("src/models/mod.rs"), dinoco_codegen::render_models_mod(&schema))
        .expect("models module");
    for model in schema.models() {
        std::fs::write(
            fixture.path().join(format!("src/models/{}.rs", model.name.to_lowercase())),
            dinoco_codegen::render_model_file(model, &schema),
        )
        .expect("model file");
    }
    std::fs::write(
        fixture.path().join("src/main.rs"),
        r#"
mod models;

use models::{Account, Profile};

fn main() {
    let mut account = Account::new(1);
    account.profile = Some(Box::new(Profile::new(2, 1)));
    let json = dinoco::serde_json::to_string(&account).unwrap();
    let _: Account = dinoco::serde_json::from_str(&json).unwrap();

    let _ = dinoco::find_many::<Account>().includes(|account| account.profile().includes(|profile| profile.account()));
    let _ = dinoco::find_first::<Profile>().includes(|profile| profile.account().includes(|account| account.profile()));
    let _ = dinoco::insert_into::<Account>().values(&account);
}
"#,
    )
    .expect("main source");

    let output = std::process::Command::new("cargo")
        .args(["check", "--quiet", "--offline"])
        .env("CARGO_TARGET_DIR", workspace.join("target"))
        .current_dir(fixture.path())
        .output()
        .expect("cargo check generated one-to-one models");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn codegen_marks_updated_at_fields_for_the_entity_derive() {
    let schema = dinoco_compiler::compile(
        r#"
        model Article {
            id         String    @id
            created_at DateTime  @default(now())
            updated_at DateTime  @updated_at @default(now())
            edited_at  DateTime? @default(now()) @updated_at
            touched_on Date      @updated_at @default(now())
        }
        "#,
    )
    .expect("schema");
    let model = schema.models().next().expect("model");
    let article = dinoco_codegen::render_model_file(model, &schema);

    assert!(
        article.contains(
            "#[dinoco(default = ::dinoco::chrono::Utc::now())]\n    pub created_at: ::dinoco::chrono::DateTime<::dinoco::chrono::Utc>,"
        ),
        "{article}"
    );
    assert!(
        article.contains(
            "#[dinoco(updated_at, default = ::dinoco::chrono::Utc::now())]\n    pub updated_at: ::dinoco::chrono::DateTime<::dinoco::chrono::Utc>,"
        ),
        "{article}"
    );
    assert!(
        article.contains(
            "#[dinoco(updated_at, default = ::core::option::Option::Some(::dinoco::chrono::Utc::now()))]\n    pub edited_at: Option<::dinoco::chrono::DateTime<::dinoco::chrono::Utc>>,"
        ),
        "{article}"
    );
    assert!(
        article.contains(
            "#[dinoco(updated_at, default = ::dinoco::chrono::Utc::now().date_naive())]\n    pub touched_on: ::dinoco::chrono::NaiveDate,"
        ),
        "{article}"
    );
}

#[test]
fn codegen_declares_the_project_seed_and_transform_modules() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "sqlite"
            database_url = env("DATABASE_URL")
        }

        model Role {
            id String @id
        }
        "#,
    )
    .expect("schema");
    let render = |transform, seed| {
        dinoco_codegen::render_dinoco_mod_for(&schema, None, dinoco_codegen::ProjectModules { transform, seed })
    };

    let plain = render(false, false);
    assert!(!plain.contains("mod seed") && !plain.contains("mod transform"), "{plain}");

    let with_seed = render(false, true);
    assert!(with_seed.contains("\npub mod seed;\n"), "the seed is public, so `dinoco seed` reaches it: {with_seed}");
    assert!(!with_seed.contains("mod transform"), "{with_seed}");

    let both = render(true, true);
    assert!(both.contains("\nmod transform;\n") && both.contains("\npub mod seed;\n"), "{both}");

    // The older entry point still renders without a seed.
    assert_eq!(dinoco_codegen::render_dinoco_mod_with(&schema, None, true), render(true, false));
    assert_eq!(dinoco_codegen::SEED_PATHS, ["dinoco/seed.rs", "dinoco/seed/mod.rs"]);
}

/// `tests/fixtures/payments/models/` is what codegen writes for the fixture
/// schema; `future_sizes` and `stack` compile against it. Regenerate it with
/// `DINOCO_UPDATE_FIXTURES=1 cargo test -p dinoco_tests --test dinoco_codegen_generate_models payments`.
#[test]
fn payments_fixture_models_match_codegen() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/payments");
    let source = std::fs::read_to_string(fixture.join("schema.dinoco")).expect("payments schema");
    let schema = dinoco_compiler::compile(&source).expect("payments schema compiles");

    let mut files = vec![("mod.rs".to_string(), dinoco_codegen::render_models_mod(&schema))];
    for model in schema.models() {
        let mut file = String::new();
        for (index, ch) in model.name.chars().enumerate() {
            if ch.is_ascii_uppercase() && index > 0 {
                file.push('_');
            }
            file.push(ch.to_ascii_lowercase());
        }
        files.push((format!("{file}.rs"), dinoco_codegen::render_model_file(model, &schema)));
    }

    let models = fixture.join("models");
    if std::env::var_os("DINOCO_UPDATE_FIXTURES").is_some() {
        std::fs::create_dir_all(&models).expect("models directory");
        for (file, source) in &files {
            std::fs::write(models.join(file), source).expect("model file");
        }
    }

    for (file, expected) in &files {
        let actual = std::fs::read_to_string(models.join(file)).unwrap_or_default();
        assert!(
            actual == *expected,
            "tests/fixtures/payments/models/{file} is not what codegen writes; regenerate it with \
             DINOCO_UPDATE_FIXTURES=1 cargo test -p dinoco_tests --test dinoco_codegen_generate_models payments"
        );
    }
}

#[test]
fn codegen_marks_watched_models_and_reads_the_replication_url() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "postgresql"
            database_url = env("DATABASE_URL")
            replication_url = env("REPLICATION_DATABASE_URL")
        }

        model Account {
            id     String  @id
            active Boolean

            @@with_watch_changes
        }

        model Bank {
            id String @id
        }
        "#,
    )
    .expect("schema");

    let models = schema.models().map(|model| (model.name.clone(), dinoco_codegen::render_model_file(model, &schema)));
    for (name, source) in models {
        let watched = source.contains("#[dinoco(watch_changes)]");
        assert_eq!(watched, name == "Account", "{name}:\n{source}");
    }

    let dinoco_mod = dinoco_codegen::render_dinoco_mod(&schema);
    assert!(
        dinoco_mod.contains(
            "    Ok(match std::env::var(\"REPLICATION_DATABASE_URL\") {\n        Ok(url) => client.with_replication_url(url),\n        Err(_) => client,\n    })"
        ),
        "{dinoco_mod}"
    );
}

#[test]
fn codegen_leaves_the_client_alone_without_a_replication_url() {
    let schema = dinoco_compiler::compile(
        r#"
        config {
            database = "mysql"
            database_url = env("DATABASE_URL")
        }
        "#,
    )
    .expect("schema");
    let dinoco_mod = dinoco_codegen::render_dinoco_mod(&schema);
    assert!(!dinoco_mod.contains("with_replication_url"), "{dinoco_mod}");
    assert!(dinoco_mod.contains("Ok(client.with_read_replicas(read_replicas).with_logger(false))"));
}
