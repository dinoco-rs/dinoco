use dinoco_tests::TestProject;

#[test]
fn codegen_generates_entities_enums_defaults_and_relations() {
    let schema = dinoco_tests::compile_schema(
        r#"
        database Main {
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
}

#[test]
fn codegen_renders_the_database_module_of_a_single_database() {
    let project = TestProject::new(
        r#"
        database Main {
            database = "postgresql"
            database_url = env("DATABASE_URL")
        }

        model User {
            id String @id
        }
        "#,
    )
    .expect("project");

    let dinoco_mod = dinoco_codegen::render_dinoco_mod(project.project(), None, false).expect("dinoco/mod.rs");

    assert!(dinoco_mod.starts_with("#![allow(unused)]\n\npub mod models;\n"), "{dinoco_mod}");
    assert!(dinoco_mod.contains("\npub use models::*;\n"));
    assert!(!dinoco_mod.contains("MIGRATIONS"), "generated code must not embed a runtime migration table");
    assert!(!dinoco_mod.contains("fn migrate("), "generated code must not emit a runtime migrate() function");
    assert!(!dinoco_mod.contains("mod seed"), "{dinoco_mod}");
    assert!(dinoco_mod.contains("pub enum Database {\n    Main,\n}"), "{dinoco_mod}");
    assert!(dinoco_mod.contains("impl ::dinoco::DatabaseName for Database {"));
    assert!(dinoco_mod.contains("Self::Main => \"Main\","));
    assert!(dinoco_mod.contains(
        "const DATABASE_MAIN: ::dinoco::DatabaseSpec = ::dinoco::DatabaseSpec {\n    name: \"Main\",\n    kind: \"postgresql\",\n    connection: \"direct\",\n    database_url: \"DATABASE_URL\",\n    replication_url: None,\n    read_replicas: &[],\n    fallback: None,\n};"
    ), "{dinoco_mod}");
    assert!(dinoco_mod.contains("const DATABASES: &[::dinoco::DatabaseSpec] = &[DATABASE_MAIN];"), "{dinoco_mod}");

    // Under `cfg(test)`, `connect()` builds the test ambient instead.
    assert!(dinoco_mod.contains(
        "pub fn connect() -> ::dinoco::Connect {\n    if cfg!(test) {\n        return connect_test();\n    }\n    connect_database()\n}"
    ), "{dinoco_mod}");
    assert!(dinoco_mod.contains(
        "pub fn connect_test() -> ::dinoco::Connect {\n    let schema = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/dinoco/schema.dinoco\");\n    let ambient = ::dinoco::TestAmbient::new().schema(schema);\n    connect_database().test_ambient(ambient)\n}"
    ), "{dinoco_mod}");
    let database = dinoco_mod.split("pub fn connect_database()").nth(1).expect("connect_database");
    assert!(database.contains("::dinoco::Connect::new(DATABASES)"));
    assert!(!database.contains("TestAmbient"), "the real connection never uses the test ambient");
}

#[test]
fn codegen_renders_every_database_of_a_workspace() {
    let project = TestProject::new(
        r#"
        database Main {
            database     = "postgresql"
            database_url = env("MAIN_DATABASE_URL")
            fallback MainReplica
        }

        database MainReplica {
            database     = "postgresql"
            database_url = env("MAIN_REPLICA_DATABASE_URL")
        }

        database BillingDb {
            database        = "mysql"
            database_url    = env("BILLING_DATABASE_URL")
            replication_url = env("BILLING_REPLICATION_URL")
            read_replicas   = [{ database_url = env("BILLING_REPLICA_1") }, { database_url = env("BILLING_REPLICA_2") }]
            prefix          = "billing"
        }

        database Dev {
            database     = "sqlite"
            database_url = env("DEV_DATABASE_URL")
        }

        workspace {
            dev { database Dev }
            prod {
                with_multi_database true
                databases [Main, BillingDb]
            }
        }

        model User {
            id String @id
        }
        "#,
    )
    .expect("project");

    let prod = dinoco_codegen::render_dinoco_mod(project.project(), Some("prod"), false).expect("prod");
    assert!(prod.contains("pub enum Database {\n    Main,\n    BillingDb,\n}"), "{prod}");
    assert!(prod.contains("Self::BillingDb => \"BillingDb\","));
    // The fallback is declared before its primary, which points at it.
    let replica = prod.find("const DATABASE_MAIN_REPLICA:").expect("fallback spec");
    let main = prod.find("const DATABASE_MAIN:").expect("main spec");
    assert!(replica < main, "{prod}");
    assert!(prod.contains("    fallback: Some(&DATABASE_MAIN_REPLICA),\n"), "{prod}");
    assert!(prod.contains("    database_url: \"MAIN_REPLICA_DATABASE_URL\",\n"));
    assert!(prod.contains("    kind: \"mysql\",\n"));
    assert!(prod.contains("    replication_url: Some(\"BILLING_REPLICATION_URL\"),\n"));
    assert!(
        prod.contains(
            "    read_replicas: &[\n        \"BILLING_REPLICA_1\",\n        \"BILLING_REPLICA_2\",\n    ],\n"
        ),
        "{prod}"
    );
    assert!(
        prod.contains("const DATABASES: &[::dinoco::DatabaseSpec] = &[DATABASE_MAIN, DATABASE_BILLING_DB];"),
        "{prod}"
    );
    assert!(prod.contains("::dinoco::TestAmbient::new().schema(schema).workspace(\"prod\");"), "{prod}");
    assert!(!prod.contains("DEV_DATABASE_URL"), "a workspace connects only to its databases");

    let dev = dinoco_codegen::render_dinoco_mod(project.project(), Some("dev"), false).expect("dev");
    assert!(dev.contains("pub enum Database {\n    Dev,\n}"), "{dev}");
    assert!(dev.contains("    kind: \"sqlite\",\n"));
    assert!(dev.contains(".workspace(\"dev\")"));
    assert!(!dev.contains("MAIN_DATABASE_URL"));

    let unnamed = dinoco_codegen::render_dinoco_mod(project.project(), None, false).expect_err("needs a workspace");
    assert!(unnamed.to_string().contains("choose one"), "{unnamed}");
}

#[test]
fn codegen_keeps_model_acronyms_together_in_generated_names() {
    let schema = dinoco_tests::compile_schema(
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
fn codegen_writes_the_pgbouncer_connection_into_the_database_spec() {
    let project = TestProject::new(
        r#"
        database Main {
            database = "postgresql"
            connection = "pgbouncer"
            database_url = env("DATABASE_URL")
            read_replicas = [{ database_url = env("DATABASE_REPLICA_1") }]
        }
        "#,
    )
    .expect("project");

    let dinoco_mod = dinoco_codegen::render_dinoco_mod(project.project(), None, false).expect("dinoco/mod.rs");
    assert!(dinoco_mod.contains("    connection: \"pgbouncer\",\n"), "{dinoco_mod}");
    assert!(dinoco_mod.contains("    read_replicas: &[\n        \"DATABASE_REPLICA_1\",\n    ],\n"), "{dinoco_mod}");
    // Pool sizes and the logger are no longer schema settings: the builder
    // `connect()` returns takes them.
    assert!(!dinoco_mod.contains("with_pool"), "{dinoco_mod}");
    assert!(dinoco_mod.contains("`connect().max_connections(20).with_logger(true).await?`"), "{dinoco_mod}");
}

#[test]
fn codegen_preserves_composite_primary_and_fulltext_capabilities() {
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
        r#"
        database Main {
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
}

#[test]
fn codegen_preserves_uuid_and_snowflake_types_on_relation_keys() {
    let schema = dinoco_tests::compile_schema(
        r#"
        database Main {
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
    let schema = dinoco_tests::compile_schema(
        r#"
        database Main {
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
    let schema = dinoco_tests::compile_schema(
        r#"
        database Main {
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
    let schema = dinoco_tests::compile_schema(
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

        database Main {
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
        r#"
        database Main {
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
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
    let schema = dinoco_tests::compile_schema(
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
    let source = |transform: &str| {
        format!(
            r#"
            database Main {{
                database = "sqlite"
                database_url = env("DATABASE_URL")
                {transform}
            }}

            model Role {{
                id String @id
            }}
            "#
        )
    };
    let plain = TestProject::new(&source("")).expect("project");
    let render = |project: &TestProject, seed| {
        dinoco_codegen::render_dinoco_mod(project.project(), None, seed).expect("dinoco/mod.rs")
    };

    let without = render(&plain, false);
    assert!(!without.contains("mod seed") && !without.contains("mod transform"), "{without}");

    let with_seed = render(&plain, true);
    assert!(with_seed.contains("\npub mod seed;\n"), "the seed is public, so `dinoco seed` reaches it: {with_seed}");
    assert!(!with_seed.contains("mod transform"), "{with_seed}");

    let transformed =
        TestProject::new(&source(r#"transform = { file_name = "transforms/main.rs" }"#)).expect("project");
    let both = render(&transformed, true);
    assert!(both.contains("#[path = \"transforms/main.rs\"]\nmod transforms_main;\n"), "{both}");
    assert!(both.contains("the transform of `Main`"), "{both}");
    assert!(both.contains("\npub mod seed;\n"), "{both}");

    let modules = dinoco_codegen::transform_modules(transformed.project(), None).expect("modules");
    assert_eq!(
        modules,
        [dinoco_codegen::TransformModule {
            file: "transforms/main.rs".into(),
            module: "transforms_main".into(),
            databases: vec!["Main".into()],
        }]
    );
    assert_eq!(dinoco_codegen::SEED_PATHS, ["dinoco/seed.rs", "dinoco/seed/mod.rs"]);
}

#[test]
fn codegen_declares_one_module_per_transform_file() {
    let project = TestProject::new(
        r#"
        database Main { database = "sqlite" database_url = env("A") transform = { file_name = "transform.rs" } }
        database Billing { database = "sqlite" database_url = env("B") transform = { file_name = "transform.rs" } }
        database Audit { database = "sqlite" database_url = env("C") transform = { file_name = "models.rs" } }
        workspace { prod { with_multi_database true databases [Main, Billing, Audit] } }
        model Role { id String @id }
        "#,
    )
    .expect("project");

    let modules = dinoco_codegen::transform_modules(project.project(), Some("prod")).expect("modules");
    assert_eq!(modules.len(), 2, "{modules:?}");
    assert_eq!(modules[0].module, "transform");
    assert_eq!(modules[0].databases, ["Main", "Billing"]);
    // `models` is taken by the generated models module.
    assert_eq!(modules[1].module, "models_transform");
}

/// `tests/fixtures/payments/models/` is what codegen writes for the fixture
/// schema; `future_sizes` and `stack` compile against it. Regenerate it with
/// `DINOCO_UPDATE_FIXTURES=1 cargo test -p dinoco_tests --test dinoco_codegen_generate_models payments`.
#[test]
fn payments_fixture_models_match_codegen() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/payments");
    let schema = dinoco_compiler::compile_project(fixture.join("schema.dinoco"))
        .and_then(|project| project.compile_database("Main"))
        .expect("payments schema compiles");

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
    let project = TestProject::new(
        r#"
        database Main {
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
    .expect("project");
    let schema = project.schema().expect("schema");

    let models = schema.models().map(|model| (model.name.clone(), dinoco_codegen::render_model_file(model, &schema)));
    for (name, source) in models {
        let watched = source.contains("#[dinoco(watch_changes)]");
        assert_eq!(watched, name == "Account", "{name}:\n{source}");
    }

    let dinoco_mod = dinoco_codegen::render_dinoco_mod(project.project(), None, false).expect("dinoco/mod.rs");
    assert!(dinoco_mod.contains("    replication_url: Some(\"REPLICATION_DATABASE_URL\"),\n"), "{dinoco_mod}");
}

#[test]
fn codegen_leaves_the_replication_url_out_without_one() {
    let project = TestProject::new(
        r#"
        database Main {
            database = "mysql"
            database_url = env("DATABASE_URL")
        }
        "#,
    )
    .expect("project");
    let dinoco_mod = dinoco_codegen::render_dinoco_mod(project.project(), None, false).expect("dinoco/mod.rs");
    assert!(dinoco_mod.contains("    replication_url: None,\n"), "{dinoco_mod}");
}
