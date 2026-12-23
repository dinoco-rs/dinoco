use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::document::{BlockInfo, BlockKind, DocumentIndex, ResolvedSymbol};

/// One `.dinoco` file of a project: `schema.dinoco`, or a file of a
/// database's `models_folder`.
#[derive(Debug)]
pub struct SchemaFile {
    pub source: String,
    pub index: DocumentIndex,
}

impl SchemaFile {
    pub fn new(source: String) -> Self {
        let index = DocumentIndex::new(&source);
        Self { source, index }
    }
}

/// The files of a project and what each one sees. Every `.dinoco` file of a
/// `models_folder` shares one scope with the other files of that folder, as
/// the compiler reads them; `schema.dinoco` declares databases only.
#[derive(Debug, Default)]
pub struct SchemaGraph {
    pub files: HashMap<PathBuf, Arc<SchemaFile>>,
    /// For each file, the other files of its models folder.
    pub edges: HashMap<PathBuf, Vec<PathBuf>>,
}

impl SchemaGraph {
    /// `file` and the other files of its folder: where its types can be
    /// referenced and renamed.
    pub fn scope<'a>(&'a self, file: &'a Path) -> Vec<&'a Path> {
        std::iter::once(file).chain(self.edges.get(file).into_iter().flatten().map(PathBuf::as_path)).collect()
    }

    /// The models and enums `file` sees from the other files of its folder.
    pub fn visible_declarations(&self, file: &Path) -> Vec<BlockInfo> {
        self.edges
            .get(file)
            .into_iter()
            .flatten()
            .filter_map(|target| self.files.get(target))
            .flat_map(|target| {
                target
                    .index
                    .blocks
                    .iter()
                    .filter(|block| block.name.is_some() && matches!(block.kind, BlockKind::Model | BlockKind::Enum))
                    .cloned()
            })
            .collect()
    }

    pub fn declaration(&self, file: &Path, name: &str) -> Option<(PathBuf, &BlockInfo)> {
        let declares = |block: &&BlockInfo| {
            matches!(block.kind, BlockKind::Model | BlockKind::Enum)
                && block.name.as_ref().is_some_and(|item| item.name == name)
        };
        if let Some(local) = self.files.get(file).and_then(|item| item.index.blocks.iter().find(declares)) {
            return Some((file.to_path_buf(), local));
        }
        self.edges.get(file)?.iter().find_map(|target| {
            let block = self.files.get(target)?.index.blocks.iter().find(declares)?;
            Some((target.clone(), block))
        })
    }

    pub fn definition(
        &self,
        file: &Path,
        symbol: &ResolvedSymbol,
    ) -> Option<(PathBuf, tower_lsp_server::ls_types::Range)> {
        match symbol {
            ResolvedSymbol::Type(name) => {
                let (path, block) = self.declaration(file, name)?;
                Some((path, block.name.as_ref()?.range))
            }
            ResolvedSymbol::Field { model, field } => {
                let (path, block) = self.declaration(file, model)?;
                Some((path, block.field(field)?.name.range))
            }
            ResolvedSymbol::EnumValue { enum_name, value } => {
                let (path, block) = self.declaration(file, enum_name)?;
                Some((path, block.values.iter().find(|item| item.name == *value)?.range))
            }
        }
    }
}

#[derive(Debug)]
struct CachedFile {
    modified: Option<SystemTime>,
    len: u64,
    file: Arc<SchemaFile>,
    last_seen: u64,
}

#[derive(Debug, Default)]
pub struct WorkspaceCache {
    files: HashMap<PathBuf, CachedFile>,
    known_roots: HashMap<PathBuf, HashSet<PathBuf>>,
    generation: u64,
}

