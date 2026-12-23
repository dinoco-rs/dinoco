//! The Dinoco runner: runs project-owned Rust, the databases' transforms
//! while generating models and the project's seed for `dinoco seed`.
//!
//! The CLI is a prebuilt binary and cannot load user code, so it generates a
//! small cargo project in `dinoco/.runner/` with one binary per task, each
//! including the project's files with `#[path]`. Both build into the
//! project's own target directory with a copy of the project's `Cargo.lock`,
//! so they reuse what the application already compiled instead of building
//! Dinoco and its drivers again, and each task rebuilds only when its files
//! change.
//!
//! The runner depends on `dinoco` alone: the same path when the application
//! takes it from a path, the CLI's version otherwise. The seed's binary also
//! depends on the package's own dependencies, behind the runner's `seed`
//! feature, so a seed uses them as the application does and the transforms
//! never build them. Set `DINOCO_RUNNER_CRATES_PATH` to a Dinoco checkout to
//! build the runner against its crates instead.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use dinoco_codegen::TransformModule;
use serde_json::Value;

use crate::schema::{RuntimeConfig, SchemaSource, Target};

const RUNNER_DIR: &str = "dinoco/.runner";

/// Crates the runner declares itself; the package's own entries for them are
/// left out.
const RUNNER_CRATES: [&str; 3] = ["dinoco", "dinoco_codegen", "dinoco_compiler"];

/// Generates `dinoco/models/` and `dinoco/mod.rs` for `target`'s workspace,
/// applying each database's `transform` through the runner.
///
/// With workspaces, it also saves the models each of `target`'s databases was
/// generated from into `dinoco/migrations/<database>/schema/`.
pub fn generate_models(target: &Target) -> anyhow::Result<()> {
    let project = &target.project;
    let workspace = target.workspace();
    let transforms = dinoco_codegen::transform_modules(project, workspace)?;
    let saved = target.saved_sources();

    if transforms.is_empty() {
        let databases = dinoco_codegen::compile_workspace(project, workspace, &saved)?;
        dinoco_codegen::generate_workspace(project, workspace, &databases, &[])?;
    } else {
        let files = transforms.iter().map(|module| format!("dinoco/{}", module.file)).collect::<Vec<_>>().join(", ");
        crate::ui::progress(format!("Applying {files} (building the Dinoco runner)..."));
        let saved = saved.iter().map(|(name, from)| format!("{name}={from}")).collect::<Vec<_>>().join(",");
        run(
            Task::Models(render_models_main(&transforms)),
            &[
                ("DINOCO_RUNNER_WORKSPACE".to_string(), workspace.unwrap_or_default().to_string()),
                ("DINOCO_RUNNER_SAVED".to_string(), saved),
            ],
        )?;
    }

    if project.has_workspaces() {
        for database in &target.databases {
            let saved = crate::schema::save_database_schema(project, &database.name, &database.source)?;
            let files = crate::ui::plural(saved.len(), "file", "files");
            let folder = project.saved_schema_dir(&database.name);
            match &database.source {
                SchemaSource::Saved(from) if *from != database.name => crate::ui::info(format!(
                    "Models of `{}` saved from `{from}`'s copy to {}/ ({files})",
                    database.name,
                    folder.display()
                )),
                _ => crate::ui::info(format!("Models of `{}` saved to {}/ ({files})", database.name, folder.display())),
            }
        }
    }

    Ok(())
}

/// Runs the project's seed with a client for `databases`.
///
/// The seed's binary includes the generated `dinoco/mod.rs` as a module named
/// `dinoco`, with the models and the seed, so the seed reaches them through
/// `super::` as it does in the application, and calls the seed's `seed`.
pub fn seed(databases: &[RuntimeConfig]) -> anyhow::Result<()> {
    let mut envs = vec![("DINOCO_SEED_DATABASES".to_string(), databases.len().to_string())];
    for (index, config) in databases.iter().enumerate() {
        envs.push((format!("DINOCO_SEED_{index}_NAME"), config.name.clone()));
        envs.push((format!("DINOCO_SEED_{index}_DATABASE"), config.database.as_str().to_string()));
        envs.push((format!("DINOCO_SEED_{index}_CONNECTION"), config.postgres_connection.as_str().to_string()));
        envs.push((format!("DINOCO_SEED_{index}_URL"), config.database_url.clone()));
    }
    run(Task::Seed, &envs)
}

