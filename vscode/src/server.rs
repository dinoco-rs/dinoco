use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::RwLock;

use tower_lsp_server::jsonrpc::{Error as LspError, Result as LspResult};
use tower_lsp_server::ls_types::*;
use tower_lsp_server::{Client, LanguageServer};

use crate::completion;
use crate::diagnostics::{self, CODE_MISSING_DATABASE, CODE_UNKNOWN_TYPE};
use crate::document::{BlockKind, DocumentIndex, ResolvedSymbol, scalar_types};
use crate::workspace::{SchemaFile, SchemaGraph, WorkspaceCache, canonical_path};

#[derive(Debug, Clone)]
struct DocumentState {
    file: Arc<SchemaFile>,
    version: i32,
}

impl DocumentState {
    fn new(text: String, version: i32) -> Self {
        Self { file: Arc::new(SchemaFile::new(text)), version }
    }

    fn text(&self) -> &str {
        &self.file.source
    }

    fn index(&self) -> &DocumentIndex {
        &self.file.index
    }
}

pub struct DinocoLanguageServer {
    client: Client,
    documents: RwLock<HashMap<Uri, DocumentState>>,
    workspace: RwLock<WorkspaceCache>,
    project_diagnostic_files: RwLock<HashMap<PathBuf, HashSet<Uri>>>,
}

