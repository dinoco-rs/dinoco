use std::collections::HashSet;
use std::fs;

use dinoco_vscode::diagnostics::{CODE_MISSING_DATABASE, CODE_UNKNOWN_TYPE, analyze_models, analyze_schema};
use dinoco_vscode::document::DocumentIndex;
use dinoco_vscode::tower_lsp_server::ls_types::{Diagnostic, NumberOrString, Position, Range};
use tempfile::tempdir;

fn schema(source: &str) -> Vec<Diagnostic> {
    analyze_schema(source, &DocumentIndex::new(source), None)
}

fn models(source: &str) -> Vec<Diagnostic> {
    analyze_models(source, &DocumentIndex::new(source))
}

fn codes(diagnostics: &[Diagnostic]) -> HashSet<&str> {
    diagnostics
        .iter()
        .filter_map(|item| match &item.code {
            Some(NumberOrString::String(code)) => Some(code.as_str()),
            _ => None,
        })
        .collect()
}

fn find<'a>(diagnostics: &'a [Diagnostic], code: &str) -> Option<&'a Diagnostic> {
    diagnostics.iter().find(|item| item.code == Some(NumberOrString::String(code.into())))
}

const PROJECT: &str = r#"database Main {
    database      = "postgresql"
    database_url  = env("DATABASE_URL")
    models_folder = "entities"
    fallback      Standby
}

database Standby {
    database     = "postgresql"
    database_url = env("STANDBY_DATABASE_URL")
}

database Billing {
    database      = "mysql"
    database_url  = env("BILLING_DATABASE_URL")
    models_folder = "billing"
    prefix        = "billing"
}

workspace {
    dev {
        database Main
    }
    prod {
        with_multi_database true
        databases [Main, Billing]
    }
}
"#;

