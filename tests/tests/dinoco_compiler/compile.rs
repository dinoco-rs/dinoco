use std::fs;

use dinoco_compiler::{ConfigValue, compile, compile_file, parse};
use tempfile::tempdir;

#[test]
fn compile_parses_config_enums_models_and_relations() {
    let schema = compile(
        r#"
        config {
            database = "postgresql"
            connection = "direct"
            database_url = env("DATABASE_URL")
            read_replicas = [env("DATABASE_REPLICA_URL")]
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

    let config = schema.config().expect("config");
    let database_url = config.entries.iter().find(|entry| entry.key == "database_url").expect("database_url");
    assert!(matches!(&database_url.value, ConfigValue::Env(name) if name == "DATABASE_URL"));
}

#[test]
fn compile_parses_and_selects_workspace_configs() {
    let schema = compile(
        r#"
        config {
            workspace {
                dev {
                    database = "sqlite"
                    database_url = env("DEV_DATABASE_URL")
                }

                prod {
                    database = "postgresql"
                    connection = "pgbouncer"
                    database_url = env("PROD_DATABASE_URL")
                }
            }
        }

        model User {
            id String @id
        }
        "#,
    )
    .expect("workspace schema should compile");

    assert_eq!(schema.workspaces().map(|workspace| workspace.name.as_str()).collect::<Vec<_>>(), ["dev", "prod"]);
    assert!(schema.config().expect("config").entries.is_empty());

    let prod = schema.for_workspace("prod").expect("prod workspace");
    let config = prod.config().expect("selected config");
    assert!(config.workspaces.is_empty());
    assert!(matches!(
        config.entries.iter().find(|entry| entry.key == "database_url").map(|entry| &entry.value),
        Some(ConfigValue::Env(name)) if name == "PROD_DATABASE_URL"
    ));
    assert!(schema.for_workspace("missing").is_none());
}

#[test]
fn compile_rejects_ambiguous_or_invalid_workspace_configs() {
    let mixed = compile(
        r#"
        config {
            database = "sqlite"
            database_url = env("DATABASE_URL")
            workspace {
                dev { database = "sqlite" database_url = env("DEV_DATABASE_URL") }
            }
        }
        "#,
    )
    .expect_err("top-level settings and workspaces must not be mixed");
    assert!(mixed.message.contains("cannot mix"), "{mixed}");
    assert!(mixed.message.contains("database_url"), "{mixed}");

    let duplicate = compile(
        r#"
        config {
            workspace {
                dev { database = "sqlite" database_url = env("DEV_DATABASE_URL") }
                dev { database = "sqlite" database_url = env("OTHER_DATABASE_URL") }
            }
        }
        "#,
    )
    .expect_err("workspace names must be unique");
    assert!(duplicate.message.contains("Workspace `dev` is declared more than once"), "{duplicate}");

    let literal_url = compile(
        r#"
        config {
            workspace {
                dev { database = "sqlite" database_url = "dev.sqlite" }
            }
        }
        "#,
    )
    .expect_err("workspace database URLs must use env");
    assert!(literal_url.message.contains("config.workspace.dev.database_url"), "{literal_url}");

    let empty = compile("config { workspace {} }").expect_err("an empty workspace block must be rejected");
    assert!(empty.message.contains("workspace") || empty.message.contains("ident"), "{empty}");

    let incomplete = compile(
        r#"
        config {
            workspace {
                dev { with_logger = true }
            }
        }
        "#,
    )
    .expect_err("every workspace must contain a complete database configuration");
    assert!(incomplete.message.contains("config.workspace.dev.database"), "{incomplete}");
}

#[test]
fn compile_supports_logger_and_postgres_direct_pool_settings() {
    let schema = compile(
        r#"
        config {
            database = "postgresql"
            connection = "direct"
            database_url = env("DATABASE_URL")
            with_logger = true
            min_connection = 4
            max_connection = 20
        }
        "#,
    )
    .expect("logger and pool settings should compile");

    let config = schema.config().expect("config");
    assert!(matches!(
        config.entries.iter().find(|entry| entry.key == "with_logger").map(|entry| &entry.value),
        Some(ConfigValue::Boolean(true))
    ));
    assert!(matches!(
        config.entries.iter().find(|entry| entry.key == "min_connection").map(|entry| &entry.value),
        Some(ConfigValue::Integer(4))
    ));

    compile(
        r#"
        config {
            workspace {
                dev {
                    database = "sqlite"
                    database_url = env("DEV_DATABASE_URL")
                    with_logger = true
                }
            }
        }
        "#,
    )
    .expect("with_logger should also work inside a workspace");
}

#[test]
fn compile_rejects_invalid_postgres_pool_settings() {
    let wrong_order = compile(
        r#"
        config {
            database = "postgresql"
            database_url = env("DATABASE_URL")
            min_connection = 11
            max_connection = 10
        }
        "#,
    )
    .expect_err("minimum pool size cannot exceed maximum");
    assert!(wrong_order.message.contains("cannot be greater"), "{wrong_order}");

    let pgbouncer = compile(
        r#"
        config {
            database = "postgresql"
            connection = "pgbouncer"
            database_url = env("DATABASE_URL")
            min_connection = 2
        }
        "#,
    )
    .expect_err("pool settings are direct-only");
    assert!(pgbouncer.message.contains("supported only for PostgreSQL"), "{pgbouncer}");

    let non_boolean = compile(
        r#"
        config {
            database = "sqlite"
            database_url = env("DATABASE_URL")
            with_logger = "true"
        }
        "#,
    )
    .expect_err("logger must be a boolean");
    assert!(non_boolean.message.contains("with_logger"), "{non_boolean}");
}

#[test]
fn compile_rejects_literal_database_urls_and_replicas() {
    let database_url = compile(
        r#"
        config {
            database = "postgresql"
            database_url = "postgres://localhost"
        }
        "#,
    )
    .expect_err("literal database_url must be rejected");

    assert!(database_url.message.contains("database_url"));

    let replica = compile(
        r#"
        config {
            database = "postgresql"
            database_url = env("DATABASE_URL")
            read_replicas = ["postgres://replica"]
        }
        "#,
    )
    .expect_err("literal read replica must be rejected");

    assert!(replica.message.contains("read_replicas"));
}

#[test]
fn compile_accepts_relations_enum_defaults_and_snowflake_config() {
    let schema = compile(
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
    let err = compile(
        r#"
        config {
            database = "postgresql"
            database_url = env("DATABASE_URL")
        }

        model Item {
            id Integer @id @default(snowflake())
        }
        "#,
    )
    .expect_err("snowflake requires node id env");

    assert!(err.message.contains("snowflake_node_id"));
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
fn compile_accepts_attached_large_schema_when_available() {
    let path = "/Users/theuszastro/.codex/attachments/44beec3f-c803-46ca-8828-c624cf31b68f/pasted-text.txt";
    let Ok(schema_source) = std::fs::read_to_string(path) else {
        return;
    };

    let schema = compile(&schema_source).expect("attached schema should compile");
    assert!(schema.enums().any(|item| item.name == "AudioStatus"));
    assert!(schema.models().any(|model| model.name == "PlaylistTrack"));
}

#[test]
fn compile_file_resolves_recursive_explicit_imports_and_normalized_paths() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::create_dir_all(project.path().join("models")).expect("models directory");
    fs::create_dir_all(project.path().join("shared")).expect("shared directory");
    fs::write(
        &root,
        r#"import { Business } from "./models/../models/business.dinoco"
import { AccountType } from "shared/enums.dinoco"

model Account {
    id   String @id
    kind AccountType
}
"#,
    )
    .expect("root schema");
    fs::write(
        project.path().join("models/business.dinoco"),
        r#"import { BusinessStatus } from "../shared/enums.dinoco"

model Business {
    id     String @id
    status BusinessStatus
}
"#,
    )
    .expect("business schema");
    fs::write(
        project.path().join("shared/enums.dinoco"),
        "enum BusinessStatus { active inactive }\nenum AccountType { owner member }\n",
    )
    .expect("enum schema");

    let schema = compile_file(&root).expect("complete import tree should compile");

    assert!(schema.models().any(|model| model.name == "Account"));
    let business = schema.models().find(|model| model.name == "Business").expect("imported model");
    assert_eq!(business.origin.file, "models/business.dinoco");
    assert_eq!(business.origin.line, 3);
    assert!(schema.enums().any(|item| item.name == "BusinessStatus"));
    assert!(schema.enums().any(|item| item.name == "AccountType"));
}

#[test]
fn compile_file_imports_all_symbols_listed_in_the_main_config() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::create_dir_all(project.path().join("domain")).expect("domain directory");
    fs::create_dir_all(project.path().join("shared")).expect("shared directory");
    fs::write(
        &root,
        r#"config {
    database = "sqlite"
    database_url = env("DATABASE_URL")
    imports = ["./domain/models.dinoco", "shared/../shared/enums.dinoco"]
}

model Dashboard {
    id     String @id
    status Status
}
"#,
    )
    .expect("root schema");
    fs::write(
        project.path().join("domain/models.dinoco"),
        r#"import { Status } from "../shared/enums.dinoco"

model Account { id String @id }
model Business { id String @id status Status }
"#,
    )
    .expect("models schema");
    fs::write(project.path().join("shared/enums.dinoco"), "enum Status { active inactive }\n").expect("enum schema");

    let schema = compile_file(&root).expect("config imports should expose every direct declaration to the root");

    assert_eq!(schema.config_imports().count(), 2);
    assert!(schema.models().any(|model| model.name == "Account"));
    assert!(schema.models().any(|model| model.name == "Business"));
    assert!(schema.models().any(|model| model.name == "Dashboard"));
    assert!(schema.enums().any(|item| item.name == "Status"));
}

#[test]
fn config_imports_do_not_leak_the_main_scope_into_child_files() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::write(
        &root,
        r#"config {
    imports = ["business.dinoco", "status.dinoco"]
}
"#,
    )
    .expect("root schema");
    fs::write(project.path().join("business.dinoco"), "model Business {\n    id String @id\n    status Status\n}\n")
        .expect("business schema");
    fs::write(project.path().join("status.dinoco"), "enum Status { active }\n").expect("status schema");

    let error = compile_file(&root).expect_err("children must keep using named imports");

    assert!(error.message.contains("neither declared nor imported"), "{error}");
    assert_eq!(error.file.as_deref(), Some("business.dinoco"));
    assert_eq!(error.line, 3);
}

