use dinoco_formatter::FormatterConfig;

fn sample_schema_with_relation() -> &'static str {
    r#"
model AdminAccount {
    id String @id @default(uuid())
    email String
    password String

    tokens AdminToken[]
}

model AdminToken {
    id         String @id
    account_id String?
    account    AdminAccount? @relation(fields: [account_id], references: [id], onDelete: Cascade, onUpdate: Cascade)
}
"#
}

#[test]
fn formatter_returns_stable_canonical_schema() {
    let raw = r#"
model User{
id String @id @default(uuid())
email String
}

enum OfficeType{admin member}
"#;

    let once = dinoco_formatter::format_from_raw(raw).expect("format once");
    let twice = dinoco_formatter::format_from_raw(&once).expect("format twice");

    assert_eq!(once, twice);
    assert!(once.contains("model User {"));
    assert!(once.contains("enum OfficeType {"));
    assert!(once.ends_with('\n'));
}

#[test]
fn formatter_keeps_env_urls_readable() {
    let raw = r#"
config {
database = "postgresql"
database_url = env("DATABASE_URL")
read_replicas = [env("DATABASE_REPLICA_URL")]
}
"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format");

    assert!(formatted.contains("database_url"));
    assert!(formatted.contains("env(\"DATABASE_URL\")"));
    assert!(formatted.contains("read_replicas = ["));
    assert!(formatted.contains("env(\"DATABASE_REPLICA_URL\")"));
}

#[test]
fn formatter_formats_logger_and_pool_sizes() {
    let formatted = dinoco_formatter::format_from_raw(
        r#"config { database="postgresql" database_url=env("DATABASE_URL") with_logger=true min_connection=2 max_connection=10 }"#,
    )
    .expect("format config values");

    assert!(formatted.contains("with_logger    = true"));
    assert!(formatted.contains("min_connection = 2"));
    assert!(formatted.contains("max_connection = 10"));
    assert_eq!(formatted, dinoco_formatter::format_from_raw(&formatted).expect("format must be stable"));
}

#[test]
fn formatter_formats_workspace_configs() {
    let raw = r#"
config { workspace { dev { database="sqlite" database_url=env("DEV_DATABASE_URL") } prod { database="postgresql" database_url=env("PROD_DATABASE_URL") } } }
"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format workspaces");

    assert_eq!(
        formatted,
        r#"config {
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
"#
    );
    assert_eq!(formatted, dinoco_formatter::format_from_raw(&formatted).expect("workspace format is stable"));
}

#[test]
fn formatter_aligns_types_inside_each_contiguous_field_group() {
    let raw = r#"
model Teste {
id String @id

document String
email String
}
"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format");

    assert_eq!(
        formatted,
        r#"model Teste {
    id  String  @id

    document  String
    email     String
}
"#
    );
}

#[test]
fn formatter_does_not_use_a_later_group_to_pad_an_earlier_group() {
    let raw = r#"
model Teste {
id String @id
name String

very_long_document String @unique
email String @default("test@example.com")
}
"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format");

    assert_eq!(
        formatted,
        r#"model Teste {
    id    String  @id
    name  String

    very_long_document  String  @unique
    email               String  @default("test@example.com")
}
"#
    );
}

#[test]
fn formatter_is_idempotent_with_multiple_field_groups() {
    let raw = r#"
model Teste {
id String @id


document String
email String
}
"#;

    let once = dinoco_formatter::format_from_raw(raw).expect("format once");
    let twice = dinoco_formatter::format_from_raw(&once).expect("format twice");

    assert_eq!(once, twice);
    assert_eq!(once.matches("\n\n").count(), 1);
}

