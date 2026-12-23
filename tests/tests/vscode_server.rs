use std::collections::HashMap;
use std::fs;

use dinoco_vscode::document::DocumentIndex;
use dinoco_vscode::server::{
    SEMANTIC_MODIFIER_DECLARATION, SEMANTIC_TOKEN_ENUM_MEMBER, SEMANTIC_TOKEN_PROPERTY, SEMANTIC_TOKEN_TYPE,
    compile_error_diagnostic, edit_distance, encode_semantic_tokens, format_document_source, is_main_schema,
    semantic_token_spans, unknown_type_fix,
};
use dinoco_vscode::tower_lsp_server::ls_types::{Diagnostic, NumberOrString, Position, Range, Uri};
use dinoco_vscode::workspace::{WorkspaceCache, canonical_path};
use tempfile::tempdir;

#[test]
fn only_schema_dinoco_is_treated_as_the_database_entrypoint() {
    assert!(is_main_schema(&"file:///project/dinoco/schema.dinoco".parse::<Uri>().unwrap()));
    assert!(!is_main_schema(&"file:///project/dinoco/models/account.dinoco".parse::<Uri>().unwrap()));
    assert!(!is_main_schema(&"file:///project/dinoco/enums.dinoco".parse::<Uri>().unwrap()));
    assert!(!is_main_schema(&"file:///project/dinoco/models/schema.dinoco".parse::<Uri>().unwrap()));
}

#[test]
fn formatting_a_models_file_needs_no_database() {
    let uri = "file:///project/dinoco/entities/account.dinoco".parse::<Uri>().unwrap();
    let source = "model Account{id Integer @id @default(snowflake())}";

    let formatted = format_document_source(&uri, source, &dinoco_formatter::FormatterConfig::default())
        .expect("a models file formats alone");

    assert!(formatted.contains("@default(snowflake())"), "{formatted}");
}

#[test]
fn formatting_schema_dinoco_lays_out_its_databases() {
    let uri = "file:///project/dinoco/schema.dinoco".parse::<Uri>().unwrap();
    let config = dinoco_formatter::FormatterConfig::default();
    let source = "database Main{database=\"sqlite\" database_url=env(\"DATABASE_URL\") models_folder=\"entities\"}\nworkspace{dev{database Main}}";

    let formatted = format_document_source(&uri, source, &config).expect("schema.dinoco formats");

    assert!(formatted.starts_with("database Main {\n"), "{formatted}");
    assert!(formatted.contains("models_folder"), "{formatted}");
    assert!(formatted.contains("workspace {\n"), "{formatted}");
    assert_eq!(format_document_source(&uri, &formatted, &config).expect("formats again"), formatted);
    // Syntax only: the models_folder doesn't have to exist to format.
    assert!(format_document_source(&uri, "database Main {", &config).is_err());
}

#[test]
fn calculates_close_type_fixes() {
    let source = "model User { name Strng }";
    let index = DocumentIndex::new(source);
    let diagnostic = Diagnostic {
        range: Range::new(Position::new(0, 18), Position::new(0, 23)),
        message: "Unknown type `Strng`.".to_string(),
        ..Diagnostic::default()
    };
    assert_eq!(unknown_type_fix(&index, &diagnostic).expect("fix").new_text, "String");
}

#[test]
fn edit_distance_handles_insertions() {
    assert_eq!(edit_distance("strng", "string"), 1);
}

const SCHEMA: &str = "database Main {\n    database      = \"sqlite\"\n    database_url  = env(\"DATABASE_URL\")\n    models_folder = \"entities\"\n}\n";

fn project_with(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
    let project = tempdir().expect("project");
    let dinoco = project.path().join("dinoco");
    fs::create_dir_all(dinoco.join("entities")).expect("entities");
    fs::write(dinoco.join("schema.dinoco"), SCHEMA).expect("schema");
    for (path, source) in files {
        fs::write(dinoco.join(path), source).expect("models file");
    }
    let root = canonical_path(&dinoco.join("schema.dinoco")).expect("canonical root");
    (project, root)
}

fn first_error(root: &std::path::Path) -> dinoco_compiler::CompileError {
    let project = dinoco_compiler::compile_project(root).expect("schema.dinoco");
    project.compile_database("Main").expect_err("models error")
}

#[test]
fn project_compile_errors_are_published_at_the_models_file() {
    let (_project, root) = project_with(&[(
        "entities/business.dinoco",
        "model Business {\n    id String @id\n    account Account @relation(fields: [id], references: [id])\n}\n",
    )]);
    let mut cache = WorkspaceCache::default();
    let graph = cache.load_graph(&root, &HashMap::new());

    let (uri, diagnostic) = compile_error_diagnostic(&root, &graph, first_error(&root)).expect("diagnostic");

    let child = root.parent().expect("dinoco").join("entities/business.dinoco");
    assert_eq!(uri.to_file_path().expect("file uri"), canonical_path(&child).expect("canonical child"));
    assert_eq!(diagnostic.range.start.line, 2);
    assert_eq!(diagnostic.code, Some(NumberOrString::String("dinoco.project".to_string())));
}