impl WorkspaceCache {
    /// The project of `entry`: the `schema.dinoco` above it and every file of
    /// its databases' models folders. A file outside any project is alone.
    pub fn load_graph(&mut self, entry: &Path, overlays: &HashMap<PathBuf, Arc<SchemaFile>>) -> SchemaGraph {
        self.generation = self.generation.wrapping_add(1);
        let Some(entry) = canonical_path(entry) else {
            return SchemaGraph::default();
        };
        let mut graph = SchemaGraph::default();
        let Some(root) = project_root(&entry) else {
            if let Some(file) = self.load(&entry, overlays) {
                graph.files.insert(entry, file);
            }
            return graph;
        };
        let Some(schema) = self.load(&root, overlays) else {
            return graph;
        };

        let directory = root.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut visited = HashSet::from([root.clone()]);
        for folder in models_folders(&schema.source, &directory) {
            let files = dinoco_files(&folder)
                .into_iter()
                .filter(|path| path != &root)
                .filter_map(|path| Some((path.clone(), self.load(&path, overlays)?)))
                .collect::<Vec<_>>();
            for (path, file) in &files {
                let others = files.iter().map(|(other, _)| other).filter(|other| *other != path).cloned();
                graph.edges.entry(path.clone()).or_default().extend(others);
                graph.files.insert(path.clone(), file.clone());
                visited.insert(path.clone());
            }
        }
        // A file the user opened outside every models folder still counts.
        if !graph.files.contains_key(&entry)
            && let Some(file) = self.load(&entry, overlays)
        {
            graph.files.insert(entry.clone(), file);
            visited.insert(entry);
        }
        graph.files.insert(root.clone(), schema);
        self.known_roots.insert(root, visited);
        self.prune_stale_entries();
        graph
    }

    fn load(&mut self, path: &Path, overlays: &HashMap<PathBuf, Arc<SchemaFile>>) -> Option<Arc<SchemaFile>> {
        overlays.get(path).cloned().or_else(|| self.load_disk_file(path))
    }

    pub fn known_root_for(&self, file: &Path) -> Option<PathBuf> {
        let file = canonical_path(file).unwrap_or_else(|| file.to_path_buf());
        self.known_roots
            .iter()
            .filter(|(_, files)| files.contains(&file))
            .map(|(root, _)| root.clone())
            .max_by_key(|root| root.components().count())
    }

    pub fn invalidate(&mut self, path: &Path) {
        let path = canonical_path(path).unwrap_or_else(|| path.to_path_buf());
        self.files.remove(&path);
    }

    pub fn known_roots_affected_by(&self, file: &Path) -> Vec<PathBuf> {
        let file = canonical_path(file).unwrap_or_else(|| file.to_path_buf());
        self.known_roots
            .keys()
            .filter(|root| root.parent().is_some_and(|directory| file.starts_with(directory)))
            .cloned()
            .collect()
    }

    fn load_disk_file(&mut self, path: &Path) -> Option<Arc<SchemaFile>> {
        let metadata = fs::metadata(path).ok()?;
        let modified = metadata.modified().ok();
        if let Some(cached) = self.files.get_mut(path)
            && cached.modified == modified
            && cached.len == metadata.len()
        {
            cached.last_seen = self.generation;
            return Some(cached.file.clone());
        }

        let source = fs::read_to_string(path).ok()?;
        let file = Arc::new(SchemaFile::new(source));
        self.files.insert(
            path.to_path_buf(),
            CachedFile { modified, len: metadata.len(), file: file.clone(), last_seen: self.generation },
        );
        Some(file)
    }

    fn prune_stale_entries(&mut self) {
        if self.files.len() <= 1024 {
            return;
        }
        let oldest = self.generation.saturating_sub(16);
        self.files.retain(|_, file| file.last_seen >= oldest);
    }
}

pub fn canonical_path(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok()
}

/// The `schema.dinoco` of the project `file` belongs to: itself, or the
/// nearest one above it.
pub fn project_root(file: &Path) -> Option<PathBuf> {
    if file.file_name().and_then(|name| name.to_str()) == Some(dinoco_compiler::SCHEMA_FILE) {
        return canonical_path(file);
    }
    file.parent()?
        .ancestors()
        .map(|directory| directory.join(dinoco_compiler::SCHEMA_FILE))
        .find(|candidate| candidate.is_file())
        .and_then(|candidate| canonical_path(&candidate))
}

/// The `models_folder` of every database `schema` declares, under
/// `directory`, that exists. Read leniently, so a schema being edited keeps
/// its folders.
fn models_folders(schema: &str, directory: &Path) -> Vec<PathBuf> {
    let Ok(parsed) = dinoco_compiler::parse(schema) else {
        return Vec::new();
    };
    let mut folders = parsed
        .databases()
        .filter_map(|database| database.models_folder())
        .filter_map(|folder| canonical_path(&directory.join(folder)))
        .filter(|folder| folder.is_dir())
        .collect::<Vec<_>>();
    folders.sort();
    folders.dedup();
    folders
}

/// Every `.dinoco` file under `folder`, as the compiler reads a models folder.
fn dinoco_files(folder: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("dinoco")
                && let Some(path) = canonical_path(&path)
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}
