//! The generated code of a workspace, `dinoco/models/` and `dinoco/mod.rs`,
//! for one database or several.
//!
//! A workspace with one database generates its models flat in
//! `dinoco/models/`, named as in the schema. With several, each database's
//! models go to `dinoco/models/<database>/`, named `{prefix}{Model}`, and the
//! models (and enums) that every database declaring them declares the same
//! go once to `dinoco/models/shared/`, unprefixed, read from those databases
//! in turn. Everything is re-exported from `dinoco::models`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::bail;
use dinoco_compiler::{CompileError, DatabaseBlock, Project, Schema, pascal_case, prefixed_name};

use crate::transform::{self as tf, DinocoTransformer, apply_transformer};
use crate::{build_schema, escape_rust_string, render_model_source, render_models_mod_from, seed_path, to_snake_case};

/// Where the models go, from the project's root.
const MODELS_DIR: &str = "dinoco/models";

/// The module that declares the models and connects the databases.
const DINOCO_MOD: &str = "dinoco/mod.rs";

/// The compiled models of one database of a workspace.
#[derive(Debug, Clone)]
pub struct DatabaseModels {
    /// The name of its `database` block.
    pub name: String,
    pub schema: Schema,
}

/// The transformer of each database, by name. A database left out keeps
/// the code as generated.
pub type Transformers<'a> = [(&'a str, &'a dyn DinocoTransformer)];

/// Compiles the models of every database of `workspace` (`None` for a
/// project without a `workspace` block).
///
/// `saved` lists the databases that compile a saved copy of models instead
/// of their models folder, each with the database whose copy it reads:
/// `("Prod", "Dev")` compiles `Prod` from `dinoco/migrations/dev/schema/`.
pub fn compile_workspace(
    project: &Project,
    workspace: Option<&str>,
    saved: &[(&str, &str)],
) -> anyhow::Result<Vec<DatabaseModels>> {
    project
        .workspace_databases(workspace)
        .map_err(compile_error)?
        .into_iter()
        .map(|database| {
            let from = saved.iter().find(|(name, _)| *name == database.name).map(|(_, from)| *from);
            let schema = match from {
                Some(from) => project
                    .compile_database_from(&database.name, &project.saved_schema_dir(from))
                    .map(|(schema, _)| schema),
                None => project.compile_database(&database.name),
            }
            .map_err(compile_error)?;
            Ok(DatabaseModels { name: database.name.clone(), schema })
        })
        .collect()
}

/// Writes `dinoco/models/` and `dinoco/mod.rs` for `workspace`, from its
/// databases' models (see [`compile_workspace`]). Files whose contents don't
/// change are left untouched, and files of models that no longer exist are
/// removed.
pub fn generate_workspace(
    project: &Project,
    workspace: Option<&str>,
    databases: &[DatabaseModels],
    transformers: &Transformers,
) -> anyhow::Result<()> {
    let files = render_workspace(project, workspace, databases, transformers, seed_path().is_some())?;
    write_files(&files)
}

/// The files [`generate_workspace`] writes, by path from the project's root.
/// `seed`: the project has a seed for `dinoco/mod.rs` to declare.
pub fn render_workspace(
    project: &Project,
    workspace: Option<&str>,
    databases: &[DatabaseModels],
    transformers: &Transformers,
    seed: bool,
) -> anyhow::Result<BTreeMap<PathBuf, String>> {
    let mut files = match databases {
        [] => bail!("the workspace runs no database"),
        [single] => {
            let mut schema = build_schema(&single.schema);
            if let Some(transformer) = transformer_of(transformers, &single.name) {
                apply_transformer(&mut schema, transformer);
            }
            let mut files = BTreeMap::new();
            render_module(Path::new(MODELS_DIR), &schema, false, &mut files);
            files
        }
        _ => render_databases(project, databases, transformers)?,
    };
    files.insert(PathBuf::from(DINOCO_MOD), render_dinoco_mod(project, workspace, seed)?);
    Ok(files)
}

fn transformer_of<'a>(transformers: &Transformers<'a>, database: &str) -> Option<&'a dyn DinocoTransformer> {
    transformers.iter().find(|(name, _)| *name == database).map(|(_, transformer)| *transformer)
}

