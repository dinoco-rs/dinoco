use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use dinoco_vscode::document::ResolvedSymbol;
use dinoco_vscode::workspace::{SchemaFile, WorkspaceCache, canonical_path, project_root};
use tempfile::{TempDir, tempdir};

const SCHEMA: &str = r#"database Main {
    database      = "sqlite"
    database_url  = env("DATABASE_URL")
    models_folder = "entities"
}

database Billing {
    database      = "sqlite"
    database_url  = env("BILLING_DATABASE_URL")
    models_folder = "billing"
    prefix        = "billing"
}
"#;

struct Project {
    _dir: TempDir,
    dinoco: PathBuf,
}

impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempdir().expect("project");
        let dinoco = dir.path().join("dinoco");
        for folder in ["entities/nested", "billing"] {
            fs::create_dir_all(dinoco.join(folder)).expect("models folder");
        }
        fs::write(dinoco.join("schema.dinoco"), SCHEMA).expect("schema");
        for (path, source) in files {
            fs::write(dinoco.join(path), source).expect("models file");
        }
        let dinoco = canonical_path(&dinoco).expect("canonical dinoco");
        Self { _dir: dir, dinoco }
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dinoco.join(file)
    }
}

fn names(declarations: &[dinoco_vscode::document::BlockInfo]) -> Vec<&str> {
    let mut names =
        declarations.iter().filter_map(|block| block.name.as_ref().map(|name| name.name.as_str())).collect::<Vec<_>>();
    names.sort();
    names
}

#[test]
fn the_files_of_a_models_folder_share_one_scope() {
    let project = Project::new(&[
        ("entities/account.dinoco", "model Account {\n    id String @id\n    session Session?\n}\n"),
        ("entities/session.dinoco", "model Session {\n    id String @id\n}\n"),
        ("entities/nested/role.dinoco", "enum Role { ADMIN }\n"),
        ("entities/notes.txt", "not a schema"),
    ]);
    let account = project.path("entities/account.dinoco");
    let mut cache = WorkspaceCache::default();

    let graph = cache.load_graph(&account, &HashMap::new());

    // schema.dinoco and the three .dinoco files of `entities/`, nested ones included.
    assert_eq!(graph.files.len(), 4, "{:?}", graph.files.keys().collect::<Vec<_>>());
    assert_eq!(names(&graph.visible_declarations(&account)), ["Role", "Session"]);
    let scope = graph.scope(&account);
    assert_eq!(scope.len(), 3);
    assert_eq!(scope[0], account.as_path());

    let (path, _) = graph.declaration(&account, "Session").expect("declared in a sibling");
    assert_eq!(path, project.path("entities/session.dinoco"));
    let (path, range) = graph.definition(&account, &ResolvedSymbol::Type("Role".into())).expect("definition");
    assert_eq!(path, project.path("entities/nested/role.dinoco"));
    assert_eq!(range.start.character, 5);
}

#[test]
fn each_database_folder_is_its_own_scope() {
    let project = Project::new(&[
        ("entities/account.dinoco", "model Account {\n    id String @id\n}\n"),
        ("billing/invoice.dinoco", "model Invoice {\n    id String @id\n}\n"),
        ("billing/charge.dinoco", "model Charge {\n    id String @id\n}\n"),
    ]);
    let invoice = project.path("billing/invoice.dinoco");
    let mut cache = WorkspaceCache::default();

    let graph = cache.load_graph(&invoice, &HashMap::new());

    assert_eq!(graph.files.len(), 4);
    assert_eq!(names(&graph.visible_declarations(&invoice)), ["Charge"]);
    assert!(graph.declaration(&invoice, "Account").is_none());
    assert!(graph.visible_declarations(&project.path("entities/account.dinoco")).is_empty());
}

#[test]
fn schema_dinoco_is_the_root_of_every_file_below_it() {
    let project = Project::new(&[("entities/account.dinoco", "model Account {\n    id String @id\n}\n")]);
    let root = project.path("schema.dinoco");

    assert_eq!(project_root(&root), Some(root.clone()));
    assert_eq!(project_root(&project.path("entities/account.dinoco")), Some(root.clone()));
    assert_eq!(project_root(&project.path("entities/nested/new.dinoco")), Some(root.clone()));

    let outside = tempdir().expect("outside");
    let alone = outside.path().join("alone.dinoco");
    fs::write(&alone, "model Alone {\n    id String @id\n}\n").expect("alone");
    assert_eq!(project_root(&alone), None);

    let mut cache = WorkspaceCache::default();
    let graph = cache.load_graph(&alone, &HashMap::new());
    assert_eq!(graph.files.len(), 1);
}

#[test]
fn the_cache_reuses_unchanged_files_and_reloads_changed_ones() {
    let project = Project::new(&[
        ("entities/account.dinoco", "model Account {\n    id String @id\n}\n"),
        ("entities/session.dinoco", "model Session {\n    id String @id\n}\n"),
    ]);
    let account = project.path("entities/account.dinoco");
    let session = project.path("entities/session.dinoco");
    let root = project.path("schema.dinoco");
    let mut cache = WorkspaceCache::default();

    let first = cache.load_graph(&account, &HashMap::new());
    let second = cache.load_graph(&account, &HashMap::new());
    assert!(Arc::ptr_eq(&first.files[&account], &second.files[&account]));

    assert_eq!(cache.known_root_for(&session), Some(root.clone()));
    assert_eq!(cache.known_roots_affected_by(&project.path("entities/new.dinoco")), [root.clone()]);

    fs::write(&session, "model Renamed {\n    id String @id\n}\n").expect("rename");
    cache.invalidate(&session);
    let graph = cache.load_graph(&account, &HashMap::new());
    assert_eq!(names(&graph.visible_declarations(&account)), ["Renamed"]);
}

#[test]
fn open_editors_take_the_place_of_the_disk() {
    let project = Project::new(&[
        ("entities/account.dinoco", "model Account {\n    id String @id\n}\n"),
        ("entities/session.dinoco", "model Session {\n    id String @id\n}\n"),
    ]);
    let account = project.path("entities/account.dinoco");
    let session = project.path("entities/session.dinoco");
    let overlays = HashMap::from([(
        session.clone(),
        Arc::new(SchemaFile::new("model Unsaved {\n    id String @id\n}\n".to_string())),
    )]);
    let mut cache = WorkspaceCache::default();

    let graph = cache.load_graph(&account, &overlays);
    assert_eq!(names(&graph.visible_declarations(&account)), ["Unsaved"]);

    // A new folder named in an unsaved schema.dinoco joins the project.
    let root = project.path("schema.dinoco");
    fs::create_dir_all(project.path("audit")).expect("audit");
    fs::write(project.path("audit/log.dinoco"), "model Log {\n    id String @id\n}\n").expect("log");
    let schema = format!(
        "{SCHEMA}\ndatabase Audit {{\n    database = \"sqlite\"\n    database_url = env(\"AUDIT_DATABASE_URL\")\n    models_folder = \"audit\"\n}}\n"
    );
    let overlays = HashMap::from([(root.clone(), Arc::new(SchemaFile::new(schema)))]);
    let graph = cache.load_graph(&root, &overlays);
    assert!(graph.files.contains_key(&project.path("audit/log.dinoco")), "{:?}", graph.files.keys());
}