impl DinocoLanguageServer {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            documents: RwLock::new(HashMap::new()),
            workspace: RwLock::new(WorkspaceCache::default()),
            project_diagnostic_files: RwLock::new(HashMap::new()),
        }
    }

    fn document(&self, uri: &Uri) -> Option<DocumentState> {
        self.documents.read().ok()?.get(uri).cloned()
    }

    async fn update_document(&self, uri: Uri, text: String, version: i32) {
        let state = DocumentState::new(text, version);
        if let Ok(mut documents) = self.documents.write() {
            documents.insert(uri.clone(), state.clone());
        }
        if let Some(path) = uri.to_file_path().map(|path| path.into_owned())
            && let Ok(mut workspace) = self.workspace.write()
        {
            workspace.invalidate(&path);
        }
        let diagnostics = self.document_diagnostics(&uri, &state);
        self.client.publish_diagnostics(uri.clone(), diagnostics, Some(version)).await;
        self.validate_project(&uri).await;
    }

    /// `schema.dinoco` checks its databases; a models file, its models with
    /// the types of the rest of its folder.
    fn document_diagnostics(&self, uri: &Uri, state: &DocumentState) -> Vec<Diagnostic> {
        if is_main_schema(uri) {
            let root = uri.to_file_path().and_then(|path| path.parent().map(Path::to_path_buf));
            diagnostics::analyze_schema(state.text(), state.index(), root.as_deref())
        } else {
            let (index, _) = self.semantic_index(uri, state);
            diagnostics::analyze_models(state.text(), &index)
        }
    }

    fn hover_for(&self, state: &DocumentState, index: &DocumentIndex, position: Position) -> Option<Hover> {
        let token = state.index().token_symbol_at(position)?;
        let contents = if let Some(symbol) = index.resolve_symbol(position) {
            hover_resolved_symbol(index, &symbol)?
        } else if scalar_types().contains(&token.name.as_str()) {
            format!("```dinoco\n{}\n```\n\n{}", token.name, scalar_description(&token.name))
        } else if let Some(description) = keyword_description(&token.name) {
            description.to_string()
        } else if let Some(description) = attribute_description(&token.name) {
            description.to_string()
        } else if let Some(description) = config_description(&token.name) {
            description.to_string()
        } else {
            return None;
        };

        Some(Hover {
            contents: HoverContents::Markup(MarkupContent { kind: MarkupKind::Markdown, value: contents }),
            range: Some(token.range),
        })
    }

    fn quick_fixes(
        &self,
        uri: &Uri,
        _state: &DocumentState,
        index: &DocumentIndex,
        params: &CodeActionParams,
    ) -> Vec<CodeActionOrCommand> {
        let mut actions = Vec::new();
        for item in &params.context.diagnostics {
            let Some(NumberOrString::String(code)) = &item.code else {
                continue;
            };
            let edit = match code.as_str() {
                CODE_MISSING_DATABASE => Some(TextEdit {
                    range: Range::new(Position::new(0, 0), Position::new(0, 0)),
                    new_text: "database Main {\n    database      = \"postgresql\"\n    database_url  = env(\"DATABASE_URL\")\n    models_folder = \"entities\"\n}\n\n".to_string(),
                }),
                CODE_UNKNOWN_TYPE => unknown_type_fix(index, item),
                _ => None,
            };
            let Some(edit) = edit else {
                continue;
            };
            let title = match code.as_str() {
                CODE_MISSING_DATABASE => "Add a database block".to_string(),
                CODE_UNKNOWN_TYPE => format!("Replace with `{}`", edit.new_text),
                _ => continue,
            };
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title,
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![item.clone()]),
                edit: Some(WorkspaceEdit {
                    changes: Some(HashMap::from([(uri.clone(), vec![edit])])),
                    ..WorkspaceEdit::default()
                }),
                is_preferred: Some(true),
                ..CodeAction::default()
            }));
        }
        actions
    }

    fn overlays(&self) -> HashMap<PathBuf, Arc<SchemaFile>> {
        self.documents
            .read()
            .map(|documents| {
                documents
                    .iter()
                    .filter_map(|(uri, state)| {
                        let path = uri.to_file_path().map(|path| path.into_owned())?;
                        Some((canonical_path(&path)?, state.file.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn graph(&self, uri: &Uri) -> Option<(PathBuf, SchemaGraph)> {
        let path = canonical_path(&uri.to_file_path().map(|path| path.into_owned())?)?;
        let overlays = self.overlays();
        let graph = self.workspace.write().ok()?.load_graph(&path, &overlays);
        Some((path, graph))
    }

    fn semantic_index(&self, uri: &Uri, state: &DocumentState) -> (DocumentIndex, Option<(PathBuf, SchemaGraph)>) {
        let Some((path, graph)) = self.graph(uri) else {
            return (state.index().clone(), None);
        };
        let index = state.index().with_external_declarations(graph.visible_declarations(&path));
        (index, Some((path, graph)))
    }

    fn project_root(&self, file: &Path) -> Option<PathBuf> {
        if file.file_name().and_then(|name| name.to_str()) == Some("schema.dinoco") {
            return canonical_path(file);
        }
        if let Some(root) = self.workspace.read().ok()?.known_root_for(file) {
            return Some(root);
        }
        crate::workspace::project_root(file)
    }

    async fn validate_project_on_save(&self, uri: &Uri) {
        let Some(saved_path) = uri.to_file_path().map(|path| path.into_owned()) else {
            return;
        };
        if let Ok(mut workspace) = self.workspace.write() {
            workspace.invalidate(&saved_path);
        }
        let Some(root) = self.project_root(&saved_path) else {
            return;
        };
        let overlays = self.overlays();
        let graph = match self.workspace.write() {
            Ok(mut workspace) => workspace.load_graph(&root, &overlays),
            Err(_) => return,
        };
        let compile_error = project_compile_error(&root);
        self.publish_project_diagnostics(&root, graph, compile_error).await;
    }

    async fn validate_project(&self, uri: &Uri) {
        let Some(path) = uri.to_file_path().map(|path| path.into_owned()) else {
            return;
        };
        let Some(root) = self.project_root(&path) else {
            return;
        };
        let overlays = self.overlays();
        let graph = match self.workspace.write() {
            Ok(mut workspace) => workspace.load_graph(&root, &overlays),
            Err(_) => return,
        };
        self.publish_project_diagnostics(&root, graph, None).await;
    }

    async fn publish_project_diagnostics(
        &self,
        root: &Path,
        graph: SchemaGraph,
        compile_error: Option<dinoco_compiler::CompileError>,
    ) {
        let mut files = graph.files.keys().filter_map(Uri::from_file_path).collect::<HashSet<_>>();
        let previous = self
            .project_diagnostic_files
            .read()
            .ok()
            .and_then(|projects| projects.get(root).cloned())
            .unwrap_or_default();
        let mut project_diagnostic = None;
        if let Some(error) = compile_error {
            project_diagnostic = compile_error_diagnostic(root, &graph, error);
            if let Some((uri, _)) = &project_diagnostic {
                files.insert(uri.clone());
            }
        }

        let publish_files = files.union(&previous).cloned().collect::<Vec<_>>();
        for uri in publish_files {
            let state = self.document(&uri);
            let canonical = uri.to_file_path().map(|path| path.into_owned()).and_then(|path| canonical_path(&path));
            let graph_file = canonical.as_ref().and_then(|path| graph.files.get(path).cloned());
            let file = state.as_ref().map(|state| state.file.clone()).or(graph_file);
            let mut diagnostics = file.as_ref().map_or_else(Vec::new, |file| match canonical.as_deref() {
                Some(path) if path == root => diagnostics::analyze_schema(&file.source, &file.index, root.parent()),
                Some(path) => {
                    let index = file.index.with_external_declarations(graph.visible_declarations(path));
                    diagnostics::analyze_models(&file.source, &index)
                }
                None => diagnostics::analyze_models(&file.source, &file.index),
            });
            if let Some((target, diagnostic)) = &project_diagnostic
                && target == &uri
                && !diagnostics.iter().any(|item| item.message == diagnostic.message)
            {
                diagnostics.push(diagnostic.clone());
            }
            self.client.publish_diagnostics(uri, diagnostics, state.map(|state| state.version)).await;
        }
        if let Ok(mut tracked) = self.project_diagnostic_files.write() {
            tracked.insert(root.to_path_buf(), files);
        }
    }

    /// Resolves the effective `FormatterConfig` for a formatting request.
    ///
    /// `dinoco.formatter.*` settings aren't part of the standard LSP
    /// `FormattingOptions`, so they're pulled directly from the client via
    /// `workspace/configuration` (which `vscode-languageclient` answers using
    /// `vscode.workspace.getConfiguration`, scoped to the document, with no
    /// extra client-side code required). Falls back to the editor's
    /// `tabSize`/`insertSpaces` when a client doesn't answer a given section.
    async fn resolve_formatter_config(&self, params: &DocumentFormattingParams) -> dinoco_formatter::FormatterConfig {
        let scope_uri = Some(params.text_document.uri.clone());
        let sections = [
            "dinoco.formatter.maxWidth",
            "dinoco.formatter.useTabs",
            "dinoco.formatter.useSpaces",
            "dinoco.formatter.indentSize",
            "dinoco.formatter.removeComments",
        ];
        let items = sections
            .iter()
            .map(|section| ConfigurationItem { scope_uri: scope_uri.clone(), section: Some(section.to_string()) })
            .collect();

        let values = self.client.configuration(items).await.unwrap_or_default();
        let value_at = |index: usize| values.get(index);

        let max_width = value_at(0).and_then(|value| value.as_u64()).map(|value| value as usize);
        let use_tabs_setting = value_at(1).and_then(|value| value.as_bool());
        let use_spaces_setting = value_at(2).and_then(|value| value.as_bool());
        let indent_size = value_at(3).and_then(|value| value.as_u64()).map(|value| value as usize);
        let remove_comments = value_at(4).and_then(|value| value.as_bool());

        let use_tabs = use_tabs_setting
            .or(use_spaces_setting.map(|use_spaces| !use_spaces))
            .unwrap_or(!params.options.insert_spaces);

        dinoco_formatter::FormatterConfig {
            indent_width: indent_size.unwrap_or(params.options.tab_size.max(1) as usize).max(1),
            final_newline: true,
            use_tabs,
            max_width: max_width.unwrap_or(100).max(1),
            strip_comments: remove_comments.unwrap_or(false),
        }
    }
}

#[doc(hidden)]
/// The first error of the project the CLI would report: `schema.dinoco`,
/// then the models of each database.
fn project_compile_error(root: &Path) -> Option<dinoco_compiler::CompileError> {
    let project = match dinoco_compiler::compile_project(root) {
        Ok(project) => project,
        Err(error) => return Some(error),
    };
    project
        .databases()
        .filter(|database| !project.is_fallback(&database.name))
        .find_map(|database| project.compile_database(&database.name).err())
}

#[doc(hidden)]
pub fn is_main_schema(uri: &Uri) -> bool {
    let mut segments = uri.path().as_str().rsplit('/');
    segments.next() == Some("schema.dinoco") && segments.next() == Some("dinoco")
}

#[doc(hidden)]
pub fn format_document_source(
    uri: &Uri,
    source: &str,
    config: &dinoco_formatter::FormatterConfig,
) -> Result<String, dinoco_compiler::CompileError> {
    if is_main_schema(uri) {
        dinoco_formatter::format_from_raw_with_config(source, config)
    } else {
        dinoco_formatter::format_fragment_from_raw_with_config(source, config)
    }
}

#[doc(hidden)]
pub fn compile_error_diagnostic(
    root: &Path,
    graph: &SchemaGraph,
    error: dinoco_compiler::CompileError,
) -> Option<(Uri, Diagnostic)> {
    let path = diagnostic_path(root, error.file.as_deref());
    let uri = Uri::from_file_path(&path)?;
    let source = graph
        .files
        .get(&path)
        .map(|file| file.source.clone())
        .or_else(|| std::fs::read_to_string(&path).ok())
        .unwrap_or_default();
    let range = compiler_error_range(&source, &error);
    let related_information = error
        .related
        .into_iter()
        .filter_map(|related| {
            let path = diagnostic_path(root, Some(&related.file));
            let uri = Uri::from_file_path(&path)?;
            let source = graph
                .files
                .get(&path)
                .map(|file| file.source.clone())
                .or_else(|| std::fs::read_to_string(&path).ok())
                .unwrap_or_default();
            let start = compiler_position(&source, related.line, related.column);
            Some(DiagnosticRelatedInformation {
                location: Location::new(uri, Range::new(start, Position::new(start.line, start.character + 1))),
                message: related.message,
            })
        })
        .collect::<Vec<_>>();
    Some((
        uri,
        Diagnostic {
            range,
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(NumberOrString::String("dinoco.project".to_string())),
            source: Some("dinoco".to_string()),
            message: error.message,
            related_information: (!related_information.is_empty()).then_some(related_information),
            ..Diagnostic::default()
        },
    ))
}

fn compiler_error_range(source: &str, error: &dinoco_compiler::CompileError) -> Range {
    let start = compiler_position(source, error.line, error.column);
    Range::new(start, Position::new(start.line, start.character + 1))
}

fn diagnostic_path(root: &Path, file: Option<&str>) -> PathBuf {
    let Some(file) = file else {
        return root.to_path_buf();
    };
    let file = Path::new(file);
    let path = if file.is_absolute() {
        file.to_path_buf()
    } else {
        root.parent().unwrap_or_else(|| Path::new(".")).join(file)
    };
    canonical_path(&path).unwrap_or(path)
}

fn compiler_position(source: &str, line: usize, column: usize) -> Position {
    let line_index = line.saturating_sub(1);
    let character = source
        .lines()
        .nth(line_index)
        .unwrap_or_default()
        .chars()
        .take(column.saturating_sub(1))
        .map(char::len_utf16)
        .sum::<usize>() as u32;
    Position::new(line_index as u32, character)
}

impl LanguageServer for DinocoLanguageServer {
    async fn initialize(&self, _: InitializeParams) -> LspResult<InitializeResult> {
        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                position_encoding: Some(PositionEncodingKind::UTF16),
                text_document_sync: Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
                    open_close: Some(true),
                    change: Some(TextDocumentSyncKind::FULL),
                    save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions { include_text: Some(true) })),
                    ..TextDocumentSyncOptions::default()
                })),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![
                        "@".into(),
                        " ".into(),
                        "(".into(),
                        ",".into(),
                        ":".into(),
                        "=".into(),
                        "[".into(),
                        "{".into(),
                        "\"".into(),
                        "/".into(),
                        ".".into(),
                    ]),
                    ..CompletionOptions::default()
                }),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".into(), ",".into(), ":".into()]),
                    retrigger_characters: Some(vec![",".into()]),
                    ..SignatureHelpOptions::default()
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                document_highlight_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                document_formatting_provider: Some(OneOf::Left(true)),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                })),
                folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
                selection_range_provider: Some(SelectionRangeProviderCapability::Simple(true)),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
                    SemanticTokensOptions {
                        legend: semantic_tokens_legend(),
                        full: Some(SemanticTokensFullOptions::Bool(true)),
                        ..SemanticTokensOptions::default()
                    },
                )),
                ..ServerCapabilities::default()
            },
            server_info: Some(ServerInfo {
                name: "Dinoco Language Server".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            offset_encoding: None,
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client.log_message(MessageType::INFO, "Dinoco language intelligence is ready.").await;
    }

    async fn shutdown(&self) -> LspResult<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        self.update_document(params.text_document.uri, params.text_document.text, params.text_document.version).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let Some(change) = params.content_changes.into_iter().last() else {
            return;
        };
        self.update_document(params.text_document.uri, change.text, params.text_document.version).await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        if let Some(text) = params.text {
            let version = self.document(&params.text_document.uri).map_or(0, |document| document.version);
            self.update_document(params.text_document.uri.clone(), text, version).await;
        }
        self.validate_project_on_save(&params.text_document.uri).await;
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let mut roots = HashSet::new();
        if let Ok(mut workspace) = self.workspace.write() {
            for change in params.changes {
                if let Some(path) = change.uri.to_file_path().map(|path| path.into_owned()) {
                    roots.extend(workspace.known_roots_affected_by(&path));
                    for directory in path.parent().into_iter().flat_map(Path::ancestors) {
                        let candidate = directory.join("schema.dinoco");
                        if candidate.is_file()
                            && let Some(candidate) = canonical_path(&candidate)
                        {
                            roots.insert(candidate);
                            break;
                        }
                    }
                    workspace.invalidate(&path);
                }
            }
        }
        for root in roots {
            if let Some(uri) = Uri::from_file_path(root) {
                self.validate_project_on_save(&uri).await;
            }
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        if let Ok(mut documents) = self.documents.write() {
            documents.remove(&params.text_document.uri);
        }
        self.client.publish_diagnostics(params.text_document.uri, Vec::new(), None).await;
    }

    async fn completion(&self, params: CompletionParams) -> LspResult<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let Some(state) = self.document(&uri) else {
            return Ok(None);
        };
        let (index, _) = self.semantic_index(&uri, &state);
        Ok(Some(completion::complete(state.text(), &index, position)))
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> LspResult<Option<SignatureHelp>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let Some(state) = self.document(&uri) else {
            return Ok(None);
        };
        Ok(completion::signature(state.text(), position))
    }

    async fn hover(&self, params: HoverParams) -> LspResult<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let Some(state) = self.document(&uri) else {
            return Ok(None);
        };
        let (index, _) = self.semantic_index(&uri, &state);
        Ok(self.hover_for(&state, &index, position))
    }

    async fn goto_definition(&self, params: GotoDefinitionParams) -> LspResult<Option<GotoDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let Some(state) = self.document(&uri) else {
            return Ok(None);
        };
        let (index, graph) = self.semantic_index(&uri, &state);
        let Some(symbol) = index.resolve_symbol(position) else {
            return Ok(None);
        };
        if let Some((path, graph)) = graph
            && let Some((definition_path, range)) = graph.definition(&path, &symbol)
            && let Some(definition_uri) = Uri::from_file_path(definition_path)
        {
            return Ok(Some(GotoDefinitionResponse::Scalar(Location::new(definition_uri, range))));
        }
        let Some(range) = state.index().definition(&symbol) else {
            return Ok(None);
        };
        Ok(Some(GotoDefinitionResponse::Scalar(Location::new(uri, range))))
    }

    async fn references(&self, params: ReferenceParams) -> LspResult<Option<Vec<Location>>> {
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let Some(state) = self.document(&uri) else {
            return Ok(None);
        };
        let (index, _) = self.semantic_index(&uri, &state);
        let Some(symbol) = index.resolve_symbol(position) else {
            return Ok(None);
        };
        let locations = if let Some((current, graph)) = self.graph(&uri) {
            let definition = graph.definition(&current, &symbol).map(|(path, range)| (path.to_path_buf(), range));
            graph
                .scope(&current)
                .into_iter()
                .filter_map(|path| Some((Uri::from_file_path(path)?, path, graph.files.get(path)?)))
                .flat_map(|(item_uri, path, file)| {
                    let definition = definition.clone();
                    file.index
                        .occurrences(&symbol)
                        .into_iter()
                        .filter(move |range| {
                            params.context.include_declaration
                                || definition.as_ref().is_none_or(|(definition_path, definition_range)| {
                                    definition_path != path || definition_range != range
                                })
                        })
                        .map(move |range| Location::new(item_uri.clone(), range))
                })
                .collect()
        } else {
            let definition = state.index().definition(&symbol);
            state
                .index()
                .occurrences(&symbol)
                .into_iter()
                .filter(|range| params.context.include_declaration || Some(*range) != definition)
                .map(|range| Location::new(uri.clone(), range))
                .collect()
        };
        Ok(Some(locations))
    }

    async fn document_highlight(&self, params: DocumentHighlightParams) -> LspResult<Option<Vec<DocumentHighlight>>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let Some(state) = self.document(&uri) else {
            return Ok(None);
        };
        let (index, _) = self.semantic_index(&uri, &state);
        let Some(symbol) = index.resolve_symbol(position) else {
            return Ok(None);
        };
        Ok(Some(
            state
                .index()
                .occurrences(&symbol)
                .into_iter()
                .map(|range| DocumentHighlight { range, kind: Some(DocumentHighlightKind::TEXT) })
                .collect(),
        ))
    }

    async fn prepare_rename(&self, params: TextDocumentPositionParams) -> LspResult<Option<PrepareRenameResponse>> {
        let Some(state) = self.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let (index, _) = self.semantic_index(&params.text_document.uri, &state);
        if index.resolve_symbol(params.position).is_none() {
            return Ok(None);
        }
        Ok(state
            .index()
            .token_symbol_at(params.position)
            .map(|token| PrepareRenameResponse::RangeWithPlaceholder { range: token.range, placeholder: token.name }))
    }

    async fn rename(&self, params: RenameParams) -> LspResult<Option<WorkspaceEdit>> {
        if !is_identifier(&params.new_name) {
            return Err(LspError::invalid_params("Dinoco names must be valid identifiers."));
        }
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let Some(state) = self.document(&uri) else {
            return Ok(None);
        };
        let (index, _) = self.semantic_index(&uri, &state);
        let Some(symbol) = index.resolve_symbol(position) else {
            return Ok(None);
        };
        let changes = if let Some((current, graph)) = self.graph(&uri) {
            graph
                .scope(&current)
                .into_iter()
                .filter_map(|path| {
                    let file = graph.files.get(path)?;
                    let edits = file
                        .index
                        .occurrences(&symbol)
                        .into_iter()
                        .map(|range| TextEdit { range, new_text: params.new_name.clone() })
                        .collect::<Vec<_>>();
                    if edits.is_empty() { None } else { Some((Uri::from_file_path(path)?, edits)) }
                })
                .collect()
        } else {
            let edits = state
                .index()
                .occurrences(&symbol)
                .into_iter()
                .map(|range| TextEdit { range, new_text: params.new_name.clone() })
                .collect();
            HashMap::from([(uri, edits)])
        };
        Ok(Some(WorkspaceEdit { changes: Some(changes), ..WorkspaceEdit::default() }))
    }

    async fn document_symbol(&self, params: DocumentSymbolParams) -> LspResult<Option<DocumentSymbolResponse>> {
        let Some(state) = self.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let symbols = state.index().blocks.iter().map(document_symbol).collect();
        Ok(Some(DocumentSymbolResponse::Nested(symbols)))
    }

    async fn folding_range(&self, params: FoldingRangeParams) -> LspResult<Option<Vec<FoldingRange>>> {
        let Some(state) = self.document(&params.text_document.uri) else {
            return Ok(None);
        };
        Ok(Some(
            state
                .index()
                .blocks
                .iter()
                .filter(|block| block.range.start.line < block.range.end.line)
                .map(|block| FoldingRange {
                    start_line: block.range.start.line,
                    start_character: Some(block.range.start.character),
                    end_line: block.range.end.line,
                    end_character: Some(block.range.end.character),
                    kind: None,
                    collapsed_text: block
                        .name
                        .as_ref()
                        .map(|name| format!("{} {}", block_kind_name(block.kind), name.name)),
                })
                .collect(),
        ))
    }

    async fn selection_range(&self, params: SelectionRangeParams) -> LspResult<Option<Vec<SelectionRange>>> {
        let Some(state) = self.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let ranges = params
            .positions
            .into_iter()
            .map(|position| {
                let document = SelectionRange {
                    range: Range::new(Position::new(0, 0), state.index().end_position()),
                    parent: None,
                };
                let Some(block) = state.index().block_at(position) else {
                    return document;
                };
                let block_range = SelectionRange { range: block.range, parent: Some(Box::new(document)) };
                if let Some((_, field)) = state.index().field_at(position) {
                    SelectionRange { range: field.range, parent: Some(Box::new(block_range)) }
                } else {
                    block_range
                }
            })
            .collect();
        Ok(Some(ranges))
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> LspResult<Option<Vec<TextEdit>>> {
        let Some(state) = self.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let config = self.resolve_formatter_config(&params).await;
        let formatted = format_document_source(&params.text_document.uri, state.text(), &config)
            .map_err(|error| LspError::invalid_params(format!("Cannot format an invalid Dinoco schema: {error}")))?;
        if formatted == state.text() {
            return Ok(Some(Vec::new()));
        }
        Ok(Some(vec![TextEdit {
            range: Range::new(Position::new(0, 0), state.index().end_position()),
            new_text: formatted,
        }]))
    }

    async fn code_action(&self, params: CodeActionParams) -> LspResult<Option<CodeActionResponse>> {
        let uri = params.text_document.uri.clone();
        let Some(state) = self.document(&uri) else {
            return Ok(None);
        };
        let (index, _) = self.semantic_index(&uri, &state);
        Ok(Some(self.quick_fixes(&uri, &state, &index, &params)))
    }

    async fn semantic_tokens_full(&self, params: SemanticTokensParams) -> LspResult<Option<SemanticTokensResult>> {
        let Some(state) = self.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let data = encode_semantic_tokens(semantic_token_spans(state.index()));
        Ok(Some(SemanticTokensResult::Tokens(SemanticTokens { result_id: None, data })))
    }
}