#[test]
fn formatter_moves_model_attributes_after_all_fields() {
    let raw = r#"
model Article {
@@indexes([tenantId,id])
tenantId String
@@fulltexts([title,body])
id String
title String
@@uniques([tenantId,id])
body String?
@@ids([tenantId,id])
}
"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format model attributes");
    let body_position = formatted.find("body").expect("body");
    let ids_position = formatted.find("@@ids").expect("@@ids");
    let uniques_position = formatted.find("@@uniques").expect("@@uniques");
    let indexes_position = formatted.find("@@indexes").expect("@@indexes");
    let fulltexts_position = formatted.find("@@fulltexts").expect("@@fulltexts");

    assert!(body_position < indexes_position);
    assert!(body_position < fulltexts_position);
    assert!(body_position < uniques_position);
    assert!(body_position < ids_position);
    assert!(formatted.contains("\n\n    @@indexes([tenantId, id])"));
    assert_eq!(formatted, dinoco_formatter::format_from_raw(&formatted).expect("idempotent format"));
}

#[test]
fn formatter_groups_short_imports_and_wraps_long_imports() {
    let raw = r#"import { FeeGroup } from "../fees.dinoco"


import { CdnDocument } from "../../shared/cdn.dinoco"

import { BusinessAccess, BusinessOffice, BusinessPermission, BusinessPermissionGroup, BusinessReview, BusinessDraft } from "./sharing.dinoco"


model Example { id Integer @id }
"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format imports");

    assert!(formatted.starts_with(
        "import { FeeGroup } from \"../fees.dinoco\"\nimport { CdnDocument } from \"../../shared/cdn.dinoco\"\nimport {\n"
    ));
    assert!(formatted.contains(
        "    BusinessPermissionGroup,\n    BusinessReview,\n    BusinessDraft,\n} from \"./sharing.dinoco\"\n\nmodel Example"
    ));
    assert_eq!(formatted, dinoco_formatter::format_from_raw(&formatted).expect("imports are idempotent"));
}

#[test]
fn formatter_preserves_hash_and_slash_comments() {
    let raw = r#"# declarations used by the API
import { Status } from "../shared/status.dinoco" // keep the relative path

// hierarchical records
model Topic {
    # stable identifier
    id Integer @id // generated externally

    // optional label
    label String?
}

# end of schema
"#;

    let once = dinoco_formatter::format_from_raw(raw).expect("format comments");
    let twice = dinoco_formatter::format_from_raw(&once).expect("format comments twice");

    for comment in [
        "# declarations used by the API",
        "// keep the relative path",
        "// hierarchical records",
        "# stable identifier",
        "// generated externally",
        "// optional label",
        "# end of schema",
    ] {
        assert_eq!(once.matches(comment).count(), 1, "{once}");
    }
    assert_eq!(once, twice);
}

#[test]
fn formatter_is_idempotent_across_width_and_indent_combinations() {
    let raw = sample_schema_with_relation();
    let configs = [
        FormatterConfig { use_tabs: false, max_width: 80, indent_width: 4, ..FormatterConfig::default() },
        FormatterConfig { use_tabs: false, max_width: 120, indent_width: 4, ..FormatterConfig::default() },
        FormatterConfig { use_tabs: true, max_width: 80, indent_width: 4, ..FormatterConfig::default() },
        FormatterConfig { use_tabs: true, max_width: 120, indent_width: 4, ..FormatterConfig::default() },
        FormatterConfig { use_tabs: false, max_width: 100, indent_width: 2, ..FormatterConfig::default() },
        FormatterConfig { use_tabs: false, max_width: 100, indent_width: 4, ..FormatterConfig::default() },
    ];

    for config in configs {
        let once = dinoco_formatter::format_from_raw_with_config(raw, &config).expect("format once");
        let twice = dinoco_formatter::format_from_raw_with_config(&once, &config).expect("format twice");
        assert_eq!(once, twice, "formatter is not idempotent for {config:?}");
    }
}

#[test]
fn formatter_uses_tabs_for_indentation_when_configured() {
    let raw = "model Simple {\n    id Integer @id\n}\n";
    let config = FormatterConfig { use_tabs: true, ..FormatterConfig::default() };

    let formatted = dinoco_formatter::format_from_raw_with_config(raw, &config).expect("format with tabs");

    assert!(formatted.contains("\tid"));
    assert!(!formatted.contains("    id"));
}