#[test]
fn schema_dinoco_accepts_databases_fallbacks_and_workspaces() {
    let diagnostics = schema(PROJECT);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn schema_dinoco_needs_a_database() {
    let diagnostics = schema("# nothing declared yet\n");
    let missing = find(&diagnostics, CODE_MISSING_DATABASE).expect("missing database");
    assert_eq!(missing.range, Range::new(Position::new(0, 0), Position::new(0, 0)));
}

#[test]
fn schema_dinoco_points_config_blocks_at_database_blocks() {
    let source = "config {\n    database = \"sqlite\"\n    database_url = env(\"DATABASE_URL\")\n}\n";
    let diagnostics = schema(source);

    let legacy = find(&diagnostics, "dinoco.legacyConfig").expect("legacy config");
    assert_eq!(legacy.range, Range::new(Position::new(0, 0), Position::new(0, 6)));
    assert!(legacy.message.contains("database Name { ... }"), "{}", legacy.message);
    // A `config` block still counts as a database, so no second error.
    assert!(find(&diagnostics, CODE_MISSING_DATABASE).is_none(), "{diagnostics:#?}");
}

#[test]
fn schema_dinoco_reports_models_and_enums_declared_in_it() {
    let source = format!("{PROJECT}\nenum Role {{ USER }}\n\nmodel User {{\n    id String @id\n}}\n");
    let diagnostics = schema(&source);

    let misplaced = diagnostics
        .iter()
        .filter(|item| item.code == Some(NumberOrString::String("dinoco.misplacedBlock".into())))
        .map(|item| item.message.as_str())
        .collect::<Vec<_>>();
    assert_eq!(misplaced.len(), 2, "{diagnostics:#?}");
    assert!(misplaced.iter().any(|message| message.starts_with("Enum `Role` belongs in a database's models_folder")));
    assert!(misplaced.iter().any(|message| message.starts_with("Model `User` belongs in a database's models_folder")));
}

#[test]
fn schema_dinoco_runs_the_compiler_checks_of_the_cli() {
    let cases = [
        (
            "database Main {\n    database = \"sqlite\"\n    database_url = env(\"DATABASE_URL\")\n    models_folder = \"entities\"\n    with_logger = true\n}\n",
            "moved out of the schema",
            4,
        ),
        (
            "database Main {\n    database = \"postgresql\"\n    database_url = \"postgres://inline\"\n    models_folder = \"entities\"\n}\n",
            "only accepts `env(\"NAME\")`",
            2,
        ),
        (
            "database Main {\n    database = \"sqlite\"\n    database_url = env(\"DATABASE_URL\")\n    models_folder = \"models\"\n}\n",
            "dinoco/models/",
            3,
        ),
        (
            "database Main {\n    database = \"sqlite\"\n    database_url = env(\"DATABASE_URL\")\n    models_folder = \"entities\"\n}\n\nworkspace {\n    dev {\n        database Missing\n    }\n}\n",
            "Missing",
            8,
        ),
    ];

    for (source, message, line) in cases {
        let diagnostics = schema(source);
        let error = find(&diagnostics, "dinoco.schema").unwrap_or_else(|| panic!("no schema error: {diagnostics:#?}"));
        assert!(error.message.contains(message), "{message:?} not in {:?}", error.message);
        assert_eq!(error.range.start.line, line, "{source}");
    }
}

#[test]
fn schema_dinoco_checks_that_each_models_folder_exists() {
    let project = tempdir().expect("project");
    let source = "database Main {\n    database = \"sqlite\"\n    database_url = env(\"DATABASE_URL\")\n    models_folder = \"entities\"\n}\n";
    let index = DocumentIndex::new(source);

    let diagnostics = analyze_schema(source, &index, Some(project.path()));
    let error = find(&diagnostics, "dinoco.schema").expect("missing folder");
    assert!(error.message.contains("The models_folder `entities`"), "{}", error.message);

    fs::create_dir(project.path().join("entities")).expect("entities");
    let diagnostics = analyze_schema(source, &index, Some(project.path()));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn schema_dinoco_reports_syntax_errors_alone() {
    let diagnostics = schema("database Main {\n    database = \n");
    assert_eq!(codes(&diagnostics), HashSet::from(["dinoco.syntax"]), "{diagnostics:#?}");
}

#[test]
fn models_files_report_blocks_that_belong_in_schema_dinoco() {
    let source = r#"database Main {
    database = "sqlite"
    database_url = env("DATABASE_URL")
}
workspace {
    dev {
        database Main
    }
}
config {}
model Account {
    id String @id
}
"#;
    let diagnostics = models(source);
    let misplaced = diagnostics
        .iter()
        .filter(|item| item.code == Some(NumberOrString::String("dinoco.misplacedBlock".into())))
        .map(|item| (item.range.start.line, item.message.as_str()))
        .collect::<Vec<_>>();

    assert_eq!(
        misplaced,
        [
            (0, "`database` blocks belong in schema.dinoco."),
            (4, "The `workspace` block belongs in schema.dinoco."),
            (
                9,
                "`config { ... }` was removed in v3: declare the database in schema.dinoco with `database Name { ... }`."
            ),
        ],
        "{diagnostics:#?}"
    );
}

#[test]
fn models_files_report_removed_imports() {
    let source = "import { Account } from \"account.dinoco\"\nmodel Session {\n    id String @id\n}\n";
    let diagnostics = models(source);

    let import = find(&diagnostics, "dinoco.removedImport").expect("removed import");
    assert_eq!(import.range.start, Position::new(0, 0));
    assert!(import.message.contains("shares one scope"), "{}", import.message);
}

#[test]
fn models_files_see_the_types_of_the_other_files_of_their_folder() {
    let source = r#"model Dashboard {
    id         String   @id
    status     Status
    account_id String?
    account    Account? @relation(fields: [account_id], references: [id])
}
"#;
    let alone = models(source);
    assert!(codes(&alone).contains(CODE_UNKNOWN_TYPE), "{alone:#?}");

    let others = DocumentIndex::new(
        "enum Status { ACTIVE }\nmodel Account {\n    id String @id\n    dashboards Dashboard[]\n}\n",
    );
    let index = DocumentIndex::new(source).with_external_declarations(others.blocks);
    let diagnostics = analyze_models(source, &index);
    assert!(
        !codes(&diagnostics).iter().any(|code| *code == CODE_UNKNOWN_TYPE || *code == "dinoco.invalidRelationTarget"),
        "{diagnostics:#?}"
    );
}

#[test]
fn models_files_report_duplicate_types() {
    let diagnostics = models("model Account {\n    id String @id\n}\nenum Account { A }\n");
    assert!(codes(&diagnostics).contains("dinoco.duplicateType"), "{diagnostics:#?}");
}

