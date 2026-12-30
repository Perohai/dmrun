//! DM Language Server Protocol (LSP) server over JSON-RPC 2.0 stdio framing.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};

use crate::atelier_rpc::{
    create_dmi_file, dmm_scene_file, dmm_search_file, dmm_summary_file, dmm_tile_file,
    inspect_dmi_full, list_dmi_files, list_dmm_files, load_dmi_bundles_batch,
    render_dmi_state_preview, resolve_gags_sprites_batch, save_dmi_file,
};
use crate::code_actions::quick_overlay_diagnostics;
use crate::engine_source::{
    discover_engine_source_root, EngineSourceIndex, EngineSourcePeekMode,
};
use crate::features::{SEMANTIC_TOKEN_MODIFIERS, SEMANTIC_TOKEN_TYPES};
use crate::formatter::{format_document, format_range, FormatOptions};
use crate::rpc::{read_message, write_message};
use crate::workspace::{
    discover_dme, normalize_path, parse_define_arg, path_to_uri, uri_to_path, WorkspaceIndex,
};

#[derive(Debug, Clone)]
pub struct LspConfig {
    pub dme_path: Option<PathBuf>,
    pub defines: Vec<(String, String)>,
    pub reparse_on_change: bool,
    pub validate_icon_states: bool,
    pub engine_source_peek: EngineSourcePeekMode,
    pub engine_source_path: Option<PathBuf>,
    pub locale: String,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            dme_path: None,
            defines: Vec::new(),
            reparse_on_change: true,
            validate_icon_states: true,
            engine_source_peek: EngineSourcePeekMode::HoverAndGoto,
            engine_source_path: None,
            locale: "en".to_owned(),
        }
    }
}

pub struct LspServer {
    config: LspConfig,
    workspace_root: Option<PathBuf>,
    dme_path: Option<PathBuf>,
    defines: Vec<(String, String)>,
    reparse_on_change: bool,
    validate_icon_states: bool,
    engine_source_peek: EngineSourcePeekMode,
    engine_source_path: Option<PathBuf>,
    locale: String,
    engine_source: Option<EngineSourceIndex>,
    engine_source_checked: bool,
    overlays: HashMap<PathBuf, String>,
    index: Option<WorkspaceIndex>,
    published_diag_paths: HashSet<PathBuf>,
    last_published_diags: HashMap<PathBuf, Value>,
    last_saved_hashes: HashMap<PathBuf, u64>,
    bg_reindex_rx: Option<std::sync::mpsc::Receiver<(u64, WorkspaceIndex, Option<PathBuf>)>>,
    bg_reindex_gen: Arc<AtomicU64>,
    shutdown_requested: bool,
}

