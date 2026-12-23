use std::fs;

use dinoco_compiler::{ConfigValue, DatabaseKind, compile, compile_project, parse};
use dinoco_tests::{TestProject, compile_schema};
use tempfile::tempdir;

#[test]
fn compile_parses_databases_enums_models_and_relations() {
    let schema = compile_schema(
        r#"
        database Main {
            database = "postgresql"
            connection = "direct"
            database_url = env("DATABASE_URL")
            read_replicas = [{ database_url = env("DATABASE_REPLICA_URL") }]
        }

        enum OfficeType {
            admin
            member
        }

        model User {
            id      String      @id @default(uuid())
            office  OfficeType
            tokens  UserToken[] @relation(fields: [id], references: [userId])
        }

        model UserToken {
            id      String  @id @default(uuid())
            userId  String?
            user    User?   @relation(fields: [userId], references: [id])
        }
        "#,
    )
    .expect("schema should compile");

    assert_eq!(schema.models().count(), 2);
    assert_eq!(schema.enums().next().expect("enum").name, "OfficeType");

    // The compiled schema carries its database's settings as `config`.
    let config = schema.config().expect("config");
    assert_eq!(config.name, "Main");
    assert_eq!(config.kind(), Some(DatabaseKind::Postgresql));
    let database_url = config.entries.iter().find(|entry| entry.key == "database_url").expect("database_url");
    assert!(matches!(&database_url.value, ConfigValue::Env(name) if name == "DATABASE_URL"));
}

#[test]
fn compile_project_reads_databases_and_workspaces() {
    let project = TestProject::new(
        r#"
        database Main {
            database = "sqlite"
            database_url = env("MAIN_URL")
        }

        database Billing {
            database = "postgresql"
            connection = "pgbouncer"
            database_url = env("BILLING_URL")
            prefix = "billing"
        }

        workspace {
            dev { database Main }
            prod {
                with_multi_database true
                databases [Main, Billing]
            }
        }

        model User {
            id String @id
        }
        "#,
    )
    .expect("the project compiles");
    let project = project.project();

    assert_eq!(project.databases().map(|database| database.name.as_str()).collect::<Vec<_>>(), ["Main", "Billing"]);
    assert_eq!(project.workspaces().map(|workspace| workspace.name.as_str()).collect::<Vec<_>>(), ["dev", "prod"]);
    assert!(!project.is_multi_database(Some("dev")));
    assert!(project.is_multi_database(Some("prod")));
    let prod = project.workspace_databases(Some("prod")).expect("prod");
    assert_eq!(prod.iter().map(|database| database.name.as_str()).collect::<Vec<_>>(), ["Main", "Billing"]);
    assert_eq!(project.database("Billing").and_then(|database| database.prefix()), Some("billing"));
    assert_eq!(project.database("Billing").map(|database| database.connection()), Some("pgbouncer"));

    let missing = project.workspace_databases(Some("missing")).expect_err("unknown workspace");
    assert!(missing.message.contains("Workspace `missing` is not declared"), "{missing}");
    let unnamed = project.workspace_databases(None).expect_err("a project with workspaces needs one named");
    assert!(unnamed.message.contains("choose one"), "{unnamed}");

    // Each database compiles from its own models folder.
    let billing = project.compile_database("Billing").expect("billing compiles");
    assert_eq!(billing.config().map(|config| config.name.as_str()), Some("Billing"));
    assert_eq!(billing.identifier_limit(), Some(dinoco_compiler::IdentifierLimit::POSTGRES));
    assert_eq!(project.compile_database("Main").expect("main").identifier_limit(), None);
}