#[test]
fn reports_missing_and_multiple_primary_keys() {
    let diagnostics = models("model Account {\n    email String\n}");
    assert!(codes(&diagnostics).contains("dinoco.missingPrimaryKey"), "{diagnostics:#?}");

    let diagnostics = models("model Account {\n    id String @id\n    legacy String @id\n}");
    assert!(codes(&diagnostics).contains("dinoco.multiplePrimaryKeys"), "{diagnostics:#?}");
}

#[test]
fn reports_ambiguous_repeated_relations() {
    let source = r#"model User { id String @id posts Post[] comments Post[] }
        model Post {
            id String @id
            author User? @relation(fields: [author_id], references: [id])
            author_id String?
            editor User? @relation(fields: [editor_id], references: [id])
            editor_id String?
        }"#;
    let diagnostics = models(source);
    assert!(codes(&diagnostics).contains("dinoco.ambiguousRelation"), "{diagnostics:#?}");
}

#[test]
fn reports_a_missing_opposite_relation_at_its_field() {
    let source = r#"model Account {
            id       Integer @id
            business Business[]
        }
        model Business {
            id Integer @id
        }"#;
    let diagnostics = models(source);

    let relation = find(&diagnostics, "dinoco.missingOppositeRelation").expect("opposite relation diagnostic");
    assert_eq!(relation.range.start.line, 2);
    assert!(relation.message.contains("Account.business"), "{}", relation.message);
}

#[test]
fn reports_relation_key_ownership_and_cardinality_problems() {
    let source = r#"model User {
            id      Integer @id
            profile Profile?
            posts   Post[]
        }
        model Profile {
            id      Integer @id
            user_id Integer?
            user    User? @relation(fields: [user_id], references: [id])
        }
        model Post {
            id      Integer @id
            user_id Integer?
            user    User @relation(fields: [user_id], references: [id])
        }"#;
    let diagnostics = models(source);
    let codes = codes(&diagnostics);

    assert!(codes.contains("dinoco.oneToOneRequiresUnique"), "{diagnostics:#?}");
    assert!(codes.contains("dinoco.singularRelationMustBeOptional"), "{diagnostics:#?}");
}

#[test]
fn reports_unmaterializable_composite_relation_uniqueness() {
    let source = r#"model User {
            tenant Integer @unique
            id     Integer @unique
            detail Detail?
        }
        model Detail {
            id        Integer @id
            tenant_id Integer
            user_id   Integer
            user      User? @unique @relation(fields: [tenant_id, user_id], references: [tenant, id])
        }"#;
    let diagnostics = models(source);
    let item = find(&diagnostics, "dinoco.compositeRelationUnique").expect("composite uniqueness diagnostic");
    assert!(item.message.contains("Detail.user"), "{}", item.message);
}

#[test]
fn reports_invalid_inverse_mapping_and_inverse_actions() {
    let source = r#"model User {
            id     Integer @id
            legacy Integer @unique
            posts  Post[] @relation(fields: [legacy], references: [user_id], onDelete: Cascade)
        }
        model Post {
            id      Integer @id
            user_id Integer
            user    User? @relation(fields: [user_id], references: [id])
        }"#;
    let diagnostics = models(source);
    let codes = codes(&diagnostics);

    assert!(codes.contains("dinoco.invalidInverseRelationKeys"), "{diagnostics:#?}");
    assert!(codes.contains("dinoco.referentialOptionOnInverse"), "{diagnostics:#?}");
}

#[test]
fn partial_indexes_are_clean_but_are_no_relation_keys() {
    let clean = r#"model Account {
    id         String    @id
    email      String?   @unique<email != null>
    deleted_at DateTime?
    slug       String

    @@uniques<deleted_at == null>([slug])
}
"#;
    let diagnostics = models(clean);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let one_to_one = r#"model User {
    id      String   @id
    profile Profile?
}

model Profile {
    id      String @id
    user_id String @unique<user_id != "">
    user    User?  @relation(fields: [user_id], references: [id])
}
"#;
    let diagnostics = models(one_to_one);
    assert!(codes(&diagnostics).contains("dinoco.oneToOneRequiresUnique"), "{diagnostics:#?}");
}
