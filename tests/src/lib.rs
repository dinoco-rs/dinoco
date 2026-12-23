use dinoco_engine::{
    CreateTableMigration, DinocoAdapter, DinocoSqlCompiler, DropTableMigration, MigrationColumn, MigrationColumnType,
    MigrationDefault,
};

pub fn column(name: &str, ty: MigrationColumnType) -> MigrationColumn {
    MigrationColumn { name: name.to_string(), ty, primary_key: false, unique: false, nullable: false, default: None }
}

pub fn primary(mut column: MigrationColumn) -> MigrationColumn {
    column.primary_key = true;
    column
}

pub fn nullable(mut column: MigrationColumn) -> MigrationColumn {
    column.nullable = true;
    column
}

pub fn default(mut column: MigrationColumn, value: MigrationDefault) -> MigrationColumn {
    column.default = Some(value);
    column
}

pub async fn create_table<A>(adapter: &A, table: &str, columns: Vec<MigrationColumn>) -> anyhow::Result<()>
where
    A: DinocoAdapter + DinocoSqlCompiler,
{
    let sql = adapter.compile_create_table_migration(CreateTableMigration {
        table: table.to_string(),
        columns,
        foreign_keys: Vec::new(),
        if_not_exists: false,
    });
    adapter.execute(&sql, &[]).await?;
    Ok(())
}

pub async fn drop_table<A>(adapter: &A, table: &str) -> anyhow::Result<()>
where
    A: DinocoAdapter + DinocoSqlCompiler,
{
    let sql = adapter.compile_drop_table_migration(DropTableMigration { table: table.to_string(), if_exists: true });
    adapter.execute(&sql, &[]).await?;
    Ok(())
}

/// Writes a project given as one text into `dir` (the `dinoco/` folder):
/// the `database` and `workspace` blocks of `schema.dinoco` followed by the
/// models and enums of its databases. It is split the way a real project is
/// laid out — the blocks into `schema.dinoco`, everything else into
/// `entities/schema.dinoco` — with every line kept where it was, so compile
/// errors point at the line of the text. A database without a
/// `models_folder`, that is no other database's fallback, reads `entities/`.
///
/// Fails when the blocks do not parse.
pub fn write_project(dir: &std::path::Path, source: impl AsRef<str>) -> std::io::Result<()> {
    write_project_files(dir, source.as_ref()).map_err(|error| std::io::Error::other(error.to_string()))
}

fn write_project_files(dir: &std::path::Path, source: &str) -> dinoco_compiler::CompileResult<()> {
    let (blocks, models) = split_project_source(source);
    let blocks = with_models_folder(&blocks)?;
    std::fs::create_dir_all(dir.join(TEST_MODELS_FOLDER)).expect("models folder");
    std::fs::write(dir.join(dinoco_compiler::SCHEMA_FILE), &blocks).expect("schema.dinoco");
    std::fs::write(dir.join(TEST_MODELS_FOLDER).join("schema.dinoco"), &models).expect("models file");
    Ok(())
}

/// The models folder [`write_project`] gives the databases that name none.
pub const TEST_MODELS_FOLDER: &str = "entities";

/// A project written as one text (see [`write_project`]) in a temporary
/// folder, compiled the way the CLI compiles it.
pub struct TestProject {
    dir: tempfile::TempDir,
    project: dinoco_compiler::Project,
}

impl TestProject {
    pub fn new(source: &str) -> dinoco_compiler::CompileResult<Self> {
        let dir = tempfile::tempdir().expect("temporary project folder");
        write_project_files(dir.path(), source)?;
        let project = dinoco_compiler::compile_project(dir.path().join(dinoco_compiler::SCHEMA_FILE))?;
        Ok(Self { dir, project })
    }

    pub fn project(&self) -> &dinoco_compiler::Project {
        &self.project
    }

