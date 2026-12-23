use dinoco_vscode::completion::complete;
use dinoco_vscode::document::DocumentIndex;
use dinoco_vscode::tower_lsp_server::ls_types::{CompletionItem, CompletionResponse, Position};

fn items_at(source: &str, position: Position) -> Vec<CompletionItem> {
    let CompletionResponse::Array(items) = complete(source, &DocumentIndex::new(source), position) else {
        panic!("completion should return an item array");
    };
    items
}

fn labels(items: &[CompletionItem]) -> Vec<&str> {
    items.iter().map(|item| item.label.as_str()).collect()
}

#[test]
fn schema_completion_exposes_standard_and_fulltext_indexes() {
    let source = "model Account {\n    biography String @\n}";
    let index = DocumentIndex::new(source);
    let CompletionResponse::Array(items) = complete(source, &index, Position::new(1, 22)) else {
        panic!("completion should return an item array");
    };

    assert!(items.iter().any(|item| item.label == "@index"));
    assert!(items.iter().any(|item| item.label == "@fulltext"));
    assert!(items.iter().any(|item| item.label == "@updated_at"));
}

#[test]
fn schema_completion_indexes_and_resolves_model_attributes() {
    let source = "model Account {\n    id String @id\n    name String\n    document String\n    @@\n}";
    let index = DocumentIndex::new(source);
    let CompletionResponse::Array(items) = complete(source, &index, Position::new(4, 6)) else {
        panic!("completion should return an item array");
    };
    for label in ["@@ids", "@@uniques", "@@indexes", "@@fulltexts", "@@table_name", "@@with_watch_changes"] {
        assert!(items.iter().any(|item| item.label == label), "missing {label}");
    }

    let source = "model Account {\n    id String @id\n    name String\n    document String\n    @@indexes([\n}";
    let index = DocumentIndex::new(source);
    let CompletionResponse::Array(items) = complete(source, &index, Position::new(4, 15)) else {
        panic!("field completion should return an item array");
    };
    assert!(items.iter().any(|item| item.label == "id"));
    assert!(items.iter().any(|item| item.label == "name"));
    assert!(items.iter().any(|item| item.label == "document"));

    let indexed = DocumentIndex::new(
        "model Account {\n    id String\n    name String\n    @@ids([id, name])\n    @@indexes([name])\n}",
    );
    let account = indexed.model("Account").expect("model");
    assert!(account.attribute("ids").is_some());
    assert!(account.attribute("indexes").is_some());
}

#[test]
fn suggests_target_fields_inside_references() {
    let source = r#"model User { id String @id }
model Token {
    user User? @relation(fields: [user_id], references: [i
    user_id String?
}"#;
    let index = DocumentIndex::new(source);
    let response = complete(source, &index, Position::new(2, 65));
    let CompletionResponse::Array(items) = response else {
        panic!("array response");
    };
    assert!(items.iter().any(|item| item.label == "id"));
}

#[test]
fn suggests_enum_defaults() {
    let source = "enum Role { USER ADMIN }\nmodel User { role Role @default( }";
    let index = DocumentIndex::new(source);
    let cursor = source.lines().nth(1).expect("model line").encode_utf16().count() as u32 - 1;
    let response = complete(source, &index, Position::new(1, cursor));
    let CompletionResponse::Array(items) = response else {
        panic!("array response");
    };
    assert!(items.iter().any(|item| item.label == "USER"));
}

#[test]
fn declarations_of_other_files_participate_in_model_type_completion() {
    let source = "model Account {\n    session \n}";
    let local = DocumentIndex::new(source);
    let others = DocumentIndex::new("model Session { id String @id }\nenum SessionState { ACTIVE EXPIRED }");
    let semantic = local.with_external_declarations(others.blocks);
    let CompletionResponse::Array(items) = complete(source, &semantic, Position::new(1, 12)) else {
        panic!("completion array");
    };

    assert!(items.iter().any(|item| item.label == "Session"));
    assert!(items.iter().any(|item| item.label == "SessionState"));
}

#[test]
fn the_root_of_a_file_offers_databases_workspaces_models_and_enums() {
    let items = items_at("\n", Position::new(0, 0));
    assert_eq!(labels(&items), ["database", "workspace", "model", "enum"]);

    let database = &items[0];
    let snippet = database.insert_text.as_deref().expect("database snippet");
    assert!(snippet.starts_with("database ${1:Main} {"), "{snippet}");
    assert!(snippet.contains("models_folder = \"${4:entities}\""), "{snippet}");
}

#[test]
fn database_blocks_offer_their_settings() {
    let source = "database Main {\n    \n}";
    let items = items_at(source, Position::new(1, 4));
    let labels = labels(&items);

    for label in [
        "database",
        "database_url",
        "models_folder",
        "connection",
        "prefix",
        "replication_url",
        "read_replicas",
        "fallback",
        "transform",
        "snowflake_node_id",
    ] {
        assert!(labels.contains(&label), "missing {label}: {labels:?}");
    }
    for removed in ["with_logger", "min_connection", "max_connection", "imports", "workspace"] {
        assert!(!labels.contains(&removed), "{removed} was removed: {labels:?}");
    }

    let replicas = items.iter().find(|item| item.label == "read_replicas").expect("read_replicas");
    assert!(replicas.insert_text.as_deref().expect("snippet").contains("{ database_url = env("));
}

#[test]
fn database_settings_offer_their_values() {
    let at_end = |source: &str| {
        let line = source.lines().nth(1).expect("setting line");
        items_at(source, Position::new(1, line.encode_utf16().count() as u32))
    };

    let engines = at_end("database Main {\n    database = \n}");
    assert_eq!(labels(&engines), ["postgresql", "mysql", "sqlite"]);
    assert_eq!(engines[0].insert_text.as_deref(), Some("\"postgresql\""));

    let connections = at_end("database Main {\n    connection = \n}");
    assert_eq!(labels(&connections), ["direct", "pgbouncer"]);

    let url = at_end("database Main {\n    replication_url = \n}");
    assert_eq!(url[0].insert_text.as_deref(), Some("env(\"${1:DATABASE_URL}\")"));

    let transform = at_end("database Main {\n    transform = \n}");
    assert_eq!(transform[0].insert_text.as_deref(), Some("{ file_name = \"${1:transform.rs}\" }"));

    assert!(at_end("database Main {\n    models_folder = \n}").is_empty());
}

#[test]
fn the_workspace_block_offers_workspaces_then_their_databases() {
    let source = "database Main {\n    database = \"sqlite\"\n    fallback Standby\n}\ndatabase Standby {\n    database = \"sqlite\"\n}\ndatabase Billing {\n    database = \"sqlite\"\n}\nworkspace {\n    \n}";
    let outside = items_at(source, Position::new(11, 4));
    assert_eq!(labels(&outside), ["workspace"]);

    let source = source.replace("workspace {\n    \n}", "workspace {\n    dev {\n        \n    }\n}");
    let entries = items_at(&source, Position::new(12, 8));
    assert_eq!(labels(&entries), ["database", "with_multi_database", "databases"]);

    let source = source.replace("dev {\n        \n", "dev {\n        databases [\n");
    let databases = items_at(&source, Position::new(12, 19));
    // A fallback only runs in place of its primary, so no workspace lists it.
    assert_eq!(labels(&databases), ["Main", "Billing"]);
}