fn semantic_tokens_legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: vec![
            SemanticTokenType::TYPE,
            SemanticTokenType::PROPERTY,
            SemanticTokenType::ENUM_MEMBER,
            SemanticTokenType::DECORATOR,
        ],
        token_modifiers: vec![SemanticTokenModifier::DECLARATION],
    }
}

#[doc(hidden)]
pub const SEMANTIC_TOKEN_TYPE: u32 = 0;
#[doc(hidden)]
pub const SEMANTIC_TOKEN_PROPERTY: u32 = 1;
#[doc(hidden)]
pub const SEMANTIC_TOKEN_ENUM_MEMBER: u32 = 2;
const SEMANTIC_TOKEN_DECORATOR: u32 = 3;
#[doc(hidden)]
pub const SEMANTIC_MODIFIER_DECLARATION: u32 = 1;

/// Builds `(range, token_type, modifiers)` spans straight from the same
/// `DocumentIndex` used for hover/completion/go-to-definition, so semantic
/// highlighting reflects each identifier's real role (type declaration vs.
/// reference, field vs. enum member, etc.) rather than a regex guess.
#[doc(hidden)]
pub fn semantic_token_spans(index: &DocumentIndex) -> Vec<(Range, u32, u32)> {
    let mut spans = Vec::new();
    let scalars = scalar_types();

    for block in &index.blocks {
        if matches!(block.kind, BlockKind::Model | BlockKind::Enum)
            && let Some(name) = &block.name
        {
            spans.push((name.range, SEMANTIC_TOKEN_TYPE, SEMANTIC_MODIFIER_DECLARATION));
        }

        for field in &block.fields {
            spans.push((field.name.range, SEMANTIC_TOKEN_PROPERTY, 0));
            if !scalars.contains(&field.ty.name.as_str()) {
                spans.push((field.ty.range, SEMANTIC_TOKEN_TYPE, 0));
            }
            for attribute in &field.attributes {
                spans.push((attribute.name.range, SEMANTIC_TOKEN_DECORATOR, 0));
            }
        }

        for attribute in &block.attributes {
            spans.push((attribute.name.range, SEMANTIC_TOKEN_DECORATOR, 0));
        }

        if block.kind == BlockKind::Enum {
            for value in &block.values {
                spans.push((value.range, SEMANTIC_TOKEN_ENUM_MEMBER, 0));
            }
        }

        if matches!(block.kind, BlockKind::Config | BlockKind::Database) {
            for entry in &block.entries {
                spans.push((entry.range, SEMANTIC_TOKEN_PROPERTY, 0));
            }
        }
        if block.kind == BlockKind::Database
            && let Some(name) = &block.name
        {
            spans.push((name.range, SEMANTIC_TOKEN_TYPE, SEMANTIC_MODIFIER_DECLARATION));
        }
        for workspace in &block.workspaces {
            spans.push((workspace.name.range, SEMANTIC_TOKEN_TYPE, SEMANTIC_MODIFIER_DECLARATION));
            for entry in &workspace.entries {
                spans.push((entry.range, SEMANTIC_TOKEN_PROPERTY, 0));
            }
        }
    }

    spans
}