#[test]
fn formatter_wraps_long_relation_attribute_at_max_width() {
    let raw = sample_schema_with_relation();
    let config = FormatterConfig { max_width: 60, ..FormatterConfig::default() };

    let formatted = dinoco_formatter::format_from_raw_with_config(raw, &config).expect("format");

    assert!(formatted.contains("@relation(\n"));
    assert!(formatted.contains("fields: [account_id],\n"));
    assert!(formatted.contains("references: [id],\n"));
    assert!(formatted.contains("onDelete: Cascade,\n"));
    assert!(formatted.contains("onUpdate: Cascade,\n"));
    assert_eq!(
        formatted,
        dinoco_formatter::format_from_raw_with_config(&formatted, &config).expect("wrapped relation is idempotent")
    );
}

#[test]
fn formatter_keeps_relation_attribute_inline_within_max_width() {
    let raw = sample_schema_with_relation();
    let config = FormatterConfig { max_width: 120, ..FormatterConfig::default() };

    let formatted = dinoco_formatter::format_from_raw_with_config(raw, &config).expect("format");

    assert!(
        formatted.contains("@relation(fields: [account_id], references: [id], onDelete: Cascade, onUpdate: Cascade)")
    );
    assert!(!formatted.contains("@relation(\n"));
}

#[test]
fn formatter_strip_comments_removes_all_comments() {
    let raw = r#"# leading comment
import { Status } from "../shared/status.dinoco" // keep the relative path

model Topic {
    # stable identifier
    id Integer @id // generated externally
}
"#;
    let config = FormatterConfig { strip_comments: true, ..FormatterConfig::default() };

    let formatted = dinoco_formatter::format_fragment_from_raw_with_config(raw, &config).expect("format");

    assert!(!formatted.contains('#'));
    assert!(!formatted.contains("//"));
    assert_eq!(
        formatted,
        dinoco_formatter::format_fragment_from_raw_with_config(&formatted, &config)
            .expect("comment stripping is idempotent")
    );
}

#[test]
fn formatter_keeps_updated_at_attributes() {
    let raw = "model Article{\nid String @id\nupdated_at DateTime @updated_at @default(now())\ntouched_on Date? @default(now()) @updated_at\n}\n";
    let formatted = dinoco_formatter::format_from_raw(raw).expect("format");

    assert!(formatted.contains("updated_at  DateTime  @updated_at @default(now())"), "{formatted}");
    assert!(formatted.contains("touched_on  Date?     @default(now()) @updated_at"), "{formatted}");
    assert_eq!(dinoco_formatter::format_from_raw(&formatted).expect("format again"), formatted);
    dinoco_compiler::compile(&formatted).expect("formatted schema compiles");
}

#[test]
fn formats_schema() {
    let raw = r#"config{database="postgresql" database_url=env("DATABASE_URL") read_replicas=[env("A"),env("B")]}enum Status{Active Pending}model User{id String @id @default(uuid())email String tokens Token[]}model Token{id String @id @default(uuid())user User? @relation(fields:[user_id],references:[id],onDelete:Cascade)user_id String?}"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format");

    assert!(formatted.contains("config {\n"));
    assert!(formatted.contains("read_replicas = [\n"));
    assert!(formatted.contains("enum Status {\n"));
    assert!(formatted.contains("model User {\n"));
    assert!(formatted.contains("@relation(fields: [user_id], references: [id], onDelete: Cascade)"));
}