fn hash_text_fnv(text: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in text.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl LspServer {
    pub fn new(config: LspConfig) -> Self {
        let dme_path = config.dme_path.as_deref().map(normalize_path);
        let defines = config.defines.clone();
        let reparse_on_change = config.reparse_on_change;
        let validate_icon_states = config.validate_icon_states;
        let engine_source_peek = config.engine_source_peek;
        let engine_source_path = config.engine_source_path.clone();
        let locale = config.locale.clone();
        Self {
            config,
            workspace_root: None,
            dme_path,
            defines,
            reparse_on_change,
            validate_icon_states,
            engine_source_peek,
            engine_source_path,
            locale,
            engine_source: None,
            engine_source_checked: false,
            overlays: HashMap::new(),
            index: None,
            published_diag_paths: HashSet::new(),
            last_published_diags: HashMap::new(),
            last_saved_hashes: HashMap::new(),
            bg_reindex_rx: None,
            bg_reindex_gen: Arc::new(AtomicU64::new(0)),
            shutdown_requested: false,
        }
    }

    fn poll_bg_reindex<W: Write>(&mut self, writer: &mut W) -> Result<()> {
        let mut latest: Option<(u64, WorkspaceIndex, Option<PathBuf>)> = None;
        let mut disconnected = false;
        if let Some(rx) = &self.bg_reindex_rx {
            loop {
                match rx.try_recv() {
                    Ok(item) => latest = Some(item),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected || latest.is_some() {
            if disconnected {
                self.bg_reindex_rx = None;
            }
            if let Some((gen, idx, focus)) = latest {
                if gen == self.bg_reindex_gen.load(Ordering::Relaxed) {
                    self.index = Some(idx);
                    self.publish_diagnostics(writer, focus.as_deref())?;
                }
            }
        }
        Ok(())
    }

    fn spawn_bg_reindex(&mut self, focus: Option<PathBuf>) {
        if let Some(dme) = self.dme_path.clone() {
            let gen = self.bg_reindex_gen.fetch_add(1, Ordering::Relaxed) + 1;
            let gen_ref = Arc::clone(&self.bg_reindex_gen);
            let defines = self.defines.clone();
            let overlays = self.overlays.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.bg_reindex_rx = Some(rx);
            std::thread::spawn(move || {
                // Skip superseded rebuild if another save/close arrived before we even start.
                if gen_ref.load(Ordering::Relaxed) != gen {
                    return;
                }
                if let Ok(idx) = WorkspaceIndex::build(&dme, &defines, &overlays) {
                    if gen_ref.load(Ordering::Relaxed) == gen {
                        let _ = tx.send((gen, idx, focus));
                    }
                }
            });
        }
    }

    /// Run the LSP message loop until `exit` or EOF. Returns the process exit code.
    pub fn run<R: BufRead, W: Write>(&mut self, reader: &mut R, writer: &mut W) -> Result<i32> {
        while let Some(msg) = read_message(reader)? {
            self.poll_bg_reindex(writer)?;
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").cloned();
            let params = msg.get("params").cloned().unwrap_or(Value::Null);

            match (method, id) {
                (Some("initialize"), Some(id)) => {
                    let result = self.handle_initialize(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("initialized"), _) => {
                    self.reindex(writer, None)?;
                }
                (Some("shutdown"), Some(id)) => {
                    self.shutdown_requested = true;
                    self.send_result(writer, id, Value::Null)?;
                }
                (Some("exit"), _) => {
                    return Ok(if self.shutdown_requested { 0 } else { 1 });
                }
                (Some("textDocument/didOpen"), _) => {
                    self.handle_did_open(&params, writer)?;
                }
                (Some("textDocument/didChange"), _) => {
                    self.handle_did_change(&params, writer)?;
                }
                (Some("textDocument/didSave"), _) => {
                    self.handle_did_save(&params, writer)?;
                }
                (Some("textDocument/didClose"), _) => {
                    self.handle_did_close(&params, writer)?;
                }
                (Some("textDocument/definition"), Some(id)) => {
                    let result = self.handle_definition(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/typeDefinition"), Some(id)) => {
                    let result = self.handle_type_definition(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/implementation"), Some(id)) => {
                    let result = self.handle_implementation(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/references"), Some(id)) => {
                    let result = self.handle_references(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/hover"), Some(id)) => {
                    let result = self.handle_hover(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/signatureHelp"), Some(id)) => {
                    let result = self.handle_signature_help(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/completion"), Some(id)) => {
                    let result = self.handle_completion(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/prepareRename"), Some(id)) => {
                    let result = self.handle_prepare_rename(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/rename"), Some(id)) => {
                    let result = self.handle_rename(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/semanticTokens/full"), Some(id)) => {
                    let result = self.handle_semantic_tokens(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/codeLens"), Some(id)) => {
                    let result = self.handle_code_lens(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/documentLink"), Some(id)) => {
                    let result = self.handle_document_link(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/documentSymbol"), Some(id)) => {
                    let result = self.handle_document_symbol(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("workspace/symbol"), Some(id)) => {
                    let result = self.handle_workspace_symbol(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/formatting"), Some(id)) => {
                    let result = self.handle_formatting(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/rangeFormatting"), Some(id)) => {
                    let result = self.handle_range_formatting(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/codeAction"), Some(id)) => {
                    let result = self.handle_code_action(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("textDocument/prepareCallHierarchy"), Some(id)) => {
                    let result = self.handle_prepare_call_hierarchy(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("callHierarchy/incomingCalls"), Some(id)) => {
                    let result = self.handle_call_hierarchy_incoming(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("callHierarchy/outgoingCalls"), Some(id)) => {
                    let result = self.handle_call_hierarchy_outgoing(&params);
                    self.send_result(writer, id, result)?;
                }
                // Custom DMRun IDE requests
                (Some("dmrun/callGraph"), Some(id)) => {
                    let result = self.handle_call_graph(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("dmrun/unitTests"), Some(id)) => {
                    let result = self.handle_unit_tests();
                    self.send_result(writer, id, result)?;
                }
                (Some("dmrun/dmm/findPlacements"), Some(id)) => {
                    let result = self.handle_dmm_find_placements(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("dmrun/dmm/region"), Some(id)) => {
                    match self.handle_dmm_region(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/dmm/save"), Some(id)) => {
                    match self.handle_dmm_save(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/objectTree"), Some(id)) => {
                    let result = self.handle_object_tree(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("dmrun/typeAtPosition"), Some(id)) => {
                    let result = self.handle_type_at_position(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("dmrun/stats"), Some(id)) => {
                    self.ensure_indexed();
                    let result = self
                        .index
                        .as_ref()
                        .and_then(|idx| serde_json::to_value(&idx.stats).ok())
                        .unwrap_or(Value::Null);
                    self.send_result(writer, id, result)?;
                }
                (Some("dmrun/dmi/inspect"), Some(id)) => {
                    match self.handle_dmi_inspect(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/dmi/save"), Some(id)) => {
                    match self.handle_dmi_save(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/dmi/create"), Some(id)) => {
                    match self.handle_dmi_create(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/dmi/renderState"), Some(id)) => {
                    match self.handle_dmi_render_state(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/dmi/list"), Some(id)) => {
                    let result = self.handle_dmi_list(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("dmrun/dmm/summary"), Some(id)) => {
                    match self.handle_dmm_summary(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/dmm/tile"), Some(id)) => {
                    match self.handle_dmm_tile(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/dmm/search"), Some(id)) => {
                    match self.handle_dmm_search(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/dmm/list"), Some(id)) => {
                    let result = self.handle_dmm_list(&params);
                    self.send_result(writer, id, result)?;
                }
                (Some("dmrun/dmm/scene"), Some(id)) => {
                    match self.handle_dmm_scene(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/dmi/bundles"), Some(id)) => {
                    match self.handle_dmi_bundles(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("dmrun/sprite/resolve"), Some(id)) => {
                    match self.handle_sprite_resolve(&params) {
                        Ok(val) => self.send_result(writer, id, val)?,
                        Err(err) => self.send_error(writer, id, -32000, &err.to_string())?,
                    }
                }
                (Some("$/cancelRequest"), _) | (Some("$/setTrace"), _) => {}
                (Some(other), Some(id)) => {
                    self.send_error(writer, id, -32601, &format!("method not found: {other}"))?;
                }
                _ => {}
            }
        }
        Ok(0)
    }

    fn handle_initialize(&mut self, params: &Value) -> Value {
        // Determine workspace root from rootUri, workspaceFolders, or rootPath.
        if let Some(root_uri) = params.get("rootUri").and_then(Value::as_str) {
            self.workspace_root = uri_to_path(root_uri);
        } else if let Some(first_folder) = params
            .get("workspaceFolders")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|f| f.get("uri"))
            .and_then(Value::as_str)
        {
            self.workspace_root = uri_to_path(first_folder);
        } else if let Some(root_path) = params.get("rootPath").and_then(Value::as_str) {
            self.workspace_root = Some(normalize_path(Path::new(root_path)));
        }

        // Parse initializationOptions: { dmePath?: string, defines?: string[] | Record<string, string> }
        if let Some(opts) = params.get("initializationOptions") {
            if self.dme_path.is_none() {
                if let Some(dme) = opts
                    .get("dmePath")
                    .or_else(|| opts.get("dme"))
                    .and_then(Value::as_str)
                {
                    let p = PathBuf::from(dme);
                    let resolved = if p.is_absolute() {
                        p
                    } else if let Some(root) = &self.workspace_root {
                        root.join(p)
                    } else {
                        p
                    };
                    self.dme_path = Some(normalize_path(&resolved));
                }
            }
            if let Some(defs) = opts.get("defines") {
                if let Some(arr) = defs.as_array() {
                    for item in arr.iter().filter_map(Value::as_str) {
                        self.defines.push(parse_define_arg(item));
                    }
                } else if let Some(map) = defs.as_object() {
                    for (k, v) in map {
                        let val = match v {
                            Value::String(s) => s.clone(),
                            Value::Null => String::new(),
                            other => other.to_string(),
                        };
                        self.defines.push((k.clone(), val));
                    }
                }
            }
            if let Some(mode) = opts.get("reparseMode").and_then(Value::as_str) {
                self.reparse_on_change = mode != "onSave";
            }
            if let Some(v) = opts.get("validateIconStates").and_then(Value::as_bool) {
                self.validate_icon_states = v;
            }
            if let Some(mode) = opts.get("engineSourcePeek").and_then(Value::as_str) {
                self.engine_source_peek = EngineSourcePeekMode::parse(mode);
            }
            if let Some(sp) = opts.get("engineSourcePath").and_then(Value::as_str) {
                let trimmed = sp.trim();
                if !trimmed.is_empty() {
                    self.engine_source_path = Some(PathBuf::from(trimmed));
                }
            }
            if let Some(loc) = opts.get("locale").and_then(Value::as_str) {
                self.locale = loc.to_ascii_lowercase();
            }
        }

        if self.dme_path.is_none() {
            if let Some(root) = &self.workspace_root {
                self.dme_path = discover_dme(root);
            }
        }

        json!({
            "capabilities": {
                "textDocumentSync": {
                    "openClose": true,
                    "change": 1,
                    "save": { "includeText": true }
                },
                "definitionProvider": true,
                "typeDefinitionProvider": true,
                "implementationProvider": true,
                "referencesProvider": true,
                "hoverProvider": true,
                "signatureHelpProvider": {
                    "triggerCharacters": ["(", ","]
                },
                "completionProvider": {
                    "triggerCharacters": ["/", ".", ":", "\"", "'"]
                },
                "renameProvider": {
                    "prepareProvider": true
                },
                "semanticTokensProvider": {
                    "legend": {
                        "tokenTypes": SEMANTIC_TOKEN_TYPES,
                        "tokenModifiers": SEMANTIC_TOKEN_MODIFIERS
                    },
                    "full": true
                },
                "codeLensProvider": {
                    "resolveProvider": false
                },
                "documentLinkProvider": {
                    "resolveProvider": false
                },
                "documentSymbolProvider": true,
                "workspaceSymbolProvider": true,
                "documentFormattingProvider": true,
                "documentRangeFormattingProvider": true,
                "codeActionProvider": {
                    "codeActionKinds": ["quickfix", "refactor.extract"]
                },
                "callHierarchyProvider": true
            },
            "serverInfo": {
                "name": "dmrun-lsp",
                "version": env!("CARGO_PKG_VERSION")
            }
        })
    }

    fn handle_did_open<W: Write>(&mut self, params: &Value, writer: &mut W) -> Result<()> {
        let Some(td) = params.get("textDocument") else {
            return Ok(());
        };
        let Some(uri) = td.get("uri").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(text) = td.get("text").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(path) = uri_to_path(uri) else {
            return Ok(());
        };

        // Discover `.dme` from the file's directory or parent if not set yet.
        if self.dme_path.is_none() {
            self.dme_path = discover_dme_upwards(&path);
        }

        let disk_matches = std::fs::read_to_string(&path).ok().as_deref() == Some(text);
        self.last_saved_hashes
            .entry(path.clone())
            .or_insert_with(|| hash_text_fnv(text));
        self.overlays.insert(path.clone(), text.to_owned());

        let small_ws = self.index.as_ref().is_none_or(|i| i.stats.files <= 200);
        let is_tracked = self
            .index
            .as_ref()
            .is_some_and(|i| i.included_files.contains(&path));
        if self.index.is_none() || (!disk_matches && small_ws && is_tracked) {
            self.reindex(writer, Some(&path))?;
        } else {
            // Index is already current; publish diagnostics for this opened file.
            self.publish_for_file(writer, &path)?;
        }
        Ok(())
    }

    fn handle_did_change<W: Write>(&mut self, params: &Value, writer: &mut W) -> Result<()> {
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(path) = uri_to_path(uri) else {
            return Ok(());
        };
        let Some(changes) = params.get("contentChanges").and_then(Value::as_array) else {
            return Ok(());
        };

        let mut text = self
            .overlays
            .get(&path)
            .cloned()
            .or_else(|| std::fs::read_to_string(&path).ok())
            .unwrap_or_default();

        for change in changes {
            let Some(new_text) = change.get("text").and_then(Value::as_str) else {
                continue;
            };
            if let Some(range) = change.get("range") {
                apply_incremental_change(&mut text, range, new_text);
            } else {
                text = new_text.to_owned();
            }
        }
        self.overlays.insert(path.clone(), text);
        self.last_saved_hashes.remove(&path);
        // On small workspaces (<=200 files), reindex immediately for live diagnostics;
        // on large SS13 codebases (10k+ files), run fast (<2ms) single-file syntax overlay
        // diagnostics immediately and serve completion/signatureHelp/hover/tokens from
        // `self.overlays`, deferring full workspace re-parse to `didSave`.
        let small_ws = self.index.as_ref().is_none_or(|i| i.stats.files <= 200);
        if self.reparse_on_change && small_ws {
            self.reindex(writer, Some(&path))?;
        } else if !small_ws {
            self.publish_overlay_syntax_diagnostics(writer, &path)?;
        }
        Ok(())
    }

    fn handle_did_save<W: Write>(&mut self, params: &Value, writer: &mut W) -> Result<()> {
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(path) = uri_to_path(uri) else {
            return Ok(());
        };
        let saved_text = if let Some(text) = params.get("text").and_then(Value::as_str) {
            self.overlays.insert(path.clone(), text.to_owned());
            Some(text.to_owned())
        } else {
            self.overlays.remove(&path);
            std::fs::read_to_string(&path).ok()
        };
        let new_hash = saved_text.as_deref().map(hash_text_fnv);
        if self.index.is_some()
            && new_hash.is_some()
            && self.last_saved_hashes.get(&path) == new_hash.as_ref()
        {
            // Content is byte-for-byte identical to the last indexed version:
            // skip full workspace re-parse and publish only this file's cached diagnostics (~0.1ms)!
            self.publish_for_file(writer, &path)?;
            return Ok(());
        }
        if let Some(h) = new_hash {
            self.last_saved_hashes.insert(path.clone(), h);
        }
        let large_ws = self.index.as_ref().is_some_and(|i| i.stats.files > 200);
        if large_ws {
            // Never freeze the single-threaded LSP stdio loop for 7s on large SS13 saves:
            // rebuild the WorkspaceIndex asynchronously on a background worker thread while
            // hover/completion/formatting/codeAction continue serving from overlays in <5ms!
            self.spawn_bg_reindex(Some(path));
            return Ok(());
        }
        self.reindex(writer, Some(&path))
    }

    fn handle_did_close<W: Write>(&mut self, params: &Value, writer: &mut W) -> Result<()> {
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(path) = uri_to_path(uri) else {
            return Ok(());
        };
        let prev = self.overlays.remove(&path);
        let disk = std::fs::read_to_string(&path).ok();
        if prev != disk {
            let large_ws = self.index.as_ref().is_some_and(|i| i.stats.files > 200);
            if large_ws {
                // Re-publish disk diagnostics for this closed file immediately and avoid
                // blocking unrelated buffer-local requests with a 7s synchronous reparse!
                self.publish_for_file(writer, &path)?;
                self.spawn_bg_reindex(Some(path));
            } else {
                self.reindex(writer, Some(&path))?;
            }
        }
        Ok(())
    }

    fn ensure_indexed(&mut self) {
        if self.index.is_none() {
            if let Some(dme) = &self.dme_path {
                if let Ok(idx) = WorkspaceIndex::build(dme, &self.defines, &self.overlays) {
                    self.index = Some(idx);
                }
            }
        }
    }

    fn reindex<W: Write>(&mut self, writer: &mut W, focus_file: Option<&Path>) -> Result<()> {
        let Some(dme) = self.dme_path.clone() else {
            return Ok(());
        };
        match WorkspaceIndex::build(&dme, &self.defines, &self.overlays) {
            Ok(idx) => {
                self.index = Some(idx);
                self.publish_diagnostics(writer, focus_file)?;
            }
            Err(err) => {
                if let Some(uri) = path_to_uri(&dme) {
                    self.send_notification(
                        writer,
                        "textDocument/publishDiagnostics",
                        json!({
                            "uri": uri,
                            "diagnostics": [{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 1 }
                                },
                                "severity": 1,
                                "source": "dmrun-lang",
                                "message": err.to_string()
                            }]
                        }),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn publish_diagnostics<W: Write>(
        &mut self,
        writer: &mut W,
        focus_file: Option<&Path>,
    ) -> Result<()> {
        let Some(index) = &self.index else {
            return Ok(());
        };
        let mut current_map = index.lsp_diagnostics_map();
        if let Some(focus) = focus_file {
            let rel_focus = focus
                .strip_prefix(&index.env_dir)
                .unwrap_or(focus)
                .to_string_lossy()
                .replace('\\', "/");
            for d in index.semantic_diagnostics(Some(&rel_focus)) {
                let line0 = d.line.saturating_sub(1);
                let col0 = d.column.saturating_sub(1);
                current_map.entry(d.file).or_default().push(json!({
                    "range": {
                        "start": { "line": line0, "character": col0 },
                        "end": { "line": line0, "character": col0 + 1 }
                    },
                    "severity": d.severity.lsp_code(),
                    "source": "dmrun-check",
                    "code": d.code,
                    "message": d.message,
                }));
            }
        }
        if self.validate_icon_states {
            for (dmi_path, dmi_diags) in index.dmi_diagnostics_map() {
                current_map
                    .entry(dmi_path.clone())
                    .or_default()
                    .extend(dmi_diags.iter().cloned());
            }
        }
        let mut next_published = HashSet::new();

        // Clear previously errored files that now have 0 diagnostics.
        let mut cleared: Vec<PathBuf> = self
            .published_diag_paths
            .iter()
            .filter(|p| !current_map.contains_key(*p))
            .cloned()
            .collect();
        cleared.sort();
        for path in cleared {
            self.last_published_diags.remove(&path);
            if let Some(uri) = path_to_uri(&path) {
                self.send_notification(
                    writer,
                    "textDocument/publishDiagnostics",
                    json!({ "uri": uri, "diagnostics": [] }),
                )?;
            }
        }

        // Publish only changed URIs (delta diff) to avoid re-broadcasting 60+ unchanged files on every save.
        let mut focus_published = false;
        let focus_norm = focus_file.map(normalize_path);
        for (path, diags) in &current_map {
            let is_focus = focus_norm.as_deref() == Some(path.as_path());
            if is_focus {
                focus_published = true;
            }
            next_published.insert(path.clone());
            let val = Value::Array(diags.clone());
            let unchanged = !is_focus && self.last_published_diags.get(path) == Some(&val);
            if !unchanged {
                self.last_published_diags.insert(path.clone(), val);
                if let Some(uri) = path_to_uri(path) {
                    self.send_notification(
                        writer,
                        "textDocument/publishDiagnostics",
                        json!({ "uri": uri, "diagnostics": diags }),
                    )?;
                }
            }
        }

        // Ensure the actively edited/opened file gets an explicit empty diagnostics
        // notification if it had no errors and wasn't already cleared above.
        if let Some(focus) = focus_norm {
            if !focus_published && !self.published_diag_paths.contains(&focus) {
                if let Some(uri) = path_to_uri(&focus) {
                    self.send_notification(
                        writer,
                        "textDocument/publishDiagnostics",
                        json!({ "uri": uri, "diagnostics": [] }),
                    )?;
                }
            }
        }

        self.published_diag_paths = next_published;
        Ok(())
    }

    fn publish_for_file<W: Write>(&self, writer: &mut W, path: &Path) -> Result<()> {
        let norm = normalize_path(path);
        let mut diags = self
            .index
            .as_ref()
            .and_then(|idx| idx.lsp_diagnostics_map().remove(&norm))
            .unwrap_or_default();
        if self.validate_icon_states {
            if let Some(dmi) = self
                .index
                .as_ref()
                .and_then(|idx| idx.dmi_diagnostics_map().get(&norm))
            {
                diags.extend(dmi.iter().cloned());
            }
        }
        if let Some(uri) = path_to_uri(&norm) {
            self.send_notification(
                writer,
                "textDocument/publishDiagnostics",
                json!({ "uri": uri, "diagnostics": diags }),
            )?;
        }
        Ok(())
    }

    fn publish_overlay_syntax_diagnostics<W: Write>(
        &mut self,
        writer: &mut W,
        path: &Path,
    ) -> Result<()> {
        let norm = normalize_path(path);
        let Some(text) = self.overlays.get(&norm) else {
            return Ok(());
        };
        let mut diags = quick_overlay_diagnostics(text);
        if let Some(idx) = &self.index {
            if let Some(base) = idx.lsp_diagnostics_map().remove(&norm) {
                diags.extend(base);
            }
            if self.validate_icon_states {
                if let Some(dmi) = idx.dmi_diagnostics_map().get(&norm) {
                    diags.extend(dmi.iter().cloned());
                }
            }
        }
        let val = Value::Array(diags.clone());
        let had_published = self.published_diag_paths.contains(&norm);
        if diags.is_empty() && !had_published {
            return Ok(());
        }
        if self.last_published_diags.get(&norm) == Some(&val) {
            return Ok(());
        }
        if diags.is_empty() {
            self.published_diag_paths.remove(&norm);
            self.last_published_diags.remove(&norm);
        } else {
            self.published_diag_paths.insert(norm.clone());
            self.last_published_diags.insert(norm.clone(), val);
        }
        if let Some(uri) = path_to_uri(&norm) {
            self.send_notification(
                writer,
                "textDocument/publishDiagnostics",
                json!({ "uri": uri, "diagnostics": diags }),
            )?;
        }
        Ok(())
    }

    fn ensure_engine_source(&mut self) {
        if self.engine_source_checked || self.engine_source_peek == EngineSourcePeekMode::Off {
            return;
        }
        self.engine_source_checked = true;
        if let Some(root) = discover_engine_source_root(
            self.engine_source_path.as_deref(),
            self.workspace_root.as_deref(),
        ) {
            self.engine_source = Some(EngineSourceIndex::build(&root));
        }
    }

    fn handle_definition(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return Value::Null;
        };
        if let Some(loc) = self
            .index
            .as_ref()
            .and_then(|idx| idx.goto_definition(&path, line, col, &self.overlays))
        {
            return loc;
        }
        if self.engine_source_peek.allow_goto() {
            self.ensure_engine_source();
            if let (Some(idx), Some(engine)) = (&self.index, &self.engine_source) {
                if let Some(hit) = idx.engine_source_hit_at(engine, &path, line, col, &self.overlays) {
                    if let Some(loc) = hit.to_lsp_location() {
                        return loc;
                    }
                }
            }
        }
        Value::Null
    }

    fn handle_hover(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return Value::Null;
        };
        let mut base_hover = self
            .index
            .as_ref()
            .and_then(|idx| idx.hover(&path, line, col, &self.overlays));

        if self.engine_source_peek.allow_hover() {
            self.ensure_engine_source();
            if let (Some(idx), Some(engine)) = (&self.index, &self.engine_source) {
                if let Some(hit) = idx.engine_source_hit_at(engine, &path, line, col, &self.overlays) {
                    let snippet_md = hit.to_hover_markdown(&self.locale);
                    match base_hover.as_mut() {
                        Some(val) => {
                            if let Some(existing) = val
                                .pointer("/contents/value")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                            {
                                val["contents"]["value"] =
                                    Value::String(format!("{existing}\n\n{snippet_md}"));
                            }
                        }
                        None => {
                            base_hover = Some(json!({
                                "contents": {
                                    "kind": "markdown",
                                    "value": snippet_md
                                }
                            }));
                        }
                    }
                }
            }
        }

        base_hover.unwrap_or(Value::Null)
    }

    fn handle_completion(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return json!([]);
        };
        self.index
            .as_ref()
            .map(|idx| idx.completion(&path, line, col, &self.overlays))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_document_symbol(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return json!([]);
        };
        let Some(path) = uri_to_path(uri) else {
            return json!([]);
        };
        self.index
            .as_ref()
            .map(|idx| idx.document_symbols(&path))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_workspace_symbol(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let query = params.get("query").and_then(Value::as_str).unwrap_or("");
        self.index
            .as_ref()
            .map(|idx| idx.workspace_symbols(query))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_type_definition(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return Value::Null;
        };
        self.index
            .as_ref()
            .and_then(|idx| idx.type_definition(&path, line, col, &self.overlays))
            .unwrap_or(Value::Null)
    }

    fn handle_implementation(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return json!([]);
        };
        self.index
            .as_ref()
            .map(|idx| idx.implementation(&path, line, col, &self.overlays))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_references(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return json!([]);
        };
        let include_decl = params
            .pointer("/context/includeDeclaration")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.index
            .as_ref()
            .map(|idx| idx.references(&path, line, col, include_decl, &self.overlays))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_signature_help(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return Value::Null;
        };
        self.index
            .as_ref()
            .map(|idx| idx.signature_help(&path, line, col, &self.overlays))
            .unwrap_or(Value::Null)
    }

    fn handle_prepare_rename(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return Value::Null;
        };
        self.index
            .as_ref()
            .map(|idx| idx.prepare_rename(&path, line, col, &self.overlays))
            .unwrap_or(Value::Null)
    }

    fn handle_rename(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return Value::Null;
        };
        let Some(new_name) = params.get("newName").and_then(Value::as_str) else {
            return Value::Null;
        };
        self.index
            .as_ref()
            .map(|idx| idx.rename(&path, line, col, new_name, &self.overlays))
            .unwrap_or(Value::Null)
    }

    fn handle_semantic_tokens(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
        else {
            return json!({ "data": [] });
        };
        let Some(path) = uri_to_path(uri) else {
            return json!({ "data": [] });
        };
        self.index
            .as_ref()
            .map(|idx| idx.semantic_tokens_full(&path, &self.overlays))
            .unwrap_or_else(|| json!({ "data": [] }))
    }

    fn handle_code_lens(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
        else {
            return json!([]);
        };
        let Some(path) = uri_to_path(uri) else {
            return json!([]);
        };
        self.index
            .as_ref()
            .map(|idx| idx.code_lens(&path))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_document_link(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
        else {
            return json!([]);
        };
        let Some(path) = uri_to_path(uri) else {
            return json!([]);
        };
        self.index
            .as_ref()
            .map(|idx| idx.document_links(&path, &self.overlays))
            .unwrap_or_else(|| json!([]))
    }

    fn read_overlay_or_disk(&self, path: &Path) -> Option<String> {
        let norm = normalize_path(path);
        if let Some(text) = self.overlays.get(&norm) {
            return Some(text.clone());
        }
        std::fs::read_to_string(&norm).ok()
    }

    fn handle_formatting(&self, params: &Value) -> Value {
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
        else {
            return json!([]);
        };
        let Some(path) = uri_to_path(uri) else {
            return json!([]);
        };
        let Some(text) = self.read_overlay_or_disk(&path) else {
            return json!([]);
        };
        let opts = FormatOptions::from_lsp_value(params.get("options").unwrap_or(&Value::Null));
        Value::Array(format_document(&text, opts))
    }

    fn handle_range_formatting(&self, params: &Value) -> Value {
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
        else {
            return json!([]);
        };
        let Some(path) = uri_to_path(uri) else {
            return json!([]);
        };
        let Some(text) = self.read_overlay_or_disk(&path) else {
            return json!([]);
        };
        let Some(start_line) = params.pointer("/range/start/line").and_then(Value::as_u64) else {
            return json!([]);
        };
        let Some(end_line) = params.pointer("/range/end/line").and_then(Value::as_u64) else {
            return json!([]);
        };
        let opts = FormatOptions::from_lsp_value(params.get("options").unwrap_or(&Value::Null));
        Value::Array(format_range(&text, start_line as u32, end_line as u32, opts))
    }

    fn handle_code_action(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
        else {
            return json!([]);
        };
        let Some(path) = uri_to_path(uri) else {
            return json!([]);
        };
        let range = params.get("range").unwrap_or(&Value::Null);
        let diagnostics: Vec<Value> = params
            .pointer("/context/diagnostics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.index
            .as_ref()
            .map(|idx| Value::Array(idx.code_actions(&path, range, &diagnostics, &self.overlays)))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_prepare_call_hierarchy(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some((path, line, col)) = extract_text_doc_pos(params) else {
            return Value::Null;
        };
        self.index
            .as_ref()
            .map(|idx| idx.prepare_call_hierarchy(&path, line, col, &self.overlays))
            .unwrap_or(Value::Null)
    }

    fn handle_call_hierarchy_incoming(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some(item) = params.get("item") else {
            return json!([]);
        };
        self.index
            .as_ref()
            .map(|idx| idx.call_hierarchy_incoming(item, &self.overlays))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_call_hierarchy_outgoing(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some(item) = params.get("item") else {
            return json!([]);
        };
        self.index
            .as_ref()
            .map(|idx| idx.call_hierarchy_outgoing(item, &self.overlays))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_call_graph(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let pos_opt = extract_text_doc_pos(params).or_else(|| {
            let uri = params.get("uri").and_then(Value::as_str)?;
            let path = uri_to_path(uri)?;
            let line = params.get("line").and_then(Value::as_u64)? as u32;
            let col = params
                .get("character")
                .or_else(|| params.get("column"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            Some((path, line, col))
        });
        let Some((path, line, col)) = pos_opt else {
            return json!({ "root": "", "root_label": "", "nodes": [], "edges": [], "truncated": false });
        };
        let depth = params.get("depth").and_then(Value::as_u64).unwrap_or(1) as usize;
        self.index
            .as_ref()
            .map(|idx| idx.call_graph_json(&path, line, col, depth, &self.overlays))
            .unwrap_or_else(|| {
                json!({ "root": "", "root_label": "", "nodes": [], "edges": [], "truncated": false })
            })
    }

    fn handle_unit_tests(&mut self) -> Value {
        self.ensure_indexed();
        self.index
            .as_ref()
            .map(WorkspaceIndex::discover_unit_tests)
            .unwrap_or_else(|| {
                json!({
                    "dme_path": "",
                    "requires_unit_tests_define": false,
                    "total": 0,
                    "tests": []
                })
            })
    }

    fn handle_dmm_find_placements(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let type_path = params
            .get("typePath")
            .or_else(|| params.get("type_path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let include_subtypes = params
            .get("includeSubtypes")
            .or_else(|| params.get("include_subtypes"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(200) as usize;
        self.index
            .as_ref()
            .map(|idx| idx.find_dmm_placements(type_path, include_subtypes, limit))
            .unwrap_or_else(|| {
                json!({
                    "type_path": type_path,
                    "total_maps_matched": 0,
                    "total_placements": 0,
                    "truncated": false,
                    "placements": []
                })
            })
    }

    fn dispatch_atelier_dmm_post(&self, route: &str, params: &Value) -> Result<Value> {
        let full_path = self.resolve_rpc_path(params)?;
        let candidate_roots: Vec<PathBuf> = [
            self.index.as_ref().map(|i| i.env_dir.clone()),
            self.workspace_root.clone(),
            full_path.parent().map(Path::to_path_buf),
        ]
        .into_iter()
        .flatten()
        .collect();

        let mut chosen: Option<(PathBuf, String)> = None;
        for root in candidate_roots {
            let norm_root = normalize_path(&root);
            if let Ok(rel) = full_path.strip_prefix(&norm_root) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if !rel_str.is_empty() && !rel_str.starts_with("..") {
                    chosen = Some((norm_root, rel_str));
                    break;
                }
            }
        }
        let (root, rel_path) = chosen.ok_or_else(|| {
            anyhow::anyhow!(
                "failed to resolve workspace-relative DMM path for '{}'",
                full_path.display()
            )
        })?;

        let mut payload = params.clone();
        if let Some(map) = payload.as_object_mut() {
            map.insert("path".to_owned(), Value::String(rel_path));
            map.remove("uri");
        }
        let body_bytes = serde_json::to_vec(&payload)?;
        let resp = dmrun_atelier::dispatch_http("POST", route, "", &body_bytes, &root)
            .ok_or_else(|| anyhow::anyhow!("atelier route not found: {route}"))?;
        let parsed: Value = serde_json::from_slice(&resp.body)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&resp.body).to_string() }));
        if resp.status >= 400 {
            let msg = parsed
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("atelier {route} failed with HTTP {}", resp.status));
            return Err(anyhow::anyhow!(msg));
        }
        Ok(parsed)
    }

    fn handle_dmm_region(&self, params: &Value) -> Result<Value> {
        self.dispatch_atelier_dmm_post("/api/v1/atelier/dmm/region", params)
    }

    fn handle_dmm_save(&self, params: &Value) -> Result<Value> {
        self.dispatch_atelier_dmm_post("/api/v1/atelier/dmm/save", params)
    }

    fn handle_object_tree(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let parent_path = params.get("path").and_then(Value::as_str).unwrap_or("");
        let include_builtins = params
            .get("includeBuiltins")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let include_inherited = params
            .get("includeInherited")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let filter = params.get("filter").and_then(Value::as_str);
        self.index
            .as_ref()
            .map(|idx| idx.object_tree_children(parent_path, include_builtins, include_inherited, filter))
            .unwrap_or_else(|| json!([]))
    }

    fn handle_type_at_position(&mut self, params: &Value) -> Value {
        self.ensure_indexed();
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return Value::Null;
        };
        let Some(path) = uri_to_path(uri) else {
            return Value::Null;
        };
        let line0 = params.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
        self.index
            .as_ref()
            .map(|idx| idx.type_at_position(&path, line0, &self.overlays))
            .unwrap_or(Value::Null)
    }

    fn resolve_rpc_path(&self, params: &Value) -> Result<PathBuf> {
        if let Some(uri) = params.get("uri").and_then(Value::as_str) {
            if let Some(p) = uri_to_path(uri) {
                return Ok(p);
            }
        }
        let raw = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing required `path` or `uri` parameter"))?;
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            Ok(normalize_path(&p))
        } else if let Some(root) = self
            .index
            .as_ref()
            .map(|i| &i.env_dir)
            .or(self.workspace_root.as_ref())
        {
            Ok(normalize_path(&root.join(p)))
        } else {
            Ok(normalize_path(&p))
        }
    }

    fn handle_dmi_inspect(&self, params: &Value) -> Result<Value> {
        let path = self.resolve_rpc_path(params)?;
        inspect_dmi_full(&path)
    }

    fn handle_dmi_save(&self, params: &Value) -> Result<Value> {
        let path = self.resolve_rpc_path(params)?;
        let width = params
            .get("width")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("missing `width`"))? as u32;
        let height = params
            .get("height")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("missing `height`"))? as u32;
        let states: Vec<dmrun_atelier::DmiStateDto> = serde_json::from_value(
            params
                .get("states")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing `states`"))?,
        )?;
        let png_base64 = params
            .get("png_base64")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing `png_base64`"))?;
        let res = save_dmi_file(&path, width, height, &states, png_base64)?;
        Ok(serde_json::to_value(res)?)
    }

    fn handle_dmi_create(&self, params: &Value) -> Result<Value> {
        let path = self.resolve_rpc_path(params)?;
        let width = params.get("width").and_then(Value::as_u64).unwrap_or(32) as u32;
        let height = params.get("height").and_then(Value::as_u64).unwrap_or(32) as u32;
        let initial_state = params
            .get("initial_state")
            .and_then(Value::as_str)
            .unwrap_or("idle");
        let dirs = params.get("dirs").and_then(Value::as_u64).unwrap_or(1) as u32;
        let frames = params.get("frames").and_then(Value::as_u64).unwrap_or(1) as u32;
        let res = create_dmi_file(&path, width, height, initial_state, dirs, frames)?;
        Ok(serde_json::to_value(res)?)
    }

    fn handle_dmi_render_state(&self, params: &Value) -> Result<Value> {
        let path = self.resolve_rpc_path(params)?;
        let state = params.get("state").and_then(Value::as_str);
        let dir = params.get("dir").and_then(Value::as_u64).unwrap_or(0) as u32;
        let frame = params.get("frame").and_then(Value::as_u64).unwrap_or(0) as u32;
        let scale = params.get("scale").and_then(Value::as_u64).map(|s| s as u32);
        let preview = render_dmi_state_preview(&path, state, dir, frame, scale)?;
        Ok(serde_json::to_value(preview)?)
    }

    fn handle_dmi_list(&self, params: &Value) -> Value {
        let root = self
            .index
            .as_ref()
            .map(|i| i.env_dir.clone())
            .or_else(|| self.workspace_root.clone());
        let Some(root) = root else {
            return json!([]);
        };
        let query = params.get("query").and_then(Value::as_str);
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(500) as usize;
        serde_json::to_value(list_dmi_files(&root, query, limit)).unwrap_or_else(|_| json!([]))
    }

    fn handle_dmm_summary(&self, params: &Value) -> Result<Value> {
        let path = self.resolve_rpc_path(params)?;
        let z = params.get("z").and_then(Value::as_i64).unwrap_or(1) as i32;
        let res = dmm_summary_file(&path, z)?;
        Ok(serde_json::to_value(res)?)
    }

    fn handle_dmm_tile(&self, params: &Value) -> Result<Value> {
        let path = self.resolve_rpc_path(params)?;
        let x = params
            .get("x")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow::anyhow!("missing `x`"))? as i32;
        let y = params
            .get("y")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow::anyhow!("missing `y`"))? as i32;
        let z = params.get("z").and_then(Value::as_i64).unwrap_or(1) as i32;
        let res = dmm_tile_file(&path, x, y, z)?;
        Ok(serde_json::to_value(res)?)
    }

    fn handle_dmm_search(&self, params: &Value) -> Result<Value> {
        let path = self.resolve_rpc_path(params)?;
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing `query`"))?;
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
        let res = dmm_search_file(&path, query, limit)?;
        Ok(serde_json::to_value(res)?)
    }

    fn handle_dmm_list(&self, params: &Value) -> Value {
        let root = self
            .index
            .as_ref()
            .map(|i| i.env_dir.clone())
            .or_else(|| self.workspace_root.clone());
        let Some(root) = root else {
            return json!([]);
        };
        let query = params.get("query").and_then(Value::as_str);
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(500) as usize;
        serde_json::to_value(list_dmm_files(&root, query, limit)).unwrap_or_else(|_| json!([]))
    }

    fn handle_dmm_scene(&mut self, params: &Value) -> Result<Value> {
        self.ensure_indexed();
        let path = self.resolve_rpc_path(params)?;
        let z = params.get("z").and_then(Value::as_i64).unwrap_or(1) as i32;
        let res = dmm_scene_file(
            &path,
            z,
            self.index.as_ref(),
            self.workspace_root.as_deref(),
        )?;
        Ok(serde_json::to_value(res)?)
    }

    fn handle_dmi_bundles(&mut self, params: &Value) -> Result<Value> {
        self.ensure_indexed();
        let root = params
            .get("assetRoot")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| self.index.as_ref().map(|i| i.env_dir.clone()))
            .or_else(|| self.workspace_root.clone())
            .ok_or_else(|| anyhow::anyhow!("no asset root available for dmrun/dmi/bundles"))?;
        let paths: Vec<String> = params
            .get("paths")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let res = load_dmi_bundles_batch(&root, &paths)?;
        Ok(serde_json::to_value(res)?)
    }

    fn handle_sprite_resolve(&mut self, params: &Value) -> Result<Value> {
        self.ensure_indexed();
        let root = params
            .get("assetRoot")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| self.index.as_ref().map(|i| i.env_dir.clone()))
            .or_else(|| self.workspace_root.clone())
            .ok_or_else(|| anyhow::anyhow!("no asset root available for dmrun/sprite/resolve"))?;
        let items: Vec<dmrun_atelier::sprite_batch::SpriteResolveItemRequest> =
            serde_json::from_value(
                params
                    .get("items")
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new())),
            )?;
        let res = resolve_gags_sprites_batch(&root, &items)?;
        Ok(serde_json::to_value(res)?)
    }

    fn send_result<W: Write>(&self, writer: &mut W, id: Value, result: Value) -> Result<()> {
        write_message(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }),
        )?;
        Ok(())
    }

    fn send_error<W: Write>(
        &self,
        writer: &mut W,
        id: Value,
        code: i32,
        message: &str,
    ) -> Result<()> {
        write_message(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": code,
                    "message": message
                }
            }),
        )?;
        Ok(())
    }

    fn send_notification<W: Write>(
        &self,
        writer: &mut W,
        method: &str,
        params: Value,
    ) -> Result<()> {
        write_message(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params
            }),
        )?;
        Ok(())
    }

    pub fn config(&self) -> &LspConfig {
        &self.config
    }
}

fn extract_text_doc_pos(params: &Value) -> Option<(PathBuf, u32, u32)> {
    let uri = params
        .get("textDocument")
        .and_then(|td| td.get("uri"))
        .and_then(Value::as_str)?;
    let path = uri_to_path(uri)?;
    let pos = params.get("position")?;
    let line = pos.get("line").and_then(Value::as_u64)? as u32;
    let col = pos.get("character").and_then(Value::as_u64)? as u32;
    Some((path, line, col))
}

fn discover_dme_upwards(file: &Path) -> Option<PathBuf> {
    if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("dme")) {
        return Some(normalize_path(file));
    }
    let mut dir = file.parent();
    for _ in 0..5 {
        let Some(d) = dir else { break };
        if let Some(found) = discover_dme(d) {
            return Some(found);
        }
        dir = d.parent();
    }
    None
}

fn apply_incremental_change(text: &mut String, range: &Value, replacement: &str) {
    let Some(start_line) = range.pointer("/start/line").and_then(Value::as_u64) else {
        return;
    };
    let Some(start_char) = range.pointer("/start/character").and_then(Value::as_u64) else {
        return;
    };
    let Some(end_line) = range.pointer("/end/line").and_then(Value::as_u64) else {
        return;
    };
    let Some(end_char) = range.pointer("/end/character").and_then(Value::as_u64) else {
        return;
    };
    let start_offset = lsp_pos_to_byte_offset(text, start_line as usize, start_char as usize);
    let end_offset = lsp_pos_to_byte_offset(text, end_line as usize, end_char as usize);
    if start_offset <= end_offset && end_offset <= text.len() {
        text.replace_range(start_offset..end_offset, replacement);
    }
}

fn lsp_pos_to_byte_offset(text: &str, target_line: usize, target_utf16_col: usize) -> usize {
    let mut line = 0usize;
    let mut line_start = 0usize;
    for (idx, ch) in text.char_indices() {
        if line == target_line {
            line_start = idx;
            break;
        }
        if ch == '\n' {
            line += 1;
            line_start = idx + 1;
        }
    }
    if line < target_line {
        return text.len();
    }
    let mut col = 0usize;
    for (rel_idx, ch) in text[line_start..].char_indices() {
        if col >= target_utf16_col || ch == '\n' {
            return line_start + rel_idx;
        }
        col += ch.len_utf16();
    }
    text.len()
}