/// The models of a workspace with several databases.
fn render_databases(
    project: &Project,
    databases: &[DatabaseModels],
    transformers: &Transformers,
) -> anyhow::Result<BTreeMap<PathBuf, String>> {
    let blocks = databases
        .iter()
        .map(|database| {
            project
                .database(&database.name)
                .ok_or_else(|| anyhow::anyhow!("database `{}` is not declared", database.name))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let built = databases.iter().map(|database| build_schema(&database.schema)).collect::<Vec<_>>();

    let model_homes = homes(built.iter().map(|schema| schema.models.iter().map(|model| model.name.as_str())));
    let enum_homes = homes(built.iter().map(|schema| schema.enums.iter().map(|item| item.name.as_str())));
    let (shared_models, shared_enums) = shared_items(&built, &model_homes, &enum_homes);

    // The name each database's own items get, checked for clashes across
    // databases (models and enums are types of one namespace).
    let mut owners: HashMap<String, Option<usize>> =
        shared_models.iter().chain(&shared_enums).map(|name| (name.clone(), None)).collect();
    let mut renames = vec![HashMap::new(); built.len()];
    for (database, schema) in built.iter().enumerate() {
        let names = schema.enums.iter().map(|item| &item.name).filter(|name| !shared_enums.contains(*name));
        let names =
            names.chain(schema.models.iter().map(|model| &model.name).filter(|name| !shared_models.contains(*name)));
        for name in names {
            let generated = prefixed_name(blocks[database].prefix(), name);
            if let Some(owner) = owners.insert(generated.clone(), Some(database)) {
                bail!(name_clash(&generated, &blocks, database, owner));
            }
            if generated != *name {
                renames[database].insert(name.clone(), generated);
            }
        }
    }

    // Each database's own items, then the shared ones it is the first to
    // declare: its transformer runs once over both, and they are split back
    // by position (a transformer changes items, never adds or removes them).
    let mut shared = tf::Schema::default();
    let mut modules = Vec::new();
    let mut files = BTreeMap::new();
    let module_names = module_names(&blocks);
    for (database, schema) in built.iter().enumerate() {
        let block = blocks[database];
        let mut own = tf::Schema::default();
        own.enums = schema.enums.iter().filter(|item| !shared_enums.contains(&item.name)).cloned().collect();
        own.models = schema.models.iter().filter(|model| !shared_models.contains(&model.name)).cloned().collect();
        for model in &mut own.models {
            model.attrs.push(database_attribute(&block.name));
        }
        own.rename(&renames[database]);
        let (own_enums, own_models) = (own.enums.len(), own.models.len());

        let first_here = |homes: &[(String, Vec<usize>)], name: &str| {
            homes.iter().find(|(home, _)| home == name).is_some_and(|(_, databases)| databases[0] == database)
        };
        own.enums.extend(
            schema
                .enums
                .iter()
                .filter(|item| shared_enums.contains(&item.name) && first_here(&enum_homes, &item.name))
                .cloned(),
        );
        for model in schema.models.iter().filter(|model| shared_models.contains(&model.name)) {
            if !first_here(&model_homes, &model.name) {
                continue;
            }
            let mut model = model.clone();
            let declaring = &model_homes.iter().find(|(name, _)| *name == model.name).expect("a declared model").1;
            for &home in declaring {
                model.attrs.push(database_attribute(&blocks[home].name));
            }
            own.models.push(model);
        }

        if let Some(transformer) = transformer_of(transformers, &block.name) {
            apply_transformer(&mut own, transformer);
        }

        let shared_enums_here = own.enums.split_off(own_enums);
        let shared_models_here = own.models.split_off(own_models);
        if !shared_enums_here.is_empty() || !shared_models_here.is_empty() {
            for import in own.imports.iter() {
                shared.imports.push(import);
            }
            shared.enums.extend(shared_enums_here);
            shared.models.extend(shared_models_here);
        }
        if !own.enums.is_empty() || !own.models.is_empty() {
            render_module(&Path::new(MODELS_DIR).join(&module_names[database]), &own, true, &mut files);
            modules.push(module_names[database].as_str());
        }
    }

    let shared_module = if module_names.iter().any(|name| name == "shared") { "shared_models" } else { "shared" };
    if !shared.enums.is_empty() || !shared.models.is_empty() {
        render_module(&Path::new(MODELS_DIR).join(shared_module), &shared, true, &mut files);
        modules.insert(0, shared_module);
    }

    let mut root = String::new();
    for module in &modules {
        root.push_str(&format!("pub mod {module};\n"));
    }
    root.push('\n');
    for module in &modules {
        root.push_str(&format!("pub use {module}::*;\n"));
    }
    files.insert(Path::new(MODELS_DIR).join("mod.rs"), root);

    Ok(files)
}

/// Each name and the databases that declare it, in the order of the
/// workspace's databases; names in the order they first appear.
fn homes<'a>(databases: impl Iterator<Item = impl Iterator<Item = &'a str>>) -> Vec<(String, Vec<usize>)> {
    let mut homes: Vec<(String, Vec<usize>)> = Vec::new();
    for (database, names) in databases.enumerate() {
        for name in names {
            match homes.iter_mut().find(|(home, _)| home == name) {
                Some((_, databases)) => databases.push(database),
                None => homes.push((name.to_owned(), vec![database])),
            }
        }
    }
    homes
}

/// The models and enums generated once for every database that declares
/// them: declared by more than one, the same in each, and (for models)
/// naming only shared models and enums.
fn shared_items(
    built: &[tf::Schema],
    model_homes: &[(String, Vec<usize>)],
    enum_homes: &[(String, Vec<usize>)],
) -> (HashSet<String>, HashSet<String>) {
    let render_model = |database: usize, name: &str| {
        built[database].model(name).map(|model| render_model_source(model, &Default::default()))
    };
    let render_enum = |database: usize, name: &str| {
        built[database].enum_(name).map(|item| {
            let mut out = String::new();
            item.render(&mut out);
            out
        })
    };
    let identical = |homes: &[usize], name: &str, render: &dyn Fn(usize, &str) -> Option<String>| {
        let first = render(homes[0], name);
        homes[1..].iter().all(|&database| render(database, name) == first)
    };

    let shared_enums = enum_homes
        .iter()
        .filter(|(name, homes)| homes.len() > 1 && identical(homes, name, &render_enum))
        .map(|(name, _)| name.clone())
        .collect::<HashSet<_>>();
    let mut shared_models = model_homes
        .iter()
        .filter(|(name, homes)| homes.len() > 1 && identical(homes, name, &render_model))
        .map(|(name, _)| name.clone())
        .collect::<HashSet<_>>();

    loop {
        let demoted = shared_models
            .iter()
            .filter(|name| {
                let homes = &model_homes.iter().find(|(home, _)| home == *name).expect("a declared model").1;
                let model = built[homes[0]].model(name).expect("a declared model");
                model.relations.iter().any(|relation| !shared_models.contains(&relation.target))
                    || model.fields.iter().any(|field| {
                        field.column.kind == tf::ColumnKind::Enum && !shared_enums.contains(&field.column.schema_type)
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        if demoted.is_empty() {
            break;
        }
        for name in demoted {
            shared_models.remove(&name);
        }
    }

    (shared_models, shared_enums)
}

fn name_clash(name: &str, blocks: &[&DatabaseBlock], database: usize, owner: Option<usize>) -> String {
    let current = &blocks[database].name;
    match owner {
        Some(other) => format!(
            "databases `{}` and `{current}` would both generate `{name}`, with different definitions: give one of \
             them a `prefix`, or declare it the same in both so they share it",
            blocks[other].name
        ),
        None => format!(
            "database `{current}` would generate `{name}`, the name of a model its workspace's databases share: give \
             database `{current}` a `prefix`"
        ),
    }
}

fn database_attribute(name: &str) -> tf::Attribute {
    tf::Attribute::new("dinoco").meta("database", name)
}

/// The module each database's models go to: its name in snake case.
fn module_names(blocks: &[&DatabaseBlock]) -> Vec<String> {
    let mut names: Vec<String> = Vec::with_capacity(blocks.len());
    for block in blocks {
        let mut name = module_ident(&block.snake_name());
        if names.contains(&name) {
            name = format!("{name}_{}", names.len());
        }
        names.push(name);
    }
    names
}

/// `dir/mod.rs` with the enums and the module list of `schema`, and
/// `dir/<model>.rs` for each model. A `nested` module also sees the items of
/// the modules next to it.
fn render_module(dir: &Path, schema: &tf::Schema, nested: bool, files: &mut BTreeMap<PathBuf, String>) {
    let mut module = String::new();
    if nested {
        module.push_str("#[allow(unused_imports)]\nuse super::*;\n\n");
    }
    module.push_str(&render_models_mod_from(schema));
    files.insert(dir.join("mod.rs"), module);
    for model in &schema.models {
        files.insert(
            dir.join(format!("{}.rs", to_snake_case(&model.name))),
            render_model_source(model, &schema.imports_for(model)),
        );
    }
}

/// A transform file of a workspace's databases, and the module it is
/// declared as in `dinoco/mod.rs` and in the Dinoco runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransformModule {
    /// The path from `dinoco/`, as the database's `transform.file_name`.
    pub file: String,
    pub module: String,
    /// The databases whose `transform` names the file.
    pub databases: Vec<String>,
}

/// The transforms of `workspace`'s databases, one module per file.
pub fn transform_modules(project: &Project, workspace: Option<&str>) -> anyhow::Result<Vec<TransformModule>> {
    let mut modules: Vec<TransformModule> = Vec::new();
    for database in project.workspace_databases(workspace).map_err(compile_error)? {
        let Some(file) = database.transform_file() else {
            continue;
        };
        if let Some(module) = modules.iter_mut().find(|module| module.file == file) {
            module.databases.push(database.name.clone());
            continue;
        }
        let mut module = module_ident(&file.trim_end_matches(".rs").replace(['/', '\\'], "_"));
        if matches!(module.as_str(), "models" | "seed") {
            module.push_str("_transform");
        }
        if modules.iter().any(|existing| existing.module == module) {
            module = format!("{module}_{}", modules.len());
        }
        modules.push(TransformModule { file: file.to_owned(), module, databases: vec![database.name.clone()] });
    }
    Ok(modules)
}

/// `name` as a Rust module name: lowercase letters, digits and `_`, never a
/// keyword nor starting with a digit.
fn module_ident(name: &str) -> String {
    let mut ident = name
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_lowercase() } else { '_' })
        .collect::<String>();
    if ident.is_empty() || ident.starts_with(|ch: char| ch.is_ascii_digit()) {
        ident.insert(0, '_');
    }
    if RUST_KEYWORDS.binary_search(&ident.as_str()).is_ok() {
        ident.push('_');
    }
    ident
}

/// Rust's strict and reserved keywords, sorted for binary search.
const RUST_KEYWORDS: [&str; 51] = [
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate", "do", "dyn", "else",
    "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "macro", "match", "mod",
    "move", "mut", "override", "priv", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true",
    "try", "type", "typeof", "union", "unsafe", "unsized", "use", "virtual", "where", "while",
];

/// Renders `dinoco/mod.rs`: the models, the project's transforms and seed
/// (declared so editors and `cargo check` analyze them), the `Database`
/// enum, and `connect()`.
pub fn render_dinoco_mod(project: &Project, workspace: Option<&str>, seed: bool) -> anyhow::Result<String> {
    let databases = project.workspace_databases(workspace).map_err(compile_error)?;

    let mut out = String::from("#![allow(unused)]\n\npub mod models;\n");
    for module in transform_modules(project, workspace)? {
        let file = escape_rust_string(&module.file);
        let databases = module.databases.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ");
        out.push_str(&format!(
            "\n/// `dinoco/{file}`, the transform of {databases}, declared so editors and\n\
             /// `cargo check` analyze it; the Dinoco CLI applies it when generating models.\n\
             #[path = \"{file}\"]\nmod {};\n",
            module.module
        ));
    }
    if seed {
        out.push_str(
            "\n/// `dinoco/seed.rs` (or `dinoco/seed/mod.rs`), declared so editors and `cargo check`\n\
             /// analyze it; `dinoco seed` runs it through the Dinoco runner.\n\
             pub mod seed;\n",
        );
    }
    out.push_str("\npub use models::*;\n\n");

    out.push_str(
        "/// The databases the workspace connects to, to name one in\n\
         /// `connect().database(...)`.\n\
         #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]\npub enum Database {\n",
    );
    for database in &databases {
        out.push_str(&format!("    {},\n", pascal_case(&database.name)));
    }
    out.push_str(
        "}\n\nimpl ::dinoco::DatabaseName for Database {\n    fn database_name(&self) -> &str {\n        match self {\n",
    );
    for database in &databases {
        out.push_str(&format!(
            "            Self::{} => \"{}\",\n",
            pascal_case(&database.name),
            escape_rust_string(&database.name)
        ));
    }
    out.push_str("        }\n    }\n}\n\n");

    // One `const` per database, each fallback before its primary, so the
    // file reads as rustfmt writes it.
    for database in &databases {
        if let Some(fallback) = database.fallback().and_then(|name| project.database(name)) {
            render_database_spec(project, fallback, &mut out)?;
        }
        render_database_spec(project, database, &mut out)?;
    }
    let list = databases.iter().map(|database| spec_const(&database.name)).collect::<Vec<_>>();
    let line = format!("const DATABASES: &[::dinoco::DatabaseSpec] = &[{}];\n\n", list.join(", "));
    if line.len() <= 101 {
        out.push_str(&line);
    } else {
        out.push_str("const DATABASES: &[::dinoco::DatabaseSpec] = &[\n");
        for name in &list {
            out.push_str(&format!("    {name},\n"));
        }
        out.push_str("];\n\n");
    }

    let workspace_call =
        workspace.map(|workspace| format!(".workspace(\"{}\")", escape_rust_string(workspace))).unwrap_or_default();
    out.push_str(&format!(
        "/// Connects to every database of the workspace; await it for the client.\n\
         /// Pool sizes and the query logger are set on the returned builder:\n\
         /// `connect().max_connections(20).with_logger(true).await?`.\n\
         ///\n\
         /// When this crate is compiled for its own tests (`cfg(test)`), it creates\n\
         /// [`connect_test`]'s databases instead, so code under test never reaches\n\
         /// the real ones.\n\
         pub fn connect() -> ::dinoco::Connect {{\n    if cfg!(test) {{\n        return connect_test();\n    }}\n    connect_database()\n}}\n\n\
         /// Fresh in-memory SQLite databases with every table of the workspace,\n\
         /// isolated from every other call. See `dinoco::create_test_ambient`.\n\
         pub fn connect_test() -> ::dinoco::Connect {{\n    \
         let schema = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/dinoco/schema.dinoco\");\n    \
         let ambient = ::dinoco::TestAmbient::new().schema(schema){workspace_call};\n    \
         connect_database().test_ambient(ambient)\n}}\n\n\
         /// Connects to the workspace's databases, even under `cfg(test)`.\n\
         pub fn connect_database() -> ::dinoco::Connect {{\n    ::dinoco::Connect::new(DATABASES)\n}}\n"
    ));
    Ok(out)
}

/// The `const` of `name`'s `::dinoco::DatabaseSpec`: `DATABASE_BILLING_DB`.
fn spec_const(name: &str) -> String {
    format!("DATABASE_{}", to_snake_case(name).to_uppercase())
}

/// `database` as a `const` `::dinoco::DatabaseSpec`; its fallback's is
/// rendered before it.
fn render_database_spec(project: &Project, database: &DatabaseBlock, out: &mut String) -> anyhow::Result<()> {
    let text = |value: &str| format!("\"{}\"", escape_rust_string(value));
    let url = database
        .env("database_url")
        .ok_or_else(|| anyhow::anyhow!("database `{}` needs database_url = env(\"...\")", database.name))?;
    let kind =
        database.kind().ok_or_else(|| anyhow::anyhow!("database `{}` needs a `database` kind", database.name))?;

    out.push_str(&format!(
        "const {}: ::dinoco::DatabaseSpec = ::dinoco::DatabaseSpec {{\n",
        spec_const(&database.name)
    ));
    out.push_str(&format!("    name: {},\n", text(&database.name)));
    out.push_str(&format!("    kind: {},\n", text(kind.as_str())));
    out.push_str(&format!("    connection: {},\n", text(database.connection())));
    out.push_str(&format!("    database_url: {},\n", text(url)));
    match database.env("replication_url") {
        Some(variable) => out.push_str(&format!("    replication_url: Some({}),\n", text(variable))),
        None => out.push_str("    replication_url: None,\n"),
    }
    let replicas = database.read_replicas();
    if replicas.is_empty() {
        out.push_str("    read_replicas: &[],\n");
    } else {
        out.push_str("    read_replicas: &[\n");
        for replica in &replicas {
            out.push_str(&format!("        {},\n", text(&replica.database_url_env)));
        }
        out.push_str("    ],\n");
    }
    match database.fallback().and_then(|name| project.database(name)) {
        Some(fallback) => out.push_str(&format!("    fallback: Some(&{}),\n", spec_const(&fallback.name))),
        None => out.push_str("    fallback: None,\n"),
    }
    out.push_str("};\n\n");
    Ok(())
}

/// Writes `files`, skipping those whose contents are already on disk, and
/// removes what else `dinoco/models/` holds.
fn write_files(files: &BTreeMap<PathBuf, String>) -> anyhow::Result<()> {
    for (path, contents) in files {
        if fs::read_to_string(path).is_ok_and(|current| current == *contents) {
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, contents)?;
    }

    remove_stale(Path::new(MODELS_DIR), files)?;
    // Left by earlier releases.
    for legacy in ["dinoco/models.rs", "dinoco/.models-workspace"] {
        if Path::new(legacy).is_file() {
            fs::remove_file(legacy)?;
        }
    }
    Ok(())
}

/// Removes the files under `dir` that `files` doesn't hold, and the folders
/// left empty.
fn remove_stale(dir: &Path, files: &BTreeMap<PathBuf, String>) -> anyhow::Result<()> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            remove_stale(&path, files)?;
            if fs::read_dir(&path)?.next().is_none() {
                fs::remove_dir(&path)?;
            }
        } else if !files.contains_key(&path) {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn compile_error(error: CompileError) -> anyhow::Error {
    anyhow::anyhow!(error.to_string())
}