#[test]
fn compile_project_rejects_invalid_workspaces() {
    for (source, expected) in [
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               database Other { database = "sqlite" database_url = env("B") }"#,
            "needs a `workspace` block",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               workspace { dev { database Main } dev { database Main } }"#,
            "Workspace `dev` is declared more than once",
        ),
        (r#"database Main { database = "sqlite" database_url = env("A") } workspace {}"#, "declares no workspace"),
        (r#"database Main { database = "sqlite" database_url = env("A") } workspace { dev {} }"#, "names no database"),
        (
            r#"database Main { database = "sqlite" database_url = env("A") } workspace { dev { database Missing } }"#,
            "uses database `Missing`, which is not declared",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               workspace { dev { database = "sqlite" } }"#,
            "A workspace names one of the `database` blocks",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               workspace { dev { database Main database_url = env("B") } }"#,
            "belongs in a `database` block",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               database Billing { database = "sqlite" database_url = env("B") }
               workspace { dev { databases [Main, Billing] } }"#,
            "needs `with_multi_database true`",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               workspace { dev { with_multi_database true database Main } }"#,
            "lists its databases with `databases [...]`",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               workspace { dev { with_multi_database true databases [Main] } }"#,
            "fewer than two databases",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               workspace { dev { database Main } }
               workspace { prod { database Main } }"#,
            "Only one `workspace` block is allowed",
        ),
    ] {
        let error = TestProject::new(source).err().unwrap_or_else(|| panic!("{source} must be rejected"));
        assert!(error.message.contains(expected), "{source}: {error}");
    }
}

#[test]
fn compile_project_rejects_invalid_databases() {
    for (source, expected) in [
        ("", "declares no database"),
        (r#"database Main { database_url = env("A") }"#, "needs `database = \"postgresql\"`"),
        (r#"database Main { database = "oracle" database_url = env("A") }"#, "must be \"postgresql\""),
        (r#"database Main { database = "sqlite" }"#, "needs `database_url = env(\"DATABASE_URL\")`"),
        (r#"database Main { database = "sqlite" database_url = "main.sqlite" }"#, "only accepts `env(\"NAME\")`"),
        (r#"database Main { database = "sqlite" database_url = env("") }"#, "can't be empty"),
        (r#"database Main { database = "sqlite" database_url = env("A") colour = "red" }"#, "Unknown setting `colour`"),
        (
            r#"database Main { database = "sqlite" database_url = env("A") database_url = env("B") }"#,
            "`database_url` is declared more than once",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") connection = "direct" }"#,
            "applies only to PostgreSQL",
        ),
        (
            r#"database Main { database = "postgresql" database_url = env("A") connection = "proxy" }"#,
            "must be \"direct\" or \"pgbouncer\"",
        ),
        (r#"database Main { database = "sqlite" database_url = env("A") prefix = "1x" }"#, "`prefix` in database"),
        (
            r#"database Main { database = "sqlite" database_url = env("A") models_folder = "../outside" }"#,
            "must be a path inside `dinoco/`",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") models_folder = "migrations/main" }"#,
            "can't be inside `dinoco/migrations/`",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") models_folder = "models" }"#,
            "can't be inside `dinoco/models/`",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") models_folder = "absent" }"#,
            "The models_folder `absent` of database `Main` doesn't exist",
        ),
        (
            r#"database Main { database = "postgresql" database_url = env("A") read_replicas = [env("R")] }"#,
            "Every replica in database `Main` is a block",
        ),
        (
            r#"database Main { database = "postgresql" database_url = env("A") read_replicas = [{ database_url = "x" }] }"#,
            "only accepts `env(\"NAME\")`",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") transform = { file_name = "transform.txt" } }"#,
            "must end in `.rs`",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               database main { database = "sqlite" database_url = env("B") }
               workspace { dev { database Main } }"#,
            "would share the folder `migrations/main`",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") }
               database Main { database = "sqlite" database_url = env("B") }"#,
            "Database `Main` is declared more than once",
        ),
    ] {
        let error = TestProject::new(source).err().unwrap_or_else(|| panic!("{source} must be rejected"));
        assert!(error.message.contains(expected), "{source}: {error}");
    }
}

#[test]
fn compile_project_validates_fallbacks() {
    let project = TestProject::new(
        r#"
        database Main {
            database = "postgresql"
            database_url = env("MAIN_URL")
            fallback MainReplica
        }

        database MainReplica {
            database = "postgresql"
            database_url = env("MAIN_REPLICA_URL")
        }

        model User {
            id String @id
        }
        "#,
    )
    .expect("a fallback compiles");
    let project = project.project();
    assert!(project.is_fallback("MainReplica"));
    assert_eq!(project.primary_of("MainReplica").map(|database| database.name.as_str()), Some("Main"));
    // A fallback runs its primary's models and migrations.
    assert_eq!(project.models_database("MainReplica").map(|database| database.name.as_str()), Some("Main"));
    assert_eq!(project.migrations_dir("MainReplica"), project.migrations_dir("Main"));
    assert_eq!(project.compile_database("MainReplica").expect("fallback models").models().count(), 1);
    assert_eq!(project.workspace_databases(None).expect("primaries").len(), 1);

    for (source, expected) in [
        (r#"database Main { database = "sqlite" database_url = env("A") fallback Main }"#, "can't be its own fallback"),
        (
            r#"database Main { database = "sqlite" database_url = env("A") fallback Missing }"#,
            "The fallback `Missing` of database `Main` is not declared",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") fallback = "Other" }"#,
            "names another database",
        ),
        (
            r#"database Main { database = "postgresql" database_url = env("A") fallback Other }
               database Other { database = "mysql" database_url = env("B") }"#,
            "must use the same database",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") fallback Other }
               database Other { database = "sqlite" database_url = env("B") prefix = "other" }"#,
            "uses that database's models and can't declare `prefix`",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") fallback Other }
               database Billing { database = "sqlite" database_url = env("C") fallback Other }
               database Other { database = "sqlite" database_url = env("B") }
               workspace { dev { with_multi_database true databases [Main, Billing] } }"#,
            "can be the fallback of only one database",
        ),
        (
            r#"database Main { database = "sqlite" database_url = env("A") fallback Other }
               database Other { database = "sqlite" database_url = env("B") }
               workspace { dev { database Other } }"#,
            "a fallback runs only when its primary fails",
        ),
    ] {
        let error = TestProject::new(source).err().unwrap_or_else(|| panic!("{source} must be rejected"));
        assert!(error.message.contains(expected), "{source}: {error}");
    }
}

#[test]
fn compile_points_removed_settings_at_what_replaced_them() {
    for (entry, expected) in [
        ("with_logger = true", "pass it when connecting"),
        ("min_connection = 4", "pass it when connecting"),
        ("max_connection = 20", "pass it when connecting"),
        ("imports = [\"models.dinoco\"]", "reads every `.dinoco` file in its models_folder"),
        ("custom_derives = []", "customize generated code from a transform"),
        ("migration_engine = \"manual\"", "migrations are always generated from the models"),
        ("query_mode = \"single_query\"", "removed together with `find_batch(...)`"),
    ] {
        let source = format!(
            "database Main {{\n    database = \"postgresql\"\n    database_url = env(\"A\")\n    {entry}\n}}\n"
        );
        let error = TestProject::new(&source).err().unwrap_or_else(|| panic!("{entry} must be rejected"));
        assert!(error.message.contains(expected), "{entry}: {error}");
        assert_eq!(error.line, 4, "{entry}: {error}");
    }

    let config = TestProject::new("config {\n    database = \"sqlite\"\n    database_url = env(\"A\")\n}\n")
        .err()
        .expect("config was replaced");
    assert!(config.message.contains("`config { ... }` was replaced by `database` blocks"), "{config}");

    let import = project_error(
        "import { User } from \"user.dinoco\"\ndatabase Main { database = \"sqlite\" database_url = env(\"A\") }\n",
    );
    assert!(import.message.contains("Imports were removed"), "{import}");

    let model = project_error(
        "database Main { database = \"sqlite\" database_url = env(\"A\") models_folder = \"entities\" }\n\
         model Stray { id String @id }\n",
    );
    assert!(model.message.contains("Model `Stray` must live in a database's models_folder"), "{model}");
}

/// The error of a project whose `schema.dinoco` is `schema`, with an empty
/// `entities/` folder.
fn project_error(schema: &str) -> dinoco_compiler::CompileError {
    let dir = tempdir().expect("project");
    fs::create_dir_all(dir.path().join("entities")).expect("models folder");
    fs::write(dir.path().join("schema.dinoco"), schema).expect("schema");
    compile_project(dir.path().join("schema.dinoco")).expect_err("the project must be rejected")
}

#[test]
fn compile_rejects_projects_in_text() {
    let error =
        compile("database Main { database = \"sqlite\" database_url = env(\"A\") }\nmodel User { id String @id }")
            .expect_err("databases are read from schema.dinoco");
    assert!(error.message.contains("compile_project"), "{error}");
}

#[test]
fn compile_rejects_literal_database_urls_and_replicas() {
    let database_url = compile_schema(
        r#"
        database Main {
            database = "postgresql"
            database_url = "postgres://localhost"
        }
        "#,
    )
    .err()
    .expect("literal database_url must be rejected");
    assert!(database_url.message.contains("database_url"), "{database_url}");

    let replica = compile_schema(
        r#"
        database Main {
            database = "postgresql"
            database_url = env("DATABASE_URL")
            read_replicas = [{ database_url = "postgres://replica" }]
        }
        "#,
    )
    .err()
    .expect("literal read replica must be rejected");
    assert!(replica.message.contains("read replica"), "{replica}");
}

#[test]
fn compile_accepts_relations_enum_defaults_and_snowflake_config() {
    let schema = compile_schema(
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
            id         Integer  @id @default(autoincrement())
            public_id  Integer  @default(snowflake())
            role       Role     @default(USER)

            profile    Profile?
            posts      Post[]
            friends     User[] @relation(name: "Friendships")
            friended_by User[] @relation(name: "Friendships")
        }

        model Profile {
            id       Integer  @id @default(autoincrement())
            user_id  Integer?
            user     User?    @unique @relation(fields: [user_id], references: [id])
        }

        model Post {
            id        Integer  @id @default(autoincrement())
            author_id Integer?
            author    User?    @relation(fields: [author_id], references: [id])
            tags      Tag[]
        }

        model Tag {
            id     Integer @id @default(autoincrement())
            posts  Post[]
        }
        "#,
    )
    .expect("schema with all relation shapes should compile");

    assert_eq!(schema.models().count(), 4);
    let user = schema.models().find(|model| model.name == "User").expect("user");
    assert!(user.fields.iter().any(|field| field.name == "friends" && field.ty.list && field.ty.name == "User"));
}

#[test]
fn compile_rejects_snowflake_without_env_node_id() {
    let err = compile_schema(
        r#"
        database Main {
            database = "postgresql"
            database_url = env("DATABASE_URL")
        }

        model Item {
            id Integer @id @default(snowflake())
        }
        "#,
    )
    .expect_err("snowflake requires node id env");

    assert!(err.message.contains("snowflake_node_id"), "{err}");
    assert!(err.message.contains("database `Main`"), "{err}");
}

#[test]
fn compile_accepts_explicit_indexes_and_multiple_fulltext_fields() {
    let schema = compile(
        r#"
        model Article {
            id          Integer @id
            slug        String  @index
            publishedAt DateTime @index(map: "idx_article_published")
            title       String  @fulltext
            summary     String? @fulltext
        }
        "#,
    )
    .expect("index attributes should compile");

    let article = schema.models().next().expect("article model");
    assert!(
        article
            .fields
            .iter()
            .find(|field| field.name == "slug")
            .expect("slug")
            .attributes
            .iter()
            .any(|attribute| attribute.name == "index")
    );
    assert_eq!(
        article
            .fields
            .iter()
            .filter(|field| field.attributes.iter().any(|attribute| attribute.name == "fulltext"))
            .count(),
        2
    );
}

#[test]
fn compile_rejects_invalid_index_and_fulltext_declarations() {
    let relation_index = compile(
        r#"
        model User {
            id    Integer @id
            posts Post[]
        }

        model Post {
            id      Integer @id
            user_id Integer
            user    User? @index @relation(fields: [user_id], references: [id])
        }
        "#,
    )
    .expect_err("@index on a relation must be rejected");
    assert!(relation_index.message.contains("indexes must be declared on scalar or enum fields"));

    let non_string = compile(
        r#"
        model Article {
            id    Integer @id
            score Integer @fulltext
        }
        "#,
    )
    .expect_err("@fulltext on a non-String field must be rejected");
    assert!(non_string.message.contains("only supported on String fields"));

    let conflicting = compile(
        r#"
        model Article {
            id    Integer @id
            title String @index @fulltext
        }
        "#,
    )
    .expect_err("@index and @fulltext on one field must be rejected");
    assert!(conflicting.message.contains("cannot combine @index and @fulltext"));
}

#[test]
fn every_model_requires_exactly_one_primary_key_declaration() {
    let missing = compile(
        r#"
        model Account {
            email String
        }
        "#,
    )
    .expect_err("a model without a primary key must fail");
    assert!(missing.message.contains("must declare exactly one primary key"));

    let repeated = compile(
        r#"
        model Account {
            id       String @id
            legacyId String @id
        }
        "#,
    )
    .expect_err("two field primary keys must fail");
    assert!(repeated.message.contains("declares multiple primary keys"));

    let mixed = compile(
        r#"
        model Account {
            tenantId String @id
            id       String

            @@ids([tenantId, id])
        }
        "#,
    )
    .expect_err("@id and @@ids may not be combined");
    assert!(mixed.message.contains("declares multiple primary keys"));

    let composite = compile(
        r#"
        model Account {
            tenantId String
            id       String

            @@ids([tenantId, id])
        }
        "#,
    )
    .expect("one composite primary key is valid");
    let account = composite.models().next().expect("account");
    assert_eq!(account.attribute("ids").and_then(|attribute| attribute.field_names()), Some(vec!["tenantId", "id"]));
}

#[test]
fn compile_supports_composite_unique_index_and_fulltext_declarations() {
    let schema = compile(
        r#"
        model Article {
            tenantId String
            id       String
            title    String
            body     String?
            slug     String
            category String

            @@ids([tenantId, id])
            @@uniques([tenantId, slug])
            @@indexes([tenantId, category])
            @@fulltexts([title, body])
        }
        "#,
    )
    .expect("composite declarations should compile");

    let article = schema.models().next().expect("article");
    assert_eq!(article.attributes("uniques").count(), 1);
    assert_eq!(article.attributes("indexes").count(), 1);
    assert_eq!(
        article.attribute("fulltexts").and_then(|attribute| attribute.field_names()),
        Some(vec!["title", "body"])
    );

    let non_string = compile(
        r#"
        model Article {
            id    String @id
            title String
            score Integer

            @@fulltexts([title, score])
        }
        "#,
    )
    .expect_err("composite full-text fields must all be String");
    assert!(non_string.message.contains("may only contain String fields"));

    let conflicting = compile(
        r#"
        model Article {
            id    String @id
            title String
            body  String

            @@indexes([id, title])
            @@fulltexts([title, body])
        }
        "#,
    )
    .expect_err("standard and full-text indexes may not share a field");
    assert!(conflicting.message.contains("cannot combine @index and @fulltext"));
}

#[test]
fn compile_rejects_model_fields_that_are_reserved_rust_keywords() {
    for keyword in ["type", "match", "self", "async", "gen"] {
        let source = format!(
            r#"
            model KeywordField {{
                id        Integer @id
                {keyword} String
            }}
            "#,
        );
        let error = compile(&source).expect_err("Rust keywords cannot become generated struct fields");

        assert!(error.message.contains(&format!("KeywordField.{keyword}")), "{error}");
        assert!(error.message.contains("reserved Rust keyword"), "{error}");
    }

    compile(
        r#"
        model SafeField {
            id    Integer @id
            _type String
        }
        "#,
    )
    .expect("prefixing a keyword keeps the generated Rust field valid");
}

#[test]
fn models_folder_files_share_one_scope() {
    let dir = tempdir().expect("project");
    fs::create_dir_all(dir.path().join("entities/shared")).expect("folders");
    fs::write(
        dir.path().join("schema.dinoco"),
        "database Main {\n    database = \"sqlite\"\n    database_url = env(\"DATABASE_URL\")\n    models_folder = \"entities\"\n}\n",
    )
    .expect("schema");
    fs::write(
        dir.path().join("entities/business.dinoco"),
        "model Business {\n    id       String  @id\n    status   Status\n    accounts Account[]\n}\n",
    )
    .expect("business");
    fs::write(
        dir.path().join("entities/account.dinoco"),
        "model Account {\n    id          String    @id\n    business_id String\n    business    Business? @relation(fields: [business_id], references: [id])\n}\n",
    )
    .expect("account");
    fs::write(dir.path().join("entities/shared/enums.dinoco"), "enum Status {\n    active\n    closed\n}\n")
        .expect("enums");
    fs::write(dir.path().join("entities/notes.txt"), "not a models file").expect("notes");

    let project = compile_project(dir.path().join("schema.dinoco")).expect("project");
    let (schema, files) = project.compile_database_with_sources("Main").expect("models compile across files");

    assert_eq!(schema.models().count(), 2);
    assert_eq!(schema.enums().next().map(|item| item.name.as_str()), Some("Status"));
    let names =
        files.iter().map(|file| file.strip_prefix(dir.path()).expect("inside").to_path_buf()).collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            std::path::PathBuf::from("entities/account.dinoco"),
            "entities/business.dinoco".into(),
            "entities/shared/enums.dinoco".into(),
        ],
        "every .dinoco file under the folder, sorted"
    );
    let business = schema.models().find(|model| model.name == "Business").expect("business");
    assert_eq!(business.origin.file, "entities/business.dinoco");
    assert_eq!(business.origin.line, 1);
    assert_eq!(project.models_folder_path("Main").expect("folder"), dir.path().join("entities"));
    assert_eq!(project.migrations_dir("Main"), dir.path().join("migrations/main"));
    assert_eq!(project.saved_schema_dir("Main"), dir.path().join("migrations/main/schema"));
}

#[test]
fn models_folder_errors_point_at_the_file_that_declares_them() {
    let dir = tempdir().expect("project");
    fs::create_dir_all(dir.path().join("entities")).expect("folder");
    fs::write(
        dir.path().join("schema.dinoco"),
        "database Main { database = \"sqlite\" database_url = env(\"A\") models_folder = \"entities\" }\n",
    )
    .expect("schema");
    let compile = |files: &[(&str, &str)]| {
        for entry in fs::read_dir(dir.path().join("entities")).expect("folder") {
            fs::remove_file(entry.expect("entry").path()).expect("clean");
        }
        for (name, source) in files {
            fs::write(dir.path().join("entities").join(name), source).expect("models file");
        }
        compile_project(dir.path().join("schema.dinoco")).expect("project").compile_database("Main")
    };

    let duplicate =
        compile(&[("a.dinoco", "model User { id String @id }\n"), ("b.dinoco", "\nmodel User { id String @id }\n")])
            .expect_err("a model declared twice");
    assert!(duplicate.message.contains("Type `User` is declared more than once"), "{duplicate}");
    assert_eq!(duplicate.file.as_deref(), Some("entities/b.dinoco"));
    assert_eq!(duplicate.line, 2);
    assert_eq!(duplicate.related.len(), 1);
    assert_eq!(duplicate.related[0].file, "entities/a.dinoco");
    assert_eq!(duplicate.related[0].line, 1);

    let unknown = compile(&[("account.dinoco", "model Account {\n    id String @id\n    business Business\n}\n")])
        .expect_err("an unknown type");
    assert!(unknown.message.contains("uses unknown type `Business`"), "{unknown}");
    assert_eq!(unknown.file.as_deref(), Some("entities/account.dinoco"));
    assert_eq!(unknown.line, 3);

    for (source, expected) in [
        ("import { User } from \"user.dinoco\"\n", "Imports were removed"),
        ("config { database = \"sqlite\" }\n", "was replaced by `database` blocks"),
        (
            "database Other { database = \"sqlite\" database_url = env(\"B\") }\n",
            "Only `schema.dinoco` declares databases",
        ),
        ("workspace { dev { database Main } }\n", "Only `schema.dinoco` declares workspaces"),
    ] {
        let error = compile(&[("bad.dinoco", source)]).expect_err(source);
        assert!(error.message.contains(expected), "{source}: {error}");
        assert_eq!(error.file.as_deref(), Some("entities/bad.dinoco"), "{source}");
    }
}

#[test]
fn models_folders_can_be_shared_but_not_nested() {
    let shared = TestProject::new(
        r#"
        database Main { database = "sqlite" database_url = env("A") }
        database Copy { database = "sqlite" database_url = env("B") }
        workspace { dev { with_multi_database true databases [Main, Copy] } }
        model User { id String @id }
        "#,
    )
    .expect("two databases may read the same folder");
    assert_eq!(shared.database("Copy").expect("copy").models().count(), 1);

    let dir = tempdir().expect("project");
    fs::create_dir_all(dir.path().join("entities/billing")).expect("folders");
    fs::write(
        dir.path().join("schema.dinoco"),
        r#"database Main { database = "sqlite" database_url = env("A") models_folder = "entities" }
database Billing { database = "sqlite" database_url = env("B") models_folder = "entities/billing" }
workspace { dev { with_multi_database true databases [Main, Billing] } }
"#,
    )
    .expect("schema");
    let nested = compile_project(dir.path().join("schema.dinoco")).expect_err("nested folders");
    assert!(nested.message.contains("are nested"), "{nested}");
}

#[test]
fn a_database_that_runs_needs_a_models_folder() {
    let error = project_error("database Main { database = \"sqlite\" database_url = env(\"A\") }\n");
    assert!(error.message.contains("Database `Main` needs a models_folder"), "{error}");
}

#[test]
fn compile_project_only_accepts_schema_dinoco() {
    let dir = tempdir().expect("project");
    let path = dir.path().join("main.dinoco");
    fs::write(&path, "database Main { database = \"sqlite\" database_url = env(\"A\") }\n").expect("schema");

    let error = compile_project(&path).expect_err("the project file name is fixed");
    assert!(error.message.contains("must be named `schema.dinoco`"), "{error}");
}

#[test]
fn parser_preserves_origins_for_databases_enums_models_fields_and_relations() {
    let schema = parse(
        r#"database Main {
    database = "sqlite"
}
enum Status { active }
model Business {
    id      String  @id
    account Account? @relation(fields: [id], references: [id])
}
"#,
    )
    .expect("syntax should parse");

    let database = schema.databases().next().expect("database");
    assert_eq!((database.origin.file.as_str(), database.origin.line, database.origin.column), ("schema.dinoco", 1, 1));
    assert_eq!((database.entries[0].origin.file.as_str(), database.entries[0].origin.line), ("schema.dinoco", 2));
    let status = schema.enums().next().expect("enum");
    assert_eq!((status.origin.file.as_str(), status.origin.line), ("schema.dinoco", 4));
    let business = schema.models().next().expect("model");
    assert_eq!((business.origin.file.as_str(), business.origin.line), ("schema.dinoco", 5));
    let account = business.fields.iter().find(|field| field.name == "account").expect("relation field");
    assert_eq!((account.origin.file.as_str(), account.origin.line, account.origin.column), ("schema.dinoco", 7, 5));
    let relation = account.attributes.iter().find(|attribute| attribute.name == "relation").expect("relation");
    assert_eq!((relation.origin.file.as_str(), relation.origin.line), ("schema.dinoco", 7));
}

#[test]
fn parser_reads_database_settings_without_the_equals_sign() {
    let schema = parse(
        r#"database Main {
    database "postgresql"
    database_url env("DATABASE_URL")
    fallback Replica
    prefix main
    transform { file_name = "transform.rs" }
}
"#,
    )
    .expect("`=` is optional");
    let main = schema.databases().next().expect("database");
    assert_eq!(main.kind(), Some(DatabaseKind::Postgresql));
    assert_eq!(main.env("database_url"), Some("DATABASE_URL"));
    assert_eq!(main.fallback(), Some("Replica"));
    assert_eq!(main.prefix(), Some("main"));
    assert_eq!(main.transform_file(), Some("transform.rs"));
    assert_eq!(main.connection(), "direct");
}

fn updated_at_schema(field: &str) -> String {
    format!("model Article {{\n    id String @id\n    {field}\n}}\n")
}

#[test]
fn compile_accepts_updated_at_with_a_now_default() {
    for field in [
        "updated_at DateTime @updated_at @default(now())",
        "updated_at DateTime @default(now()) @updated_at",
        "updated_at DateTime? @updated_at @default(now())",
        "touched_on Date @updated_at @default(now())",
    ] {
        let schema = compile(&updated_at_schema(field)).unwrap_or_else(|error| panic!("{field}: {error}"));
        let model = schema.models().next().expect("model");
        assert!(model.fields[1].attributes.iter().any(|attribute| attribute.name == "updated_at"), "{field}");
    }
}

#[test]
fn compile_rejects_invalid_updated_at_fields() {
    for (field, expected) in [
        ("updated_at DateTime @updated_at", "requires @default(now())"),
        ("updated_at DateTime @updated_at @default(\"2020-01-01T00:00:00Z\")", "requires @default(now())"),
        ("updated_at String @updated_at @default(\"x\")", "requires a DateTime or Date field, found `String`"),
        ("updated_at Integer @updated_at @default(autoincrement())", "requires a DateTime or Date field"),
        ("updated_at DateTime @updated_at(now()) @default(now())", "does not take arguments"),
        ("updated_at DateTime @updated_at @updated_at @default(now())", "declares @updated_at more than once"),
    ] {
        let error = compile(&updated_at_schema(field)).expect_err(field);
        assert!(error.message.contains(expected), "{field}: {error}");
        assert!(error.message.contains("updated_at"), "{field}: {error}");
        assert_eq!(error.line, 3, "{field}: {error}");
    }

    let error =
        compile("model Event {\n    at DateTime @id @updated_at @default(now())\n}\n").expect_err("primary key");
    assert!(error.message.contains("cannot be used on primary key field `Event.at`"), "{error}");

    let error = compile(
        "model Event {\n    name String\n    at DateTime @updated_at @default(now())\n    @@ids([name, at])\n}\n",
    )
    .expect_err("composite primary key");
    assert!(error.message.contains("cannot be used on primary key field `Event.at`"), "{error}");
}

#[test]
fn compiles_schema_model() {
    let schema = parse(
        r#"
            database Main {
                database = "postgresql"
                database_url = env("DATABASE_URL")
                read_replicas = [{ database_url = env("READ_DATABASE_URL") }]
            }

            enum Status {
                Active
                Canceled
            }

            model User {
                id      String  @id @default(uuid())
                email   String
                status  Status
                tokens  Token[]
            }

            model Token {
                id       String  @id @default(uuid())
                user     User?   @relation(fields: [user_id], references: [id], onDelete: Cascade)
                user_id  String?
            }
            "#,
    )
    .expect("schema should compile");

    assert_eq!(schema.databases().next().expect("database").entries.len(), 3);
    assert_eq!(schema.enums().count(), 1);
    assert_eq!(schema.models().count(), 2);

    let token = schema.models().find(|model| model.name == "Token").expect("token");
    let user = token.fields.iter().find(|field| field.name == "user").expect("user");
    assert!(user.ty.optional);
    assert!(user.attributes.iter().any(|attribute| attribute.name == "relation"));
}

mod index_conditions {
    use dinoco_compiler::{Condition, ConditionOperator, ConditionValue, Schema};
    use dinoco_tests::compile_schema as compile;

    const HEADER: &str = r#"
        database Main {
            database = "postgresql"
            database_url = env("DATABASE_URL")
        }

        enum Plan {
            FREE
            PRO
        }
    "#;

    fn schema(models: &str) -> Result<Schema, dinoco_compiler::CompileError> {
        compile(&format!("{HEADER}{models}"))
    }

    fn error(models: &str) -> String {
        schema(models).expect_err("the condition must be rejected").message
    }

    fn compare(field: &str, operator: ConditionOperator, value: ConditionValue) -> Condition {
        Condition::Compare { field: field.to_string(), operator, value }
    }

    #[test]
    fn conditions_parse_on_unique_index_uniques_and_indexes() {
        let schema = schema(
            r#"
            model Account {
                id         String    @id
                email      String?   @unique<email != null>
                handle     String?   @index<handle != null>(map: "account_handle_key")
                tenant     String
                slug       String
                plan       Plan
                archived   Boolean
                score      Float
                deleted_at DateTime?

                @@uniques<deleted_at == null && slug != "_">([tenant, slug])
                @@indexes<plan == PRO || score >= -1.5 && !archived>([tenant, score])
                @@uniques<!(archived || slug == "a\"b")>([handle])
            }
            "#,
        )
        .expect("conditions should compile");
        let model = schema.models().next().expect("model");
        let field_condition = |name: &str, attribute: &str| {
            model
                .fields
                .iter()
                .find(|field| field.name == name)
                .and_then(|field| field.attributes.iter().find(|item| item.name == attribute))
                .and_then(|attribute| attribute.condition.clone())
        };

        assert_eq!(
            field_condition("email", "unique"),
            Some(compare("email", ConditionOperator::Neq, ConditionValue::Null))
        );
        let index = model.fields.iter().find(|field| field.name == "handle").unwrap().attributes[0].clone();
        assert_eq!(index.condition, Some(compare("handle", ConditionOperator::Neq, ConditionValue::Null)));
        assert!(index.argument("map").is_some(), "arguments still parse after the condition");

        let conditions =
            model.attributes.iter().map(|attribute| attribute.condition.clone().unwrap()).collect::<Vec<_>>();
        assert_eq!(
            conditions[0],
            Condition::And(vec![
                compare("deleted_at", ConditionOperator::Eq, ConditionValue::Null),
                compare("slug", ConditionOperator::Neq, ConditionValue::String("_".to_string())),
            ])
        );
        // `&&` binds tighter than `||`.
        assert_eq!(
            conditions[1],
            Condition::Or(vec![
                compare("plan", ConditionOperator::Eq, ConditionValue::Ident("PRO".to_string())),
                Condition::And(vec![
                    compare("score", ConditionOperator::Gte, ConditionValue::Number("-1.5".to_string())),
                    Condition::Not(Box::new(Condition::Field("archived".to_string()))),
                ]),
            ])
        );
        assert_eq!(conditions[2].to_string(), r#"!(archived || slug == "a\"b")"#);
        assert_eq!(conditions[1].to_string(), "plan == PRO || score >= -1.5 && !archived");
        assert_eq!(conditions[2].fields(), ["archived", "slug"]);
    }

    #[test]
    fn values_follow_the_field_type() {
        let ok = schema(
            r#"
            model Item {
                id       String   @id
                flag     Boolean  @index<flag == true>
                count    Integer  @index<count > 0>
                name     String   @index<name <= "m">
                created  DateTime @index<created >= "2026-01-01">
                day      Date     @index<day != null>
                plan     Plan     @index<plan != "FREE">
                nullable_name String? @index<nullable_name != null>
            }
            "#,
        );
        assert!(ok.is_ok(), "{:?}", ok.err());

        let model = |field: &str| {
            format!(
                "model Item {{\n id String @id\n flag Boolean\n count Integer\n name String\n plan Plan\n data Json?\n {field}\n}}"
            )
        };
        let cases = [
            ("x String @unique<missing != null>", "`missing` is not a field of `Item`"),
            ("x String @index<data != null>", "must be a scalar or enum field"),
            ("x String @index<name < null>", "compare `name` with null using == or !="),
            ("x String @index<name == true>", "cannot be compared with true or false"),
            ("x String @index<flag > false>", "compare the Boolean `flag` using == or !="),
            ("x String @index<name == 1>", "cannot be compared with a number"),
            ("x String @index<count == \"1\">", "cannot be compared with a string"),
            ("x String @index<plan == GOLD>", "`GOLD` is not a value of enum `Plan`"),
            ("x String @index<plan > FREE>", "compare the enum `plan` using == or !="),
            ("x String @index<name == other>", "quote strings"),
            ("x String @index<count>", "`count` alone needs a Boolean field"),
        ];
        for (field, message) in cases {
            let found = error(&model(field));
            assert!(found.contains(message), "{field}: {found}");
        }
    }

    #[test]
    fn only_index_attributes_take_a_condition() {
        let cases = [
            ("model A {\n id String @id<id != null>\n}", "@id<...> on model `A` is not supported"),
            (
                "model A {\n id String @id\n n Integer @default<n != null>(1)\n}",
                "@default<...> on model `A` is not supported",
            ),
            (
                "model A {\n id String @id\n t String @fulltext<t != null>\n}",
                "@fulltext<...> on model `A` is not supported",
            ),
            (
                "model A {\n a String\n b String\n @@ids<a != null>([a, b])\n}",
                "@@ids<...> on model `A` is not supported",
            ),
            ("model A {\n id String @id @unique<id != null>\n}", "is the primary key, which is unique for every row"),
        ];
        for (models, message) in cases {
            let found = error(models);
            assert!(found.contains(message), "{models}: {found}");
        }
    }

    #[test]
    fn conditional_uniques_are_no_keys_for_relations() {
        let message = error(
            r#"
            model User {
                id      String   @id
                profile Profile?
            }

            model Profile {
                id      String @id
                user_id String @unique<user_id != "">
                user    User?  @relation(fields: [user_id], references: [id])
            }
            "#,
        );
        assert!(message.contains("a conditional @unique<...> only covers some rows"), "{message}");

        let message = error(
            r#"
            model User {
                id     String  @id
                tokens Token[]
            }

            model Token {
                id      String @id
                user_id String
                user    User?  @relation(fields: [user_id], references: [id]) @unique<user_id != "">
            }
            "#,
        );
        assert!(message.contains("Relation field `Token.user` cannot take a condition"), "{message}");
    }

    #[test]
    fn the_same_columns_may_repeat_with_another_condition() {
        let models =
            |second: &str| format!("model A {{\n id String @id\n a String\n b Boolean\n @@uniques([a])\n {second}\n}}");
        assert!(schema(&models("@@uniques<b>([a])")).is_ok());
        let message = error(&models("@@uniques([a])"));
        assert!(message.contains("declares @@uniques([a]) more than once"), "{message}");
    }

    #[test]
    fn malformed_conditions_are_syntax_errors() {
        for models in [
            "model A {\n id String @id\n a String @unique<>\n}",
            "model A {\n id String @id\n a String @unique<a !=>\n}",
            "model A {\n id String @id\n a String @unique<a != null &&>\n}",
            "model A {\n id String @id\n a String @unique<a = null>\n}",
        ] {
            assert!(schema(models).is_err(), "{models}");
        }
        // `null` is a keyword only on its own.
        assert!(
            schema("model A {\n id String @id\n nullable String\n b Boolean @index<b == nullable_flag>\n}").is_err()
        );
    }
}

fn watch_schema(database: &str, model_attributes: &str) -> String {
    format!(
        "database Main {{\n{database}\n}}\n\nmodel Account {{\n    id     String  @id\n    active Boolean\n{model_attributes}\n}}\n"
    )
}

const POSTGRES_WATCH_CONFIG: &str = r#"
    database = "postgresql"
    database_url = env("DATABASE_URL")
    replication_url = env("REPLICATION_DATABASE_URL")
"#;

#[test]
fn compile_accepts_watch_changes_with_a_replication_url() {
    for database in ["postgresql", "postgres", "mysql"] {
        let config = POSTGRES_WATCH_CONFIG.replace("\"postgresql\"", &format!("\"{database}\""));
        let schema =
            compile_schema(&watch_schema(&config, "    @@with_watch_changes")).expect("watched model compiles");
        let account = schema.models().next().expect("model");
        assert!(account.watches_changes());
    }

    // `replication_url` alone, without watched models, is allowed too.
    let schema = compile_schema(&watch_schema(POSTGRES_WATCH_CONFIG, "")).expect("config compiles");
    assert!(!schema.models().next().expect("model").watches_changes());
}

#[test]
fn compile_rejects_watch_changes_without_a_replication_url() {
    let config = r#"
    database = "postgresql"
    database_url = env("DATABASE_URL")
"#;
    let error = compile_schema(&watch_schema(config, "    @@with_watch_changes")).expect_err("needs replication_url");
    assert!(error.message.contains("database `Main` to declare replication_url"), "{}", error.message);
}

#[test]
fn compile_rejects_malformed_watch_changes() {
    let error =
        compile_schema(&watch_schema(POSTGRES_WATCH_CONFIG, "    @@with_watch_changes(true)")).expect_err("arguments");
    assert!(error.message.contains("takes no arguments"), "{}", error.message);

    let error = compile_schema(&watch_schema(POSTGRES_WATCH_CONFIG, "    @@with_watch_changes<active>"))
        .expect_err("condition");
    assert!(error.message.contains("takes no arguments"), "{}", error.message);

    let error =
        compile_schema(&watch_schema(POSTGRES_WATCH_CONFIG, "    @@with_watch_changes\n    @@with_watch_changes"))
            .expect_err("twice");
    assert!(error.message.contains("more than once"), "{}", error.message);
}

#[test]
fn compile_rejects_replication_urls_that_are_not_env_values() {
    let config = r#"
    database = "postgresql"
    database_url = env("DATABASE_URL")
    replication_url = "postgres://replica@localhost/app"
"#;
    let error = compile_schema(&watch_schema(config, "")).expect_err("literal url");
    assert!(error.message.contains("`replication_url` in database `Main` only accepts"), "{}", error.message);

    let config = r#"
    database = "postgresql"
    database_url = env("DATABASE_URL")
    replication_url = env("")
"#;
    let error = compile_schema(&watch_schema(config, "")).expect_err("empty env");
    assert!(error.message.contains("can't be empty"), "{}", error.message);
}

#[test]
fn compile_rejects_watch_changes_on_sqlite_databases() {
    let config = r#"
    database = "sqlite"
    database_url = env("DATABASE_URL")
"#;
    let error = compile_schema(&watch_schema(config, "    @@with_watch_changes")).expect_err("sqlite");
    assert!(error.message.contains("requires PostgreSQL or MySQL"), "{}", error.message);

    let config = r#"
    database = "sqlite"
    database_url = env("DATABASE_URL")
    replication_url = env("REPLICATION_DATABASE_URL")
"#;
    let error = compile_schema(&watch_schema(config, "")).expect_err("sqlite replication url");
    assert!(error.message.contains("supported only for PostgreSQL and MySQL"), "{}", error.message);

    // A model compiled with no database at all can't be watched either.
    let error = compile("model Account {\n    id String @id\n    @@with_watch_changes\n}\n").expect_err("no database");
    assert!(error.message.contains("requires a PostgreSQL or MySQL database"), "{}", error.message);
}

#[test]
fn compile_checks_watch_changes_per_database() {
    // Each database of a workspace compiles its models with its own settings:
    // the one without a replication URL is the one reported.
    let project = |billing_replication: &str| {
        TestProject::new(&format!(
            r#"
            database Main {{
                database = "postgresql"
                database_url = env("MAIN_URL")
                replication_url = env("MAIN_REPLICATION_URL")
            }}
            database Billing {{
                database = "postgresql"
                database_url = env("BILLING_URL")
                {billing_replication}
            }}
            workspace {{ prod {{ with_multi_database true databases [Main, Billing] }} }}

            model Account {{
                id String @id
                @@with_watch_changes
            }}
            "#
        ))
        .expect("project")
    };

    let complete = project("replication_url = env(\"BILLING_REPLICATION_URL\")");
    assert!(complete.database("Main").expect("main").models().next().expect("model").watches_changes());
    assert!(complete.database("Billing").is_ok());

    let partial = project("");
    assert!(partial.database("Main").is_ok());
    let error = partial.database("Billing").expect_err("billing lacks it");
    assert!(error.message.contains("database `Billing` to declare replication_url"), "{}", error.message);
}