#[doc(hidden)]
pub fn encode_semantic_tokens(mut spans: Vec<(Range, u32, u32)>) -> Vec<SemanticToken> {
    spans.sort_by_key(|(range, _, _)| (range.start.line, range.start.character));

    let mut tokens = Vec::with_capacity(spans.len());
    let mut previous_line = 0u32;
    let mut previous_start = 0u32;

    for (range, token_type, modifiers) in spans {
        if range.end.line != range.start.line || range.end.character <= range.start.character {
            continue;
        }
        let length = range.end.character - range.start.character;
        let delta_line = range.start.line - previous_line;
        let delta_start = if delta_line == 0 { range.start.character - previous_start } else { range.start.character };

        tokens.push(SemanticToken { delta_line, delta_start, length, token_type, token_modifiers_bitset: modifiers });

        previous_line = range.start.line;
        previous_start = range.start.character;
    }

    tokens
}

fn hover_resolved_symbol(index: &DocumentIndex, symbol: &ResolvedSymbol) -> Option<String> {
    match symbol {
        ResolvedSymbol::Type(name) => {
            if let Some(model) = index.model(name) {
                let fields = model.fields.len();
                let relations = model.fields.iter().filter(|field| index.model(&field.ty.name).is_some()).count();
                Some(format!(
                    "```dinoco\nmodel {name}\n```\n\nPersisted model with **{fields} fields** and **{relations} relations**."
                ))
            } else {
                let item = index.enum_(name)?;
                let values = item.values.iter().map(|value| format!("`{}`", value.name)).collect::<Vec<_>>().join(", ");
                Some(format!("```dinoco\nenum {name}\n```\n\nAllowed values: {values}"))
            }
        }
        ResolvedSymbol::Field { model, field } => {
            let field = index.model(model)?.field(field)?;
            let mut output = format!("```dinoco\n{model}.{}: {}\n```", field.name.name, field.display_type());
            if index.model(&field.ty.name).is_some() {
                output.push_str("\n\nModel relation");
                if let Some(relation) = field.attribute("relation")
                    && let (Some(local), Some(references)) =
                        (relation.argument("fields"), relation.argument("references"))
                {
                    let local = local.values.iter().map(|item| item.name.as_str()).collect::<Vec<_>>().join(", ");
                    let references =
                        references.values.iter().map(|item| item.name.as_str()).collect::<Vec<_>>().join(", ");
                    output.push_str(&format!(": `[{local}]` references `{}.[{references}]`.", field.ty.name));
                }
            }
            Some(output)
        }
        ResolvedSymbol::EnumValue { enum_name, value } => {
            Some(format!("```dinoco\n{enum_name}.{value}\n```\n\nEnum value."))
        }
    }
}