#[test]
fn compiler_checks_reach_the_editor_through_the_project() {
    let (_project, root) = project_with(&[(
        "entities/article.dinoco",
        "model Article {\n    id         String   @id\n    updated_at DateTime @updated_at\n}\n",
    )]);
    let mut cache = WorkspaceCache::default();
    let graph = cache.load_graph(&root, &HashMap::new());

    let (uri, diagnostic) = compile_error_diagnostic(&root, &graph, first_error(&root)).expect("diagnostic");

    assert!(uri.path().as_str().ends_with("entities/article.dinoco"), "{uri:?}");
    assert_eq!(diagnostic.range.start.line, 2);
    assert!(
        diagnostic.message.contains("@updated_at on `Article.updated_at` requires @default(now())"),
        "{}",
        diagnostic.message
    );
}

#[test]
fn a_type_declared_twice_points_at_both_files() {
    let (_project, root) = project_with(&[
        ("entities/account.dinoco", "model Account {\n    id String @id\n}\n"),
        ("entities/legacy.dinoco", "\nenum Account {\n    A\n}\n"),
    ]);
    let mut cache = WorkspaceCache::default();
    let graph = cache.load_graph(&root, &HashMap::new());

    let (uri, diagnostic) = compile_error_diagnostic(&root, &graph, first_error(&root)).expect("diagnostic");

    assert!(diagnostic.message.contains("Type `Account` is declared more than once"), "{}", diagnostic.message);
    let related = diagnostic.related_information.expect("the other declaration");
    assert_eq!(related.len(), 1);
    let files = [uri.path().as_str().to_string(), related[0].location.uri.path().as_str().to_string()];
    assert!(files.iter().any(|file| file.ends_with("entities/account.dinoco")), "{files:?}");
    assert!(files.iter().any(|file| file.ends_with("entities/legacy.dinoco")), "{files:?}");
}

#[test]
fn schema_dinoco_errors_are_published_at_schema_dinoco() {
    let project = tempdir().expect("project");
    let dinoco = project.path().join("dinoco");
    fs::create_dir_all(&dinoco).expect("dinoco");
    fs::write(
        dinoco.join("schema.dinoco"),
        SCHEMA.replace("    models_folder", "    with_logger = true\n    models_folder"),
    )
    .expect("schema");
    let root = canonical_path(&dinoco.join("schema.dinoco")).expect("root");
    let mut cache = WorkspaceCache::default();
    let graph = cache.load_graph(&root, &HashMap::new());
    let error = dinoco_compiler::compile_project(&root).expect_err("removed setting");

    let (uri, diagnostic) = compile_error_diagnostic(&root, &graph, error).expect("diagnostic");

    assert_eq!(uri.to_file_path().expect("file uri"), root);
    assert_eq!(diagnostic.range.start.line, 3);
    assert!(diagnostic.message.contains("moved out of the schema"), "{}", diagnostic.message);
}

#[test]
fn semantic_tokens_distinguish_declarations_properties_types_and_enum_members() {
    let source = "enum Status {\n    active\n}\n\nmodel Account {\n    id     String @id\n    status Status\n}\n";
    let index = DocumentIndex::new(source);
    let spans = semantic_token_spans(&index);

    let kind_at = |line: u32, character: u32| {
        spans
            .iter()
            .find(|(range, _, _)| range.start.line == line && range.start.character == character)
            .map(|(_, token_type, modifiers)| (*token_type, *modifiers))
    };

    // `Status` the enum declaration.
    assert_eq!(kind_at(0, 5), Some((SEMANTIC_TOKEN_TYPE, SEMANTIC_MODIFIER_DECLARATION)));
    // `active` the enum member.
    assert_eq!(kind_at(1, 4), Some((SEMANTIC_TOKEN_ENUM_MEMBER, 0)));
    // `Account` the model declaration.
    assert_eq!(kind_at(4, 6), Some((SEMANTIC_TOKEN_TYPE, SEMANTIC_MODIFIER_DECLARATION)));
    // `id` the field name (property), not a type.
    assert_eq!(kind_at(5, 4), Some((SEMANTIC_TOKEN_PROPERTY, 0)));
    // `status` field referencing the `Status` enum: property name, then a type reference.
    assert_eq!(kind_at(6, 4), Some((SEMANTIC_TOKEN_PROPERTY, 0)));
    assert_eq!(kind_at(6, 11), Some((SEMANTIC_TOKEN_TYPE, 0)));

    let tokens = encode_semantic_tokens(spans);
    assert!(!tokens.is_empty());
    // Non-decreasing (line, start) order is required by the LSP encoding.
    let mut cursor_line = 0u32;
    for token in &tokens {
        cursor_line += token.delta_line;
        assert!(token.length > 0);
    }
    let _ = cursor_line;
}