    /// The folder of `schema.dinoco`.
    pub fn path(&self) -> &std::path::Path {
        self.dir.path()
    }

    /// The compiled models of database `name`.
    pub fn database(&self, name: &str) -> dinoco_compiler::CompileResult<dinoco_compiler::Schema> {
        self.project.compile_database(name)
    }

    /// The compiled models of the first database that is no fallback.
    pub fn schema(&self) -> dinoco_compiler::CompileResult<dinoco_compiler::Schema> {
        let first = self
            .project
            .databases()
            .find(|database| !self.project.is_fallback(&database.name))
            .expect("a project declares a database");
        self.project.compile_database(&first.name)
    }
}

/// Compiles a test schema: models and enums alone compile as a models file
/// does; with `database` blocks in front, as the project [`TestProject`]
/// builds from it, returning its first database.
pub fn compile_schema(source: &str) -> dinoco_compiler::CompileResult<dinoco_compiler::Schema> {
    let (blocks, _) = split_project_source(source);
    if blocks.trim().is_empty() {
        return dinoco_compiler::compile(source);
    }
    TestProject::new(source)?.schema()
}

/// Splits `source` into the text of its top-level `database`, `workspace`
/// and `config` blocks and the text of everything else, each the length of
/// `source` with the other part blanked (newlines kept).
fn split_project_source(source: &str) -> (String, String) {
    let bytes = source.as_bytes();
    let mut in_block = vec![false; bytes.len()];
    let mut index = 0;
    let mut depth = 0usize;
    let mut block_start: Option<usize> = None;
    let mut block_depth = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'"' {
                    index += if bytes[index] == b'\\' { 2 } else { 1 };
                }
            }
            b'#' => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            b'{' => {
                if depth == 0 && block_start.is_none() {
                    let head = source[..index].trim_end();
                    let line_start = head.rfind('\n').map_or(0, |at| at + 1);
                    let words = head[line_start..].split_whitespace().collect::<Vec<_>>();
                    let starts = match words.as_slice() {
                        [.., "database", _] => words.len() >= 2,
                        [.., "workspace" | "config"] => true,
                        _ => false,
                    };
                    if starts {
                        let keyword = if words.ends_with(&["workspace"]) || words.ends_with(&["config"]) {
                            words.len() - 1
                        } else {
                            words.len() - 2
                        };
                        let offset = head[line_start..].find(words[keyword]).unwrap_or(0);
                        block_start = Some(line_start + offset);
                        block_depth = depth;
                    }
                }
                depth += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == block_depth
                    && let Some(start) = block_start.take()
                {
                    in_block[start..=index].iter_mut().for_each(|flag| *flag = true);
                }
            }
            _ => {}
        }
        index += 1;
    }

    let blank = |keep: bool| {
        source
            .char_indices()
            .map(|(at, character)| if character == '\n' || in_block[at] == keep { character } else { ' ' })
            .collect::<String>()
    };
    (blank(true), blank(false))
}

/// `blocks` with `models_folder = "entities"` added to each database that
/// names none and is no fallback, on the line of its `{`.
fn with_models_folder(blocks: &str) -> dinoco_compiler::CompileResult<String> {
    let schema = dinoco_compiler::parse(blocks)?;
    let fallbacks = schema.databases().filter_map(|database| database.fallback()).collect::<Vec<_>>();
    let mut lines = blocks.lines().map(str::to_string).collect::<Vec<_>>();
    for database in schema.databases() {
        if database.models_folder().is_some() || fallbacks.contains(&database.name.as_str()) {
            continue;
        }
        let line = &mut lines[database.origin.line - 1];
        let brace = line[database.origin.column - 1..]
            .find('{')
            .map(|at| at + database.origin.column - 1)
            .expect("a database block opens on its line");
        line.insert_str(brace + 1, &format!(" models_folder = \"{TEST_MODELS_FOLDER}\" "));
    }
    Ok(lines.join("\n"))
}