#[allow(deprecated)]
fn document_symbol(block: &crate::document::BlockInfo) -> DocumentSymbol {
    let keys = |entries: &[crate::document::Symbol]| {
        entries
            .iter()
            .map(|entry| DocumentSymbol {
                name: entry.name.clone(),
                detail: None,
                kind: SymbolKind::KEY,
                tags: None,
                deprecated: None,
                range: entry.range,
                selection_range: entry.range,
                children: None,
            })
            .collect::<Vec<_>>()
    };
    let (name, selection_range, kind, detail, children) = match block.kind {
        BlockKind::Config => (
            "config".to_string(),
            Range::new(block.range.start, block.body_range.start),
            SymbolKind::OBJECT,
            Some("Removed in v3".to_string()),
            keys(&block.entries),
        ),
        BlockKind::Database => match &block.name {
            Some(name) => {
                (name.name.clone(), name.range, SymbolKind::MODULE, Some("database".to_string()), keys(&block.entries))
            }
            None => (
                "database".to_string(),
                Range::new(block.range.start, block.body_range.start),
                SymbolKind::MODULE,
                None,
                keys(&block.entries),
            ),
        },
        BlockKind::Workspace => (
            "workspace".to_string(),
            Range::new(block.range.start, block.body_range.start),
            SymbolKind::NAMESPACE,
            Some(format!("{} workspaces", block.workspaces.len())),
            block
                .workspaces
                .iter()
                .map(|workspace| DocumentSymbol {
                    name: workspace.name.name.clone(),
                    detail: None,
                    kind: SymbolKind::OBJECT,
                    tags: None,
                    deprecated: None,
                    range: workspace.range,
                    selection_range: workspace.name.range,
                    children: Some(keys(&workspace.entries)),
                })
                .collect(),
        ),
        BlockKind::Enum => {
            let name = block.name.as_ref().expect("enum name");
            (
                name.name.clone(),
                name.range,
                SymbolKind::ENUM,
                Some(format!("{} values", block.values.len())),
                block
                    .values
                    .iter()
                    .map(|value| DocumentSymbol {
                        name: value.name.clone(),
                        detail: None,
                        kind: SymbolKind::ENUM_MEMBER,
                        tags: None,
                        deprecated: None,
                        range: value.range,
                        selection_range: value.range,
                        children: None,
                    })
                    .collect(),
            )
        }
        BlockKind::Model => {
            let name = block.name.as_ref().expect("model name");
            (
                name.name.clone(),
                name.range,
                SymbolKind::CLASS,
                Some(format!("{} fields", block.fields.len())),
                block
                    .fields
                    .iter()
                    .map(|field| DocumentSymbol {
                        name: field.name.name.clone(),
                        detail: Some(field.display_type()),
                        kind: SymbolKind::FIELD,
                        tags: None,
                        deprecated: None,
                        range: field.range,
                        selection_range: field.name.range,
                        children: None,
                    })
                    .collect(),
            )
        }
    };

    DocumentSymbol {
        name,
        detail,
        kind,
        tags: None,
        deprecated: None,
        range: block.range,
        selection_range,
        children: Some(children),
    }
}