#[test]
fn formats_imports_and_object_values_without_resolving_files() {
    let raw = r#"import{BusinessStatus,AccountType}from"./shared/enums.dinoco"config{imports=["models.dinoco","enums.dinoco"] extras=[{into="enum" derive="ZodSchema" import="use zod_rs::prelude::*"}]}"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format");

    assert!(formatted.contains("import { BusinessStatus, AccountType } from \"./shared/enums.dinoco\""));
    assert!(formatted.contains("imports = ["));
    assert!(formatted.contains("\"models.dinoco\","));
    assert!(formatted.contains("extras  = ["));
    assert!(formatted.contains("into = \"enum\""));
    assert!(formatted.contains("derive = \"ZodSchema\""));
    assert!(formatted.contains("import = \"use zod_rs::prelude::*\""));
}

#[test]
fn formats_imported_snowflake_models_without_project_config() {
    let raw = "model Account{id Integer @id @default(snowflake())}";

    let formatted = dinoco_formatter::format_fragment_from_raw_with_config(raw, &FormatterConfig::default())
        .expect("format fragment");

    assert!(formatted.contains("@default(snowflake())"));
}

#[test]
fn preserves_single_model_field_group_separator() {
    let raw = r#"model AdminAccount {
    id String @id @default(uuid())
    email String
    password String

    tokens AdminToken[]
}

model AdminToken {
    id         String @id
    account_id String?
    account    AdminAccount? @relation(fields: [account_id], references: [id])
}"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format");

    assert!(formatted.contains("password  String\n\n    tokens"));
}

#[test]
fn collapses_multiple_model_field_group_separators() {
    let raw = r#"model AdminAccount {
    id String @id @default(uuid())
    email String
    password String



    tokens AdminToken[]
}

model AdminToken {
    id         String @id
    account_id String?
    account    AdminAccount? @relation(fields: [account_id], references: [id])
}"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format");

    assert!(formatted.contains("password  String\n\n    tokens"));
    assert!(!formatted.contains("password  String\n\n\n"));
}

#[test]
fn does_not_add_model_field_group_separator() {
    let raw = r#"model AdminAccount {
    id String @id @default(uuid())
    email String
    password String
    tokens AdminToken[]
}

model AdminToken {
    id         String @id
    account_id String?
    account    AdminAccount? @relation(fields: [account_id], references: [id])
}"#;

    let formatted = dinoco_formatter::format_from_raw(raw).expect("format");

    assert!(formatted.contains("password  String\n    tokens"));
    assert!(!formatted.contains("password  String\n\n    tokens"));
}

#[test]
fn formatter_writes_index_conditions_canonically() {
    let raw = r#"
enum Plan{FREE PRO}
model Account{
id String @id
email String? @unique<email!=null>
handle String? @index<(handle!=null)&&handle!="a\"b">(map:"handle_key")
plan Plan
archived Boolean
@@uniques<!archived||(plan==PRO&&!(email==null))>([email,handle])
@@indexes<((archived))>([plan])
}
"#;

    let once = dinoco_formatter::format_from_raw(raw).expect("format once");
    let twice = dinoco_formatter::format_from_raw(&once).expect("format twice");

    assert_eq!(once, twice);
    assert!(once.contains("@unique<email != null>"), "{once}");
    assert!(once.contains(r#"@index<handle != null && handle != "a\"b">(map: "handle_key")"#), "{once}");
    assert!(once.contains("@@uniques<!archived || plan == PRO && !(email == null)>([email, handle])"), "{once}");
    assert!(once.contains("@@indexes<archived>([plan])"), "{once}");
}

#[test]
fn formatter_keeps_watch_changes_and_the_replication_url() {
    let raw = r#"
config {
database = "postgresql"
database_url = env("DATABASE_URL")
replication_url = env("REPLICATION_DATABASE_URL")
}

model Account{
id String @id
@@with_watch_changes
}
"#;
    let once = dinoco_formatter::format_from_raw(raw).expect("format once");
    assert_eq!(once, dinoco_formatter::format_from_raw(&once).expect("format twice"));
    assert!(once.contains("replication_url = env(\"REPLICATION_DATABASE_URL\")"), "{once}");
    assert!(once.contains("    @@with_watch_changes\n}"), "{once}");
}