#[test]
fn config_imports_support_workspace_configs() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::write(
        &root,
        r#"config {
    imports = ["models.dinoco"]

    workspace {
        dev {
            database = "sqlite"
            database_url = env("DEV_DATABASE_URL")
        }
    }
}
"#,
    )
    .expect("root schema");
    fs::write(project.path().join("models.dinoco"), "model Account { id String @id }\n").expect("models schema");

    let schema = compile_file(&root).expect("global imports may accompany workspace database settings");
    let selected = schema.for_workspace("dev").expect("dev workspace");
    assert_eq!(selected.config_imports().count(), 1);
    assert!(selected.models().any(|model| model.name == "Account"));
}

#[test]
fn config_imports_validate_shape_scope_and_duplicate_paths() {
    compile(r#"config { imports = [] }"#).expect("an empty import list is valid");

    for (source, expected) in [
        (r#"config { imports = "models.dinoco" }"#, "must be an array"),
        (r#"config { imports = [models] }"#, "must be a non-empty string"),
        (r#"config { imports = [1] }"#, "must be a non-empty string"),
        (r#"config { imports = [true] }"#, "must be a non-empty string"),
        (r#"config { imports = [env("SCHEMA_FILE")] }"#, "must be a non-empty string"),
        (r#"config { imports = [{}] }"#, "must be a non-empty string"),
        (r#"config { imports = [""] }"#, "cannot be empty"),
        (r#"config { imports = ["models.dinoco", "models.dinoco"] }"#, "listed more than once"),
        (
            r#"config { workspace { dev { imports = ["models.dinoco"] database = "sqlite" database_url = env("URL") } } }"#,
            "must be declared at the top level",
        ),
    ] {
        let error = compile(source).expect_err(expected);
        assert!(error.message.contains(expected), "{error}");
        assert_eq!(error.file.as_deref(), Some("schema.dinoco"));
    }

    let file_mode = compile(r#"config { imports = ["models.dinoco"] }"#)
        .expect_err("valid config imports still require schema.dinoco file resolution");
    assert!(file_mode.message.contains("requires file-based compilation"), "{file_mode}");

    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::write(&root, r#"config { imports = ["models.dinoco", "./models.dinoco"] }"#).expect("root schema");
    fs::write(project.path().join("models.dinoco"), "model Account { id String @id }\n").expect("models schema");
    let duplicate = compile_file(&root).expect_err("normalized duplicate paths must fail");
    assert!(duplicate.message.contains("imported more than once"), "{duplicate}");
}

#[test]
fn compile_file_keeps_each_files_symbol_scope_explicit() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::write(&root, "import { Business } from \"business.dinoco\"\nimport { Status } from \"status.dinoco\"\n")
        .expect("root schema");
    fs::write(project.path().join("business.dinoco"), "model Business {\n    id String @id\n    status Status\n}\n")
        .expect("business schema");
    fs::write(project.path().join("status.dinoco"), "enum Status { active }\n").expect("enum schema");

    let error = compile_file(&root).expect_err("an import in the root must not leak into another file");

    assert!(error.message.contains("neither declared nor imported"), "{error}");
    assert_eq!(error.file.as_deref(), Some("business.dinoco"));
    assert_eq!(error.line, 3);

    fs::write(
        &root,
        "import { Business } from \"business.dinoco\"\nmodel Account {\n    id String @id\n    status Status\n}\n",
    )
    .expect("root schema");
    fs::write(
        project.path().join("business.dinoco"),
        "import { Status } from \"status.dinoco\"\nmodel Business { id String @id status Status }\n",
    )
    .expect("business schema");
    let root_error = compile_file(&root).expect_err("transitive imports must not leak into the main file");
    assert!(root_error.message.contains("neither declared nor imported"), "{root_error}");
    assert_eq!(root_error.file.as_deref(), Some("schema.dinoco"));
    assert_eq!(root_error.line, 4);
}

#[test]
fn compile_file_reports_unknown_relations_at_the_original_field() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::write(&root, "import { Business } from \"business.dinoco\"\n").expect("root schema");
    fs::write(
        project.path().join("business.dinoco"),
        "model Business {\n    id         String @id\n    account_id String\n    account    Account @relation(fields: [account_id], references: [id])\n}\n",
    )
    .expect("business schema");

    let error = compile_file(&root).expect_err("unknown relation model must fail in the declaring file");

    assert_eq!(error.message, "Relation `Business.account` references unknown model `Account`");
    assert_eq!(error.file.as_deref(), Some("business.dinoco"));
    assert_eq!(error.line, 4);
    assert_eq!(error.column, 5);
}

#[test]
fn compile_file_reports_invalid_imports_with_their_origin() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::write(&root, "import { Missing } from \"shared.dinoco\"\n").expect("root schema");
    fs::write(project.path().join("shared.dinoco"), "enum Present { yes }\n").expect("shared schema");

    let unknown = compile_file(&root).expect_err("unknown imported symbols must fail");
    assert_eq!(unknown.message, "Imported symbol `Missing` was not found in `shared.dinoco`.");
    assert_eq!(unknown.file.as_deref(), Some("schema.dinoco"));
    assert_eq!(unknown.line, 1);

    fs::write(&root, "import { Present } from \"shared.dinoco\"\nimport { Extra } from \"./shared.dinoco\"\n")
        .expect("duplicate imports");
    fs::write(project.path().join("shared.dinoco"), "enum Present { yes }\nenum Extra { yes }\n")
        .expect("shared schema");
    let duplicate = compile_file(&root).expect_err("normalized duplicate file imports must fail");
    assert!(duplicate.message.contains("imported more than once"), "{duplicate}");
    assert_eq!(duplicate.line, 2);

    fs::write(&root, "import { MissingFile } from \"absent.dinoco\"\n").expect("missing import");
    let missing = compile_file(&root).expect_err("missing imported files must fail");
    assert_eq!(missing.message, "Import file `absent.dinoco` was not found.");
    assert_eq!(missing.file.as_deref(), Some("schema.dinoco"));
}

#[test]
fn compile_file_supports_circular_imports_for_relations_without_duplicating_models() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::write(&root, "import { Account } from \"entities/account.dinoco\"\n").expect("root schema");
    fs::create_dir(project.path().join("entities")).expect("entities directory");
    fs::write(
        project.path().join("entities/account.dinoco"),
        r#"import { Session } from "session.dinoco"

model Account {
    id       String    @id
    sessions Session[] @relation(fields: [id], references: [account_id])
}
"#,
    )
    .expect("account schema");
    fs::write(
        project.path().join("entities/session.dinoco"),
        r#"import { Account } from "account.dinoco"

model Session {
    id         String  @id
    account_id String
    account    Account? @relation(fields: [account_id], references: [id])
}
"#,
    )
    .expect("session schema");

    let schema = compile_file(&root).expect("circular relation imports should compile");
    let model_names = schema.models().map(|model| model.name.as_str()).collect::<Vec<_>>();

    assert_eq!(model_names.len(), 2);
    assert!(model_names.contains(&"Account"));
    assert!(model_names.contains(&"Session"));
}

#[test]
fn compile_file_rejects_config_outside_the_main_schema() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::write(&root, "import { A } from \"a.dinoco\"\n").expect("root schema");
    fs::write(project.path().join("a.dinoco"), "config { database = \"sqlite\" }\nmodel A { id String @id }\n")
        .expect("imported config");
    let config = compile_file(&root).expect_err("only the main schema may configure the project");
    assert!(config.message.contains("Only `schema.dinoco` may declare a `config` block"), "{config}");
    assert_eq!(config.file.as_deref(), Some("a.dinoco"));
}

#[test]
fn compile_file_reports_both_origins_for_global_duplicate_symbols() {
    let project = tempdir().expect("temp project");
    let root = project.path().join("schema.dinoco");
    fs::write(&root, "import { MarkerA } from \"a.dinoco\"\nimport { MarkerB } from \"b.dinoco\"\n")
        .expect("root schema");
    fs::write(project.path().join("a.dinoco"), "model User { id String @id }\nenum MarkerA { yes }\n")
        .expect("a schema");
    fs::write(project.path().join("b.dinoco"), "\nmodel User { id String @id }\nenum MarkerB { yes }\n")
        .expect("b schema");

    let error = compile_file(&root).expect_err("global duplicate declarations must fail");

    assert!(error.message.contains("Symbol `User` is declared more than once"), "{error}");
    assert_eq!(error.file.as_deref(), Some("b.dinoco"));
    assert_eq!(error.line, 2);
    assert_eq!(error.related.len(), 1);
    assert_eq!(error.related[0].file, "a.dinoco");
    assert_eq!(error.related[0].line, 1);
}

#[test]
fn compile_file_only_accepts_schema_dinoco_as_the_entrypoint() {
    let project = tempdir().expect("temp project");
    let path = project.path().join("main.dinoco");
    fs::write(&path, "model User { id String @id }\n").expect("schema");

    let error = compile_file(&path).expect_err("the entrypoint name is fixed");
    assert!(error.message.contains("must be named `schema.dinoco`"), "{error}");
}

#[test]
fn parser_preserves_origins_for_imports_enums_models_fields_and_relations() {
    let schema = parse(
        r#"import { Account } from "account.dinoco"
config {
    with_logger = true
}
enum Status { active }
model Business {
    id      String  @id
    account Account? @relation(fields: [id], references: [id])
}
"#,
    )
    .expect("syntax and config should parse");

    let import = schema.imports().next().expect("import");
    assert_eq!((import.origin.file.as_str(), import.origin.line, import.origin.column), ("schema.dinoco", 1, 1));
    let config = schema.config().expect("config");
    assert_eq!((config.entries[0].origin.file.as_str(), config.entries[0].origin.line), ("schema.dinoco", 3));
    let status = schema.enums().next().expect("enum");
    assert_eq!((status.origin.file.as_str(), status.origin.line), ("schema.dinoco", 5));
    let business = schema.models().next().expect("model");
    assert_eq!((business.origin.file.as_str(), business.origin.line), ("schema.dinoco", 6));
    let account = business.fields.iter().find(|field| field.name == "account").expect("relation field");
    assert_eq!((account.origin.file.as_str(), account.origin.line, account.origin.column), ("schema.dinoco", 8, 5));
    let relation = account.attributes.iter().find(|attribute| attribute.name == "relation").expect("relation");
    assert_eq!((relation.origin.file.as_str(), relation.origin.line), ("schema.dinoco", 8));
}

#[test]
fn compile_rejects_the_removed_custom_derives_key_with_a_pointer_to_transform_rs() {
    let error = compile(
        r#"config {
    custom_derives = [{ into = "enum" derive = "X" import = "use x::X;" }]
}
"#,
    )
    .expect_err("custom_derives was removed");

    assert!(error.message.contains("custom_derives"), "{error}");
    assert!(error.message.contains("dinoco/transform.rs"), "{error}");
    assert_eq!(error.file.as_deref(), Some("schema.dinoco"));
    assert_eq!(error.line, 2);
}

#[test]
fn compile_rejects_the_removed_migration_engine_and_query_mode_keys() {
    for (entry, expected) in [
        ("migration_engine = \"manual\"", "migrations are always generated from schema.dinoco"),
        ("migration_engine = \"automatic\"", "migrations are always generated from schema.dinoco"),
        ("query_mode = \"single_query\"", "removed together with `find_batch(...)`"),
    ] {
        let error =
            compile(&format!("config {{ database = \"sqlite\" database_url = env(\"DATABASE_URL\") {entry} }}\n"))
                .expect_err("removed config key");
        assert!(
            error.message.contains(&format!("`config.{}` was removed", entry.split(' ').next().unwrap())),
            "{error}"
        );
        assert!(error.message.contains(expected), "{error}");
    }

    let error = compile(
        r#"config {
            workspace {
                dev { database = "sqlite" database_url = env("DEV_DATABASE_URL") migration_engine = "manual" }
            }
        }
        "#,
    )
    .expect_err("removed config key inside a workspace");
    assert!(error.message.contains("`config.workspace.dev.migration_engine` was removed"), "{error}");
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
            config {
                database = "postgresql"
                database_url = env("DATABASE_URL")
                read_replicas = [env("DATABASE_URL"), env("READ_DATABASE_URL")]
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

    assert_eq!(schema.config().expect("config").entries.len(), 3);
    assert_eq!(schema.enums().count(), 1);
    assert_eq!(schema.models().count(), 2);

    let token = schema.models().find(|model| model.name == "Token").expect("token");
    let user = token.fields.iter().find(|field| field.name == "user").expect("user");
    assert!(user.ty.optional);
    assert!(user.attributes.iter().any(|attribute| attribute.name == "relation"));
}

mod index_conditions {
    use dinoco_compiler::{Condition, ConditionOperator, ConditionValue, Schema, compile};

    const HEADER: &str = r#"
        config {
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

fn watch_schema(config: &str, model_attributes: &str) -> String {
    format!(
        "config {{\n{config}\n}}\n\nmodel Account {{\n    id     String  @id\n    active Boolean\n{model_attributes}\n}}\n"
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
        let schema = compile(&watch_schema(&config, "    @@with_watch_changes")).expect("watched model compiles");
        let account = schema.models().next().expect("model");
        assert!(account.watches_changes());
    }

    // `replication_url` alone, without watched models, is allowed too.
    let schema = compile(&watch_schema(POSTGRES_WATCH_CONFIG, "")).expect("config compiles");
    assert!(!schema.models().next().expect("model").watches_changes());
}

#[test]
fn compile_rejects_watch_changes_without_a_replication_url() {
    let config = r#"
    database = "postgresql"
    database_url = env("DATABASE_URL")
"#;
    let error = compile(&watch_schema(config, "    @@with_watch_changes")).expect_err("needs replication_url");
    assert!(error.message.contains("config.replication_url"), "{}", error.message);
}

#[test]
fn compile_rejects_malformed_watch_changes() {
    let error = compile(&watch_schema(POSTGRES_WATCH_CONFIG, "    @@with_watch_changes(true)")).expect_err("arguments");
    assert!(error.message.contains("takes no arguments"), "{}", error.message);

    let error = compile(&watch_schema(POSTGRES_WATCH_CONFIG, "    @@with_watch_changes<active>")).expect_err("condition");
    assert!(error.message.contains("takes no arguments"), "{}", error.message);

    let error = compile(&watch_schema(POSTGRES_WATCH_CONFIG, "    @@with_watch_changes\n    @@with_watch_changes"))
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
    let error = compile(&watch_schema(config, "")).expect_err("literal url");
    assert!(error.message.contains("replication_url` only accepts env"), "{}", error.message);

    let config = r#"
    database = "postgresql"
    database_url = env("DATABASE_URL")
    replication_url = env("")
"#;
    let error = compile(&watch_schema(config, "")).expect_err("empty env");
    assert!(error.message.contains("cannot be empty"), "{}", error.message);
}

#[test]
fn compile_rejects_watch_changes_on_sqlite_only_schemas() {
    let config = r#"
    database = "sqlite"
    database_url = env("DATABASE_URL")
"#;
    let error = compile(&watch_schema(config, "    @@with_watch_changes")).expect_err("sqlite");
    assert!(error.message.contains("requires PostgreSQL or MySQL"), "{}", error.message);

    let config = r#"
    database = "sqlite"
    database_url = env("DATABASE_URL")
    replication_url = env("REPLICATION_DATABASE_URL")
"#;
    let error = compile(&watch_schema(config, "")).expect_err("sqlite replication url");
    assert!(error.message.contains("supported only for PostgreSQL and MySQL"), "{}", error.message);
}

#[test]
fn compile_checks_watch_changes_per_workspace() {
    // A SQLite workspace needs no replication URL; the PostgreSQL one does.
    let workspaces = |prod_replication: &str| {
        format!(
            r#"
    workspace {{
        dev {{
            database = "sqlite"
            database_url = env("DEV_URL")
        }}
        prod {{
            database = "postgresql"
            database_url = env("PROD_URL")
            {prod_replication}
        }}
    }}
"#
        )
    };
    let schema = compile(&watch_schema(&workspaces("replication_url = env(\"PROD_REPLICATION_URL\")"), "    @@with_watch_changes"))
        .expect("mixed workspaces compile");
    assert!(schema.models().next().expect("model").watches_changes());

    let error = compile(&watch_schema(&workspaces(""), "    @@with_watch_changes")).expect_err("prod lacks it");
    assert!(error.message.contains("config.workspace.prod.replication_url"), "{}", error.message);
}