#[doc(hidden)]
pub fn unknown_type_fix(index: &DocumentIndex, diagnostic: &Diagnostic) -> Option<TextEdit> {
    let unknown = diagnostic.message.strip_prefix("Unknown type `")?.strip_suffix("`.")?;
    let mut candidates = index.type_names();
    candidates.extend(scalar_types().iter().map(|item| (*item).to_string()));
    let replacement = candidates
        .into_iter()
        .map(|candidate| {
            let distance = edit_distance(&candidate.to_lowercase(), &unknown.to_lowercase());
            (distance, candidate)
        })
        .min_by_key(|(distance, _)| *distance)?;
    if replacement.0 > (unknown.len() / 3).max(2) {
        return None;
    }
    Some(TextEdit { range: diagnostic.range, new_text: replacement.1 })
}

#[doc(hidden)]
pub fn edit_distance(left: &str, right: &str) -> usize {
    let mut previous = (0..=right.chars().count()).collect::<Vec<_>>();
    for (left_index, left_char) in left.chars().enumerate() {
        let mut current = vec![left_index + 1];
        for (right_index, right_char) in right.chars().enumerate() {
            current.push(
                (previous[right_index + 1] + 1)
                    .min(current[right_index] + 1)
                    .min(previous[right_index] + usize::from(left_char != right_char)),
            );
        }
        previous = current;
    }
    previous.last().copied().unwrap_or_default()
}