enum Task {
    /// Generates the models, with the source of its binary.
    Models(String),
    Seed,
}

impl Task {
    fn name(&self) -> &'static str {
        match self {
            Task::Models(_) => "models",
            Task::Seed => "seed",
        }
    }
}

/// Builds and runs the runner's binary for `task`, with `envs` set.
fn run(task: Task, envs: &[(String, String)]) -> anyhow::Result<()> {
    let id = project_id();
    let project = cargo_project();
    let models_main = match &task {
        Task::Models(source) => Some(source.as_str()),
        Task::Seed => None,
    };
    write_project(&id, project.as_ref(), models_main)?;

    let mut command = Command::new(cargo());
    command
        .args(["run", "--quiet", "--manifest-path"])
        .arg(format!("{RUNNER_DIR}/Cargo.toml"))
        .arg("--bin")
        .arg(format!("dinoco-{}-{id}", task.name()))
        .envs(envs.iter().map(|(name, value)| (name, value)));
    if let Task::Seed = &task {
        command.args(["--features", "seed"]);
    }
    if let Some(project) = &project {
        command.env("CARGO_TARGET_DIR", &project.target_directory);
    }
    let status = command.status().context("failed to launch `cargo`; the Dinoco runner needs a Rust toolchain")?;
    if !status.success() {
        match task {
            Task::Models(_) => bail!("the Dinoco runner failed (see the output above)"),
            Task::Seed => bail!("the seed failed (see the output above)"),
        }
    }

    Ok(())
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())
}