fn block_kind_name(kind: BlockKind) -> &'static str {
    match kind {
        BlockKind::Config => "config",
        BlockKind::Database => "database",
        BlockKind::Workspace => "workspace",
        BlockKind::Enum => "enum",
        BlockKind::Model => "model",
    }
}

fn is_identifier(value: &str) -> bool {
    let mut characters = value.chars();
    characters.next().is_some_and(|character| character.is_ascii_alphabetic() || character == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn scalar_description(name: &str) -> &'static str {
    match name {
        "String" => "UTF-8 text. Maps to `TEXT` on PostgreSQL/SQLite and `VARCHAR(255)` on MySQL.",
        "Boolean" => "Boolean value.",
        "Integer" => "Signed 64-bit integer.",
        "Float" => "Double-precision floating-point number.",
        "DateTime" => "Date and time represented as a UTC `DateTime` in generated Rust models.",
        "Date" => "Calendar date represented as `NaiveDate` in generated Rust models.",
        "Json" => "Structured JSON value.",
        _ => "Dinoco scalar type.",
    }
}

fn keyword_description(name: &str) -> Option<&'static str> {
    match name {
        "model" => Some("Defines a persisted database model and its relations."),
        "enum" => Some("Defines a database enum and generates a matching Rust enum."),
        "config" => Some("Removed in v3: declare each database in a `database Name { ... }` block of schema.dinoco."),
        "workspace" => Some(
            "Lists the environments of the project and the databases each one runs: `dev { database Main }`, or \
             `with_multi_database true` with `databases [Main, Billing]`.",
        ),
        _ => None,
    }
}

fn attribute_description(name: &str) -> Option<&'static str> {
    match name {
        "id" => Some("`@id` marks this field as the model's primary key."),
        "unique" => Some(
            "`@unique` creates a unique constraint for this field. `@unique<email != null>` makes it a partial unique \
             index: only the rows matching the condition must be unique.",
        ),
        "index" => Some(
            "`@index` creates a standard database index for this field. `@index<archived == false>` indexes only the \
             rows matching the condition.",
        ),
        "fulltext" => Some("`@fulltext` enables native full-text search for this String field."),
        "updated_at" => Some(
            "`@updated_at` sets this DateTime/Date field to the database's current time on every update. Requires `@default(now())`.",
        ),
        "ids" => Some("`@@ids([...])` defines the model's composite primary key."),
        "uniques" => Some(
            "`@@uniques([...])` creates a composite unique constraint. `@@uniques<deleted_at == null>([...])` only \
             constrains the rows matching the condition.",
        ),
        "indexes" => Some(
            "`@@indexes([...])` creates a composite standard index. `@@indexes<...>([...])` indexes only the rows \
             matching the condition.",
        ),
        "fulltexts" => Some("`@@fulltexts([...])` creates a composite full-text index for String fields."),
        "table_name" => Some("`@@table_name(\"...\")` maps the model to a database table name."),
        "with_watch_changes" => Some(
            "`@@with_watch_changes` lets `dinoco::watch` stream the model's changes from the database log (the \
             PostgreSQL WAL or the MySQL binlog). Requires `replication_url` in the model's database block.",
        ),
        "default" => Some("`@default(...)` supplies a literal, enum, or generated default value."),
        "relation" => {
            Some("`@relation(...)` defines foreign keys, references, relation names, and referential actions.")
        }
        "uuid" => Some("`uuid()` generates a UUID value in the Dinoco library."),
        "snowflake" => {
            Some("`snowflake()` generates a distributed Snowflake ID; the database declares `snowflake_node_id`.")
        }
        "autoincrement" => Some("`autoincrement()` delegates integer ID generation to the database."),
        "now" => Some("`now()` uses the current date or UTC timestamp."),
        "Cascade" => Some("Propagates the referenced update or deletion to related rows."),
        "Restrict" => Some("Rejects the update or deletion while related rows exist."),
        "NoAction" => Some("Leaves enforcement timing and behavior to the database."),
        "SetNull" => Some("Sets optional local foreign-key fields to null."),
        "SetDefault" => Some("Sets local foreign-key fields to their declared defaults."),
        _ => None,
    }
}

fn config_description(name: &str) -> Option<&'static str> {
    match name {
        "database" => Some(
            "In schema.dinoco, `database Name { ... }` declares a database. Inside it, `database` is its engine: \
             `postgresql`, `mysql`, or `sqlite`. In a workspace, `database Name` is the one database it runs.",
        ),
        "connection" => Some("PostgreSQL only: `direct` (the default) or `pgbouncer`."),
        "database_url" => Some("The database's URL, read from an environment variable with `env(...)`."),
        "replication_url" => Some("URL of a replication user, for `dinoco::watch` on PostgreSQL and MySQL."),
        "read_replicas" => Some("Read replicas, each `{ database_url = env(...) }`, read in round robin."),
        "prefix" => Some(
            "Prefix of the database's generated Rust names in a multi-database workspace: `billing` makes \
             `Invoice` `BillingInvoice`. Models every database declares alike keep their names.",
        ),
        "models_folder" => Some(
            "The folder, relative to dinoco/, whose `.dinoco` files hold the database's models and enums. Its \
             files share one scope.",
        ),
        "fallback" => Some(
            "The database that takes over when this one can't be reached: it uses this database's models and \
             receives its migrations.",
        ),
        "transform" => {
            Some("`{ file_name = \"...\" }`: the transform of the database's generated code, relative to dinoco/.")
        }
        "file_name" => Some("The transform's file, relative to dinoco/."),
        "snowflake_node_id" => Some("Environment-backed node ID required by `snowflake()`."),
        "with_multi_database" => Some("`with_multi_database true` lets a workspace run the databases in `databases`."),
        "databases" => Some("The databases of a multi-database workspace, in order."),
        "env" => Some("Reads a configuration value from an environment variable."),
        _ => None,
    }
}