/// Identifies the project, so projects that share a target directory never
/// overwrite each other's runner binaries.
fn project_id() -> String {
    let mut hasher = DefaultHasher::new();
    std::env::current_dir().unwrap_or_default().hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

/// The Cargo project the CLI runs in.
struct CargoProject {
    /// Where the project builds: `CARGO_TARGET_DIR`, `.cargo/config.toml`, or
    /// `target/` at its workspace root.
    target_directory: PathBuf,
    workspace_root: PathBuf,
    /// The dependencies of the package in the current directory, for the seed.
    dependencies: Vec<Dependency>,
}

/// Asks Cargo about the project in the current directory; `None` outside one,
/// and then the runner builds in its own directory.
fn cargo_project() -> Option<CargoProject> {
    let output = Command::new(cargo()).args(["metadata", "--format-version", "1", "--no-deps"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let metadata: Value = serde_json::from_slice(&output.stdout).ok()?;
    let path = |key: &str| metadata.get(key)?.as_str().map(PathBuf::from);
    let manifest = std::path::absolute("Cargo.toml").ok()?;
    let dependencies = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|package| package["manifest_path"].as_str().is_some_and(|path| Path::new(path) == manifest))
        .map(package_dependencies)
        .unwrap_or_default();

    Some(CargoProject {
        target_directory: path("target_directory")?,
        workspace_root: path("workspace_root")?,
        dependencies,
    })
}

/// A dependency of the project's package, as `cargo metadata` describes it.
struct Dependency {
    /// The name the package uses for it: its `rename`, or the crate's name.
    key: String,
    name: String,
    /// The version requirement; `*` when the manifest gives none.
    req: String,
    path: Option<String>,
    /// `git+<url>?branch=...` for a git dependency.
    source: Option<String>,
    /// The registry index, for a registry other than crates.io.
    registry: Option<String>,
    features: Vec<String>,
    default_features: bool,
    /// `cfg(...)` or a target triple, for a target-specific dependency.
    target: Option<String>,
}

/// The normal dependencies of `package`: every required one, and the optional
/// ones its default features enable.
fn package_dependencies(package: &Value) -> Vec<Dependency> {
    let enabled = default_optional_dependencies(package);
    package["dependencies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|dependency| dependency["kind"].is_null())
        .filter_map(|dependency| {
            let text = |key: &str| dependency[key].as_str().map(str::to_string);
            let name = text("name")?;
            let key = text("rename").unwrap_or_else(|| name.clone());
            if dependency["optional"].as_bool() == Some(true) && !enabled.contains(&key) {
                return None;
            }
            Some(Dependency {
                req: text("req").unwrap_or_else(|| "*".to_string()),
                path: text("path"),
                source: text("source"),
                registry: text("registry"),
                features: dependency["features"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|feature| feature.as_str().map(str::to_string))
                    .collect(),
                default_features: dependency["uses_default_features"].as_bool().unwrap_or(true),
                target: text("target"),
                key,
                name,
            })
        })
        .collect()
}

/// The optional dependencies `package`'s default features turn on, by the
/// name the package uses for them.
fn default_optional_dependencies(package: &Value) -> BTreeSet<String> {
    let features = package["features"].as_object();
    let optional = package["dependencies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|dependency| dependency["optional"].as_bool() == Some(true))
        .filter_map(|dependency| dependency["rename"].as_str().or(dependency["name"].as_str()))
        .collect::<BTreeSet<_>>();

    let mut enabled = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut pending = vec!["default".to_string()];
    while let Some(feature) = pending.pop() {
        if !visited.insert(feature.clone()) {
            continue;
        }
        let Some(values) = features.and_then(|features| features.get(&feature)).and_then(Value::as_array) else {
            // A feature that is no entry of `[features]` is an optional
            // dependency's implicit feature.
            if optional.contains(feature.as_str()) {
                enabled.insert(feature);
            }
            continue;
        };
        for value in values.iter().filter_map(Value::as_str) {
            if let Some(dependency) = value.strip_prefix("dep:") {
                enabled.insert(dependency.to_string());
            } else if let Some((dependency, _)) = value.split_once('/') {
                // `dep?/feature` enables the feature only if something else
                // enables the dependency.
                if !dependency.ends_with('?') {
                    pending.push(dependency.to_string());
                }
            } else {
                pending.push(value.to_string());
            }
        }
    }
    enabled
}

/// Writes the runner's project. `models_main`: the source of the models'
/// binary, which depends on the workspace's transforms; without it, the
/// binary keeps its last source, or a stub until models are generated.
fn write_project(id: &str, project: Option<&CargoProject>, models_main: Option<&str>) -> anyhow::Result<()> {
    let runner = Path::new(RUNNER_DIR);
    let src = runner.join("src");
    fs::create_dir_all(&src)?;
    fs::write(runner.join(".gitignore"), "*\n")?;
    fs::write(runner.join("Cargo.toml"), render_manifest(id, project))?;
    let models = src.join("models.rs");
    match models_main {
        Some(source) => write_if_changed(&models, source)?,
        None if !models.exists() => fs::write(&models, "// Generated by the Dinoco CLI.\nfn main() {}\n")?,
        None => {}
    }
    write_if_changed(&src.join("seed.rs"), SEED_MAIN)?;
    // Left by runners of earlier releases.
    for legacy in [runner.join("seed-report"), src.join("main.rs")] {
        if legacy.exists() {
            fs::remove_file(legacy)?;
        }
    }

    // The lockfile decides the dependency versions. The project's own makes
    // the runner build the exact versions the application did, so their builds
    // are reused; it is copied again only when it changes, so the runner does
    // not resolve its extra dependencies on every run. Without one, a local
    // checkout resolves offline against its own.
    let lock = runner.join("Cargo.lock");
    let project_lock = project.map(|project| project.workspace_root.join("Cargo.lock")).filter(|lock| lock.is_file());
    if let Some(source) = project_lock {
        if is_newer(&source, &lock) {
            fs::copy(source, &lock)?;
        }
    } else if let Ok(root) = std::env::var("DINOCO_RUNNER_CRATES_PATH") {
        let source = Path::new(&root).join("Cargo.lock");
        if !lock.exists() && source.is_file() {
            fs::copy(source, &lock)?;
        }
    }

    Ok(())
}

/// Writes `contents` unless the file already holds them, so Cargo does not
/// see a binary's source change on every run.
fn write_if_changed(path: &Path, contents: &str) -> anyhow::Result<()> {
    if fs::read_to_string(path).is_ok_and(|current| current == contents) {
        return Ok(());
    }
    fs::write(path, contents)?;
    Ok(())
}

/// `source` was modified after `target`, or `target` does not exist.
fn is_newer(source: &Path, target: &Path) -> bool {
    let modified = |path: &Path| fs::metadata(path).and_then(|metadata| metadata.modified()).ok();
    match (modified(source), modified(target)) {
        (Some(source), Some(target)) => source > target,
        _ => true,
    }
}

fn render_manifest(id: &str, project: Option<&CargoProject>) -> String {
    let dependencies = project.map(|project| project.dependencies.as_slice()).unwrap_or_default();
    let seed_dependencies =
        dependencies.iter().filter(|dependency| !RUNNER_CRATES.contains(&dependency.name.as_str())).collect::<Vec<_>>();

    let mut manifest = format!(
        "# Generated by the Dinoco CLI. Safe to delete; it is recreated on demand.\n\
         [package]\nname = \"dinoco-runner-{id}\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\nautobins = false\n\n\
         [workspace]\n\n\
         [[bin]]\nname = \"dinoco-models-{id}\"\npath = \"src/models.rs\"\n\n\
         [[bin]]\nname = \"dinoco-seed-{id}\"\npath = \"src/seed.rs\"\nrequired-features = [\"seed\"]\n\n"
    );

    // The package's dependencies, for the seed only.
    manifest.push_str("[features]\nseed = [");
    let mut keys = seed_dependencies.iter().map(|dependency| dependency.key.as_str()).collect::<Vec<_>>();
    keys.sort_unstable();
    keys.dedup();
    for (index, key) in keys.iter().enumerate() {
        let separator = if index == 0 { "" } else { ", " };
        let _ = write!(manifest, "{separator}\"dep:{key}\"");
    }
    manifest.push_str("]\n\n[dependencies]\n");
    manifest.push_str(&dinoco_dependency(dependencies));

    let mut by_target = BTreeMap::<Option<&str>, Vec<&Dependency>>::new();
    for dependency in seed_dependencies {
        by_target.entry(dependency.target.as_deref()).or_default().push(dependency);
    }
    let mut written = HashMap::<Option<&str>, BTreeSet<&str>>::new();
    for (target, dependencies) in by_target {
        if let Some(target) = target {
            let _ = write!(manifest, "\n[target.{}.dependencies]\n", toml_string(target));
        }
        for dependency in dependencies {
            // A crate listed twice (once per target) is written once per table.
            if written.entry(target).or_default().insert(&dependency.key) {
                manifest.push_str(&render_dependency(dependency));
            }
        }
    }
    manifest
}

/// The runner's `dinoco`: a Dinoco checkout, the path the package takes it
/// from, or the CLI's own version. With its default features, which include
/// the code generator.
fn dinoco_dependency(dependencies: &[Dependency]) -> String {
    if let Ok(root) = std::env::var("DINOCO_RUNNER_CRATES_PATH") {
        let path = format!("{}/crates/dinoco", root.trim_end_matches('/'));
        return format!("dinoco = {{ path = {} }}\n", toml_string(&path));
    }
    let local = dependencies
        .iter()
        .find(|dependency| dependency.name == "dinoco")
        .and_then(|dependency| dependency.path.as_deref());
    match local {
        Some(path) => format!("dinoco = {{ path = {} }}\n", toml_string(path)),
        None => format!("dinoco = \"={}\"\n", env!("CARGO_PKG_VERSION")),
    }
}

/// One `[dependencies]` line for `dependency`, optional so only the seed
/// builds it.
fn render_dependency(dependency: &Dependency) -> String {
    let mut fields = Vec::new();
    if dependency.key != dependency.name {
        fields.push(format!("package = {}", toml_string(&dependency.name)));
    }
    if let Some(path) = &dependency.path {
        fields.push(format!("path = {}", toml_string(path)));
    } else if let Some(git) = dependency.source.as_deref().and_then(|source| source.strip_prefix("git+")) {
        let (url, query) = git.split_once('?').unwrap_or((git, ""));
        let url = url.split('#').next().unwrap_or(url);
        fields.push(format!("git = {}", toml_string(url)));
        for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
            if matches!(key, "branch" | "tag" | "rev") {
                fields.push(format!("{key} = {}", toml_string(value.split('#').next().unwrap_or(value))));
            }
        }
    } else if let Some(registry) = &dependency.registry {
        fields.push(format!("registry-index = {}", toml_string(registry)));
    }
    if dependency.req != "*" {
        fields.push(format!("version = {}", toml_string(&dependency.req)));
    }
    if !dependency.features.is_empty() {
        let features = dependency.features.iter().map(|feature| toml_string(feature)).collect::<Vec<_>>();
        fields.push(format!("features = [{}]", features.join(", ")));
    }
    if !dependency.default_features {
        fields.push("default-features = false".to_string());
    }
    fields.push("optional = true".to_string());

    format!("{} = {{ {} }}\n", toml_key(&dependency.key), fields.join(", "))
}

fn toml_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn toml_key(key: &str) -> String {
    if key.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
        key.to_string()
    } else {
        toml_string(key)
    }
}

/// The source of the models' binary: declares each transform file as a
/// module and generates the workspace with them. It compiles the models
/// itself and never includes the models it is about to replace.
fn render_models_main(transforms: &[TransformModule]) -> String {
    let mut out = String::from(
        "// Generated by the Dinoco CLI.\n#![allow(unused)]\n\nuse ::dinoco::__runner::{dinoco_codegen, dinoco_compiler};\n",
    );
    for module in transforms {
        let file = module.file.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = write!(out, "\n#[path = \"../../{file}\"]\nmod {};\n", module.module);
    }

    out.push_str(
        r#"
fn main() -> ::dinoco::anyhow::Result<()> {
    let workspace = std::env::var("DINOCO_RUNNER_WORKSPACE").ok().filter(|value| !value.is_empty());
    // `Database=From` pairs: databases that compile another database's saved models.
    let saved = std::env::var("DINOCO_RUNNER_SAVED").unwrap_or_default();
    let saved = saved.split(',').filter_map(|pair| pair.split_once('=')).collect::<Vec<_>>();

    let project = dinoco_compiler::compile_project("dinoco/schema.dinoco")
        .map_err(|error| ::dinoco::anyhow::anyhow!(error.to_string()))?;
    let databases = dinoco_codegen::compile_workspace(&project, workspace.as_deref(), &saved)?;
"#,
    );
    for module in transforms {
        let _ = writeln!(out, "    let {0} = {0}::transformer();", module.module);
    }
    out.push_str("    let transformers: &[(&str, &dyn dinoco_codegen::DinocoTransformer)] = &[\n");
    for module in transforms {
        for database in &module.databases {
            let _ = writeln!(out, "        ({:?}, &{}),", database, module.module);
        }
    }
    out.push_str(
        r#"    ];

    // The CLI reports the result.
    dinoco_codegen::generate_workspace(&project, workspace.as_deref(), &databases, transformers)?;
    Ok(())
}
"#,
    );
    out
}

/// Runs `dinoco/seed.rs` (or `dinoco/seed/mod.rs`). The generated
/// `dinoco/mod.rs` is a module named `dinoco` here, as it is in most
/// applications, declaring the models, the `Database` enum and the seed, so
/// `super::models::*`, `super::*` and `crate::dinoco::...` all resolve in the
/// seed. Rust picks the seed's layout, and rejects both at once.
const SEED_MAIN: &str = r#"// Generated by the Dinoco CLI.
#![allow(unused)]

#[path = "../../mod.rs"]
pub mod dinoco;

fn main() -> ::dinoco::anyhow::Result<()> {
    ::dinoco::__run_seed(|client| async move { dinoco::seed::seed(&client).await })
}
"#;
