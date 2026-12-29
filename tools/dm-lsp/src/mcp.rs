//! Unified Model Context Protocol (MCP) server for DMRun.
//!
//! Exposes DMRun's complete toolchain over newline-delimited JSON-RPC 2.0 stdio:
//! - DM semantic intelligence & diagnostics (`WorkspaceIndex` / `dmrun-lsp` kernel)
//! - DMRun Rust engine source peek (`EngineSourceIndex`)
//! - DMM engineering linter, lossless DMM/TGM inspector & atomic patcher (`dmrun-atelier`)
//! - Lossless DMI sprite sheet inspector/creator & GAGS inspector (`dmrun-atelier`)
//! - Live interactive runtime debugging (`dmrun-dap` DAP bridge)
//! - Headless world execution, live hot-reload (`/admin/reload`), and replay/snapshot inspection

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use dm::ast::ProcDeclKind;
use dm::Severity;
use serde_json::{json, Value};

use crate::engine_source::{discover_engine_source_root, EngineSourceIndex};
use crate::rpc::{read_message, write_message};
use crate::workspace::{
    detects_ss13_cbt, discover_dme, format_constant, format_proc_signature, format_var_detail,
    load_dmrun_defines, normalize_path, parse_define_arg, SymbolKind, WorkspaceIndex,
};

const MCP_DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_DAP_EVENTS: usize = 250;

#[derive(Debug, Clone, Default)]
pub struct McpConfig {
    pub workspace_root: Option<PathBuf>,
    pub dme_path: Option<PathBuf>,
    pub defines: Vec<(String, String)>,
    pub dmrun_bin: Option<PathBuf>,
    pub dap_bin: Option<PathBuf>,
    pub engine_source_path: Option<PathBuf>,
}

struct CachedWorkspace {
    dme_path: PathBuf,
    defines: Vec<(String, String)>,
    index: WorkspaceIndex,
}

struct DapSharedState {
    responses: HashMap<i64, Value>,
    events: VecDeque<Value>,
    exited: bool,
}

struct ManagedDapSession {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    next_seq: i64,
    shared: Arc<(Mutex<DapSharedState>, Condvar)>,
    _reader: JoinHandle<()>,
    dme_path: String,
}

impl ManagedDapSession {
    fn spawn(dap_bin: &Path, dme_path: String) -> Result<Self> {
        let mut child = Command::new(dap_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to spawn dmrun-dap at {}", dap_bin.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("dmrun-dap stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("dmrun-dap stdout unavailable"))?;

        let shared = Arc::new((
            Mutex::new(DapSharedState {
                responses: HashMap::new(),
                events: VecDeque::new(),
                exited: false,
            }),
            Condvar::new(),
        ));
        let reader_shared = Arc::clone(&shared);
        let reader = thread::spawn(move || {
            let mut br = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_message(&mut br) {
                let (lock, cv) = &*reader_shared;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                match msg.get("type").and_then(Value::as_str) {
                    Some("response") => {
                        if let Some(req_seq) = msg.get("request_seq").and_then(Value::as_i64) {
                            guard.responses.insert(req_seq, msg);
                        }
                    }
                    Some("event") => {
                        if guard.events.len() >= MAX_DAP_EVENTS {
                            guard.events.pop_front();
                        }
                        guard.events.push_back(msg);
                    }
                    _ => {}
                }
                cv.notify_all();
            }
            let (lock, cv) = &*reader_shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.exited = true;
            cv.notify_all();
        });

        Ok(Self {
            child,
            stdin: BufWriter::new(stdin),
            next_seq: 1,
            shared,
            _reader: reader,
            dme_path,
        })
    }

    fn request(&mut self, command: &str, arguments: Value, timeout: Duration) -> Result<Value> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let payload = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        });
        write_message(&mut self.stdin, &payload)?;

        let (lock, cv) = &*self.shared;
        let deadline = Instant::now() + timeout;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(resp) = guard.responses.remove(&seq) {
                return Ok(resp);
            }
            if guard.exited {
                bail!("dmrun-dap exited before answering '{command}'");
            }
            let now = Instant::now();
            if now >= deadline {
                bail!("timed out waiting for dmrun-dap '{command}' response");
            }
            let (next_guard, _) = cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }

    fn wait_for_event(&self, names: &[&str], timeout: Duration) -> Vec<Value> {
        let (lock, cv) = &*self.shared;
        let deadline = Instant::now() + timeout;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let matched = guard.events.iter().any(|ev| {
                ev.get("event")
                    .and_then(Value::as_str)
                    .is_some_and(|e| names.contains(&e))
            });
            if matched || guard.exited || Instant::now() >= deadline {
                return guard.events.drain(..).collect();
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            let (next_guard, _) = cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }

    fn drain_events(&self) -> Vec<Value> {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.events.drain(..).collect()
    }

    fn stop(mut self) {
        let _ = self.request("terminate", json!({}), Duration::from_secs(2));
        let _ = self.request("disconnect", json!({ "terminateDebuggee": true }), Duration::from_secs(2));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ManagedDapSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct McpServer {
    config: McpConfig,
    workspace_cache: Option<CachedWorkspace>,
    engine_source: Option<EngineSourceIndex>,
    engine_source_checked: bool,
    dap: Option<ManagedDapSession>,
}

impl McpServer {
    pub fn new(config: McpConfig) -> Self {
        Self {
            config,
            workspace_cache: None,
            engine_source: None,
            engine_source_checked: false,
            dap: None,
        }
    }

    /// Run the MCP newline-delimited JSON-RPC 2.0 stdio loop until EOF.
    pub fn run<R: BufRead, W: Write>(&mut self, reader: &mut R, writer: &mut W) -> Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(err) => {
                    self.write_json_line(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": Value::Null,
                            "error": { "code": -32700, "message": format!("Parse error: {err}") }
                        }),
                    )?;
                    continue;
                }
            };

            let id = msg.get("id").cloned();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let params = msg.get("params").cloned().unwrap_or(Value::Null);

            // Notifications have no id and expect no reply.
            let Some(req_id) = id else {
                continue;
            };

            let reply = match method {
                "initialize" => self.handle_initialize(&params),
                "ping" => Ok(json!({})),
                "tools/list" => Ok(json!({ "tools": tool_definitions() })),
                "tools/call" => Ok(self.handle_tool_call(&params)),
                "resources/list" => Ok(json!({ "resources": [] })),
                "prompts/list" => Ok(json!({ "prompts": [] })),
                _ => Err((-32601, format!("Method not found: {method}"))),
            };

            let frame = match reply {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": req_id, "result": result }),
                Err((code, message)) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": code, "message": message }
                }),
            };
            self.write_json_line(writer, &frame)?;
        }

        if let Some(session) = self.dap.take() {
            session.stop();
        }
        Ok(())
    }

    fn write_json_line<W: Write>(&self, writer: &mut W, value: &Value) -> Result<()> {
        let line = serde_json::to_string(value)?;
        writer.write_all(line.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        Ok(())
    }

    fn handle_initialize(&self, params: &Value) -> std::result::Result<Value, (i32, String)> {
        let client_proto = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(MCP_DEFAULT_PROTOCOL_VERSION);
        let protocol_version = match client_proto {
            "2024-11-05" | "2025-03-26" | "2025-06-18" => client_proto,
            _ => MCP_DEFAULT_PROTOCOL_VERSION,
        };
        Ok(json!({
            "protocolVersion": protocol_version,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "dmrun-mcp",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "Unified DMRun toolchain server for DreamMaker / SS13 codebases. Use dm_workspace_info, dm_diagnostics, dm_type_info, dm_symbol_search, dm_inspect_position, and dm_references for semantic DM analysis; dm_engine_source to inspect DMRun Rust engine implementations; dm_dmm_lint, dm_dmm_inspect, dm_dmm_patch, dm_dmi_inspect, and dm_gags_inspect for lossless map/sprite operations; dm_run_headless, dm_hot_reload, dm_inspect_artifact, and dm_debug_session for headless testing, live reload, and interactive DAP debugging."
        }))
    }

    fn handle_tool_call(&mut self, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let outcome = match name {
            "dm_workspace_info" => self.tool_workspace_info(&args),
            "dm_diagnostics" => self.tool_diagnostics(&args),
            "dm_type_info" => self.tool_type_info(&args),
            "dm_symbol_search" => self.tool_symbol_search(&args),
            "dm_inspect_position" => self.tool_inspect_position(&args),
            "dm_references" => self.tool_references(&args),
            "dm_engine_source" => self.tool_engine_source(&args),
            "dm_dmm_lint" => self.tool_dmm_lint(&args),
            "dm_dmm_inspect" => self.tool_dmm_inspect(&args),
            "dm_dmm_patch" => self.tool_dmm_patch(&args),
            "dm_dmi_inspect" => self.tool_dmi_inspect(&args),
            "dm_gags_inspect" => self.tool_gags_inspect(&args),
            "dm_run_headless" => self.tool_run_headless(&args),
            "dm_hot_reload" => self.tool_hot_reload(&args),
            "dm_inspect_artifact" => self.tool_inspect_artifact(&args),
            "dm_debug_session" => self.tool_debug_session(&args),
            _ => Err(anyhow!("unknown tool '{name}'")),
        };

        match outcome {
            Ok(data) => {
                let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": data,
                    "isError": false
                })
            }
            Err(err) => json!({
                "content": [{ "type": "text", "text": format!("{err:#}") }],
                "isError": true
            }),
        }
    }

    // -----------------------------------------------------------------------
    // Workspace Resolution & Caching
    // -----------------------------------------------------------------------

    fn resolve_workspace_root(&self, args: &Value) -> Result<PathBuf> {
        if let Some(ws) = args.get("workspace").and_then(Value::as_str) {
            let p = PathBuf::from(ws);
            if p.is_file() {
                return Ok(normalize_path(p.parent().unwrap_or_else(|| Path::new("."))));
            }
            return Ok(normalize_path(&p));
        }
        if let Some(dme) = args.get("dme").and_then(Value::as_str) {
            let p = PathBuf::from(dme);
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    return Ok(normalize_path(parent));
                }
            }
        }
        if let Some(root) = &self.config.workspace_root {
            return Ok(normalize_path(root));
        }
        if let Some(dme) = &self.config.dme_path {
            if let Some(parent) = dme.parent() {
                return Ok(normalize_path(parent));
            }
        }
        Ok(normalize_path(&std::env::current_dir()?))
    }

    fn resolve_dme_and_defines(&self, args: &Value) -> Result<(PathBuf, Vec<(String, String)>)> {
        let ws_root = self.resolve_workspace_root(args)?;
        let dme_path = if let Some(raw) = args.get("dme").and_then(Value::as_str) {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                normalize_path(&p)
            } else {
                normalize_path(&ws_root.join(p))
            }
        } else if let Some(ws) = args.get("workspace").and_then(Value::as_str) {
            let p = PathBuf::from(ws);
            if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dme")) {
                normalize_path(&p)
            } else {
                discover_dme(&ws_root).ok_or_else(|| {
                    anyhow!("no .dme project file found under {}", ws_root.display())
                })?
            }
        } else if let Some(cfg_dme) = &self.config.dme_path {
            normalize_path(cfg_dme)
        } else {
            discover_dme(&ws_root).ok_or_else(|| {
                anyhow!("no .dme project file found under {}", ws_root.display())
            })?
        };

        if !dme_path.is_file() {
            bail!("DME file not found: {}", dme_path.display());
        }

        let mut defines = self.config.defines.clone();
        if let Some(arr) = args.get("defines").and_then(Value::as_array) {
            for item in arr {
                if let Some(spec) = item.as_str() {
                    let parsed = parse_define_arg(spec);
                    if !defines.iter().any(|(k, _)| k == &parsed.0) {
                        defines.push(parsed);
                    }
                }
            }
        }
        if let Some(dme_dir) = dme_path.parent() {
            for (k, v) in load_dmrun_defines(dme_dir) {
                if !defines.iter().any(|(ek, _)| ek == &k) {
                    defines.push((k, v));
                }
            }
        }
        let auto_cbt = args
            .get("auto_detect_defines")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if auto_cbt && detects_ss13_cbt(&dme_path) && !defines.iter().any(|(k, _)| k == "CBT") {
            defines.push(("CBT".to_owned(), "1".to_owned()));
        }

        Ok((dme_path, defines))
    }

    fn ensure_index(&mut self, args: &Value, force_refresh: bool) -> Result<&WorkspaceIndex> {
        let (dme_path, defines) = self.resolve_dme_and_defines(args)?;
        let hit = !force_refresh
            && self
                .workspace_cache
                .as_ref()
                .is_some_and(|c| c.dme_path == dme_path && c.defines == defines);
        if !hit {
            let index = WorkspaceIndex::build(&dme_path, &defines, &HashMap::new())?;
            self.workspace_cache = Some(CachedWorkspace {
                dme_path,
                defines,
                index,
            });
        }
        Ok(&self.workspace_cache.as_ref().unwrap().index)
    }

    fn ensure_engine_source(&mut self, args: &Value) -> Option<&EngineSourceIndex> {
        if let Some(explicit) = args.get("engine_source_path").and_then(Value::as_str) {
            if let Some(root) = discover_engine_source_root(Some(Path::new(explicit)), None) {
                let needs_rebuild = self
                    .engine_source
                    .as_ref()
                    .is_none_or(|idx| idx.root != root);
                if needs_rebuild {
                    self.engine_source = Some(EngineSourceIndex::build(&root));
                    self.engine_source_checked = true;
                }
            }
        }
        if !self.engine_source_checked {
            self.engine_source_checked = true;
            let ws_root = self.resolve_workspace_root(args).ok();
            if let Some(root) = discover_engine_source_root(
                self.config.engine_source_path.as_deref(),
                ws_root.as_deref(),
            ) {
                self.engine_source = Some(EngineSourceIndex::build(&root));
            }
        }
        self.engine_source.as_ref()
    }

    // -----------------------------------------------------------------------
    // 1. Workspace & Semantic Intelligence Tools (LSP Kernel)
    // -----------------------------------------------------------------------

    fn tool_workspace_info(&mut self, args: &Value) -> Result<Value> {
        let refresh = args
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (_, defines) = self.resolve_dme_and_defines(args)?;
        let index = self.ensure_index(args, refresh)?;
        let defines_list: Vec<String> = defines
            .iter()
            .map(|(k, v)| if v == "1" { k.clone() } else { format!("{k}={v}") })
            .collect();
        Ok(json!({
            "dme_path": index.dme_path.display().to_string(),
            "env_dir": index.env_dir.display().to_string(),
            "defines": defines_list,
            "stats": index.stats,
            "included_files_count": index.included_files.len(),
        }))
    }

    fn tool_diagnostics(&mut self, args: &Value) -> Result<Value> {
        let refresh = args
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let include_dmi = args
            .get("include_dmi_validation")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let file_filter = args
            .get("file")
            .and_then(Value::as_str)
            .map(|s| s.replace('\\', "/").to_ascii_lowercase());
        let severity_filter = args
            .get("severity")
            .and_then(Value::as_str)
            .unwrap_or("all")
            .to_ascii_lowercase();
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 1000) as usize;

        let index = self.ensure_index(args, refresh)?;
        let mut items: Vec<Value> = Vec::new();
        let mut total_errors = 0usize;
        let mut total_warnings = 0usize;

        let mut sorted_files: Vec<&PathBuf> = index.diagnostics.keys().collect();
        sorted_files.sort();
        for path in sorted_files {
            let rel = path
                .strip_prefix(&index.env_dir)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            if let Some(ref f) = file_filter {
                if !rel.to_ascii_lowercase().contains(f) {
                    continue;
                }
            }
            if let Some(entries) = index.diagnostics.get(path) {
                for entry in entries {
                    let sev = match entry.severity {
                        Severity::Error => {
                            total_errors += 1;
                            "error"
                        }
                        Severity::Warning => {
                            total_warnings += 1;
                            "warning"
                        }
                        Severity::Info => "info",
                        Severity::Hint => "hint",
                    };
                    if severity_filter != "all" && sev != severity_filter {
                        continue;
                    }
                    if items.len() < limit {
                        items.push(json!({
                            "source": "dmrun-lang",
                            "file": rel,
                            "line": entry.line,
                            "column": entry.column,
                            "severity": sev,
                            "message": entry.message,
                        }));
                    }
                }
            }
        }

        let mut dmi_issues = 0usize;
        if include_dmi {
            for (path, diags) in index.dmi_diagnostics_map() {
                let rel = path
                    .strip_prefix(&index.env_dir)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if let Some(ref f) = file_filter {
                    if !rel.to_ascii_lowercase().contains(f) {
                        continue;
                    }
                }
                for d in diags {
                    dmi_issues += 1;
                    let sev = match d.get("severity").and_then(Value::as_u64) {
                        Some(1) => "error",
                        Some(2) => "warning",
                        _ => "info",
                    };
                    if severity_filter != "all" && sev != severity_filter {
                        continue;
                    }
                    if items.len() < limit {
                        let line = d
                            .pointer("/range/start/line")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            + 1;
                        let col = d
                            .pointer("/range/start/character")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            + 1;
                        items.push(json!({
                            "source": "dmrun-dmi",
                            "file": rel,
                            "line": line,
                            "column": col,
                            "severity": sev,
                            "message": d.get("message").and_then(Value::as_str).unwrap_or(""),
                        }));
                    }
                }
            }
        }

        Ok(json!({
            "dme_path": index.dme_path.display().to_string(),
            "total_errors": total_errors,
            "total_warnings": total_warnings,
            "dmi_validation_issues": dmi_issues,
            "returned": items.len(),
            "diagnostics": items,
        }))
    }

    fn tool_type_info(&mut self, args: &Value) -> Result<Value> {
        let raw_path = args
            .get("type_path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required 'type_path' (e.g. '/obj/machinery/door')"))?;
        let include_inherited = args
            .get("include_inherited")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 500) as usize;

        let index = self.ensure_index(args, false)?;
        let norm = if raw_path.starts_with('/') {
            raw_path.to_owned()
        } else {
            format!("/{raw_path}")
        };
        let ty = index
            .tree
            .find(&norm)
            .ok_or_else(|| anyhow!("DM type not found: {norm}"))?;

        let mut parents = Vec::new();
        let mut cur = ty.parent_type_without_root();
        while let Some(p) = cur {
            parents.push(p.path.clone());
            cur = p.parent_type_without_root();
        }

        let mut subtypes: Vec<String> = ty.children().map(|c| c.path.clone()).collect();
        subtypes.sort();
        let total_subtypes = subtypes.len();
        subtypes.truncate(limit);

        let mut vars: BTreeMap<String, Value> = BTreeMap::new();
        let mut procs: BTreeMap<String, Value> = BTreeMap::new();

        let mut chain = vec![ty];
        if include_inherited {
            let mut p = ty.parent_type_without_root();
            while let Some(anc) = p {
                chain.push(anc);
                p = anc.parent_type_without_root();
            }
        }

        for node in chain {
            let owner = node.path.clone();
            for (vname, tvar) in &node.vars {
                if vars.contains_key(vname) {
                    continue;
                }
                let val = tvar
                    .value
                    .constant
                    .as_ref()
                    .map(format_constant)
                    .unwrap_or_default();
                let loc = index.location_path(tvar.value.location).map(|p| {
                    format!(
                        "{}:{}",
                        p.strip_prefix(&index.env_dir)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .replace('\\', "/"),
                        tvar.value.location.line
                    )
                });
                vars.insert(
                    vname.clone(),
                    json!({
                        "name": vname,
                        "owner": owner,
                        "detail": format_var_detail(vname, tvar),
                        "default": val,
                        "location": loc,
                    }),
                );
            }
            for (pname, tproc) in &node.procs {
                if procs.contains_key(pname) {
                    continue;
                }
                let kind = tproc.declaration.as_ref().map(|d| match d.kind {
                    ProcDeclKind::Proc => "proc",
                    ProcDeclKind::Verb => "verb",
                });
                let first_val = tproc.value.first();
                let sig = first_val
                    .map(|pv| {
                        format_proc_signature(&owner, pname, tproc.declaration.as_deref(), pv)
                    })
                    .unwrap_or_else(|| format!("{pname}()"));
                let loc = first_val.and_then(|pv| {
                    index.location_path(pv.location).map(|p| {
                        format!(
                            "{}:{}",
                            p.strip_prefix(&index.env_dir)
                                .unwrap_or(p)
                                .to_string_lossy()
                                .replace('\\', "/"),
                            pv.location.line
                        )
                    })
                });
                procs.insert(
                    pname.clone(),
                    json!({
                        "name": pname,
                        "owner": owner,
                        "kind": kind.unwrap_or("override"),
                        "signature": sig,
                        "location": loc,
                    }),
                );
            }
        }

        let location = index.location_path(ty.location).map(|p| {
            format!(
                "{}:{}",
                p.strip_prefix(&index.env_dir)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/"),
                ty.location.line
            )
        });

        let icon_info = index.resolve_type_icon_info(ty).map(|(p, state)| {
            json!({
                "icon": p.strip_prefix(&index.env_dir).unwrap_or(&p).to_string_lossy().replace('\\', "/"),
                "icon_state": state,
            })
        });

        let vars_vec: Vec<Value> = vars.into_values().take(limit).collect();
        let procs_vec: Vec<Value> = procs.into_values().take(limit).collect();

        Ok(json!({
            "type_path": ty.path,
            "location": location,
            "parents": parents,
            "icon": icon_info,
            "total_subtypes": total_subtypes,
            "subtypes": subtypes,
            "vars_count": vars_vec.len(),
            "vars": vars_vec,
            "procs_count": procs_vec.len(),
            "procs": procs_vec,
        }))
    }

    fn tool_symbol_search(&mut self, args: &Value) -> Result<Value> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let kind_filter = args
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("all")
            .to_ascii_lowercase();
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .clamp(1, 300) as usize;

        let index = self.ensure_index(args, false)?;
        let mut results: Vec<Value> = Vec::new();

        for sym in &index.all_symbols {
            let kind_str = match sym.kind {
                SymbolKind::Class => "type",
                SymbolKind::Method | SymbolKind::Function => "proc",
                SymbolKind::Field | SymbolKind::Variable => "var",
                SymbolKind::Constant => "macro",
            };
            if kind_filter != "all" && kind_str != kind_filter {
                continue;
            }
            if !query.is_empty()
                && !sym.name.to_ascii_lowercase().contains(&query)
                && !sym.container.to_ascii_lowercase().contains(&query)
            {
                continue;
            }
            let rel = sym
                .path
                .strip_prefix(&index.env_dir)
                .unwrap_or(&sym.path)
                .to_string_lossy()
                .replace('\\', "/");
            results.push(json!({
                "name": sym.name,
                "kind": kind_str,
                "container": sym.container,
                "detail": sym.detail,
                "file": rel,
                "line": sym.start_line + 1,
                "column": sym.start_col + 1,
            }));
            if results.len() >= limit {
                break;
            }
        }

        Ok(json!({
            "query": query,
            "kind": kind_filter,
            "count": results.len(),
            "symbols": results,
        }))
    }

    fn tool_inspect_position(&mut self, args: &Value) -> Result<Value> {
        let raw_file = args
            .get("file")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required 'file'"))?;
        let line1 = args
            .get("line")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("missing required 1-based 'line'"))?;
        let col1 = args
            .get("column")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let line0 = line1.saturating_sub(1) as u32;
        let col0 = col1.saturating_sub(1) as u32;

        // Warm engine source index before borrowing workspace index.
        let _ = self.ensure_engine_source(args);
        let _ = self.ensure_index(args, false)?;
        let index = &self.workspace_cache.as_ref().unwrap().index;
        let engine_src = self.engine_source.as_ref();

        let full_path = resolve_input_file_for_index(index, raw_file);
        let overlays = HashMap::new();

        let hover = index.hover(&full_path, line0, col0, &overlays);
        let definitions = index.goto_definition(&full_path, line0, col0, &overlays);
        let type_def = index.type_definition(&full_path, line0, col0, &overlays);
        let implementations = index.implementation(&full_path, line0, col0, &overlays);
        let engine_hit = engine_src.and_then(|es| {
            index
                .engine_source_hit_at(es, &full_path, line0, col0, &overlays)
                .map(|hit| {
                    json!({
                        "label": hit.label,
                        "file": hit.rel_path,
                        "line": hit.line,
                        "snippet": hit.snippet,
                    })
                })
        });

        Ok(json!({
            "file": full_path.strip_prefix(&index.env_dir).unwrap_or(&full_path).to_string_lossy().replace('\\', "/"),
            "line": line1,
            "column": col1,
            "hover": hover.as_ref().and_then(|h| h.pointer("/contents/value")).cloned().unwrap_or(Value::Null),
            "definitions": definitions,
            "type_definition": type_def,
            "implementations": implementations,
            "engine_source": engine_hit,
        }))
    }

    fn tool_references(&mut self, args: &Value) -> Result<Value> {
        let raw_file = args
            .get("file")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required 'file'"))?;
        let line1 = args
            .get("line")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("missing required 1-based 'line'"))?;
        let col1 = args
            .get("column")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let include_decl = args
            .get("include_declaration")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 500) as usize;

        let index = self.ensure_index(args, false)?;
        let full_path = resolve_input_file_for_index(index, raw_file);
        let refs_val = index.references(
            &full_path,
            line1.saturating_sub(1) as u32,
            col1.saturating_sub(1) as u32,
            include_decl,
            &HashMap::new(),
        );
        let mut refs: Vec<Value> = refs_val
            .as_array()
            .cloned()
            .unwrap_or_default();
        let total = refs.len();
        refs.truncate(limit);
        Ok(json!({
            "total": total,
            "returned": refs.len(),
            "references": refs,
        }))
    }

    fn tool_engine_source(&mut self, args: &Value) -> Result<Value> {
        let kind = args
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("proc")
            .to_ascii_lowercase();
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required 'name'"))?;
        let owner_type = args
            .get("owner_type")
            .and_then(Value::as_str)
            .unwrap_or("");

        let Some(es) = self.ensure_engine_source(args) else {
            bail!("DMRun engine source repository not found (set DMRUN_SOURCE_ROOT or pass engine_source_path)");
        };
        let hit = match kind.as_str() {
            "proc" | "method" => es.lookup_proc(owner_type, name),
            "rustg" | "rust_g" => es.lookup_rustg(name),
            "var" => es.lookup_var(name),
            "type" => es.lookup_type(name),
            _ => bail!("unsupported kind '{kind}' (expected proc, method, var, type, or rustg)"),
        };

        match hit {
            Some(h) => Ok(json!({
                "found": true,
                "label": h.label,
                "file": h.rel_path,
                "abs_path": h.file.display().to_string(),
                "line": h.line,
                "snippet": h.snippet,
            })),
            None => Ok(json!({
                "found": false,
                "kind": kind,
                "name": name,
                "owner_type": owner_type,
            })),
        }
    }

    // -----------------------------------------------------------------------
    // 2. Atelier Asset Tools (DMM Lint / Inspect / Patch, DMI, GAGS)
    // -----------------------------------------------------------------------

    fn call_atelier(
        &self,
        args: &Value,
        method: &str,
        route: &str,
        query: &str,
        body: Value,
    ) -> Result<Value> {
        let ws = self.resolve_workspace_root(args)?;
        let bytes = if method == "POST" {
            serde_json::to_vec(&body)?
        } else {
            Vec::new()
        };
        let resp = dmrun_atelier::dispatch_http(method, route, query, &bytes, &ws)
            .ok_or_else(|| anyhow!("atelier route not found: {method} {route}"))?;
        let parsed: Value = serde_json::from_slice(&resp.body)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&resp.body) }));
        if resp.status >= 400 {
            let msg = parsed
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("atelier error");
            bail!("atelier HTTP {}: {msg}", resp.status);
        }
        Ok(parsed)
    }

    fn tool_dmm_lint(&self, args: &Value) -> Result<Value> {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required workspace-relative 'path' to .dmm file"))?;
        let mut body = json!({ "path": path });
        if let Some(z) = args.get("z").and_then(Value::as_u64) {
            body["z"] = json!(z);
        }
        if let Some(dme) = args.get("dme").and_then(Value::as_str) {
            body["dme"] = json!(dme);
        }
        if let Some(max_issues) = args.get("max_issues").and_then(Value::as_u64) {
            body["max_issues"] = json!(max_issues);
        }
        self.call_atelier(args, "POST", "/api/v1/atelier/dmm/lint", "", body)
    }

    fn tool_dmm_inspect(&self, args: &Value) -> Result<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("summary");
        match action {
            "list" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200);
                let qs = format!("q={}&limit={}", url_encode(q), limit);
                self.call_atelier(args, "GET", "/api/v1/atelier/dmm/list", &qs, Value::Null)
            }
            "stations" => {
                self.call_atelier(args, "GET", "/api/v1/atelier/dmm/stations", "", Value::Null)
            }
            "summary" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'path'"))?;
                let z = args.get("z").and_then(Value::as_i64).unwrap_or(1);
                let qs = format!("path={}&z={}", url_encode(path), z);
                self.call_atelier(args, "GET", "/api/v1/atelier/dmm/summary", &qs, Value::Null)
            }
            "tile" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'path'"))?;
                let x = args
                    .get("x")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("missing required 'x'"))?;
                let y = args
                    .get("y")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("missing required 'y'"))?;
                let z = args.get("z").and_then(Value::as_i64).unwrap_or(1);
                let qs = format!("path={}&x={}&y={}&z={}", url_encode(path), x, y, z);
                self.call_atelier(args, "GET", "/api/v1/atelier/dmm/tile", &qs, Value::Null)
            }
            "search" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'path'"))?;
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'query'"))?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100);
                let qs = format!(
                    "path={}&q={}&limit={}",
                    url_encode(path),
                    url_encode(query),
                    limit
                );
                self.call_atelier(args, "GET", "/api/v1/atelier/dmm/search", &qs, Value::Null)
            }
            other => bail!("unsupported dm_dmm_inspect action '{other}' (expected list, stations, summary, tile, search)"),
        }
    }

    fn tool_dmm_patch(&self, args: &Value) -> Result<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required 'action' (read_region, save, or create)"))?;
        let mut payload = args.clone();
        if let Some(map) = payload.as_object_mut() {
            map.remove("action");
            map.remove("workspace");
        }
        let route = match action {
            "read_region" => "/api/v1/atelier/dmm/region",
            "save" => "/api/v1/atelier/dmm/save",
            "create" => "/api/v1/atelier/dmm/create",
            other => bail!("unsupported dm_dmm_patch action '{other}' (expected read_region, save, create)"),
        };
        self.call_atelier(args, "POST", route, "", payload)
    }

    fn tool_dmi_inspect(&self, args: &Value) -> Result<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("inspect");
        match action {
            "list" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200);
                let qs = format!("q={}&limit={}", url_encode(q), limit);
                self.call_atelier(args, "GET", "/api/v1/atelier/dmi/tree", &qs, Value::Null)
            }
            "inspect" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'path'"))?;
                let qs = format!("path={}", url_encode(path));
                self.call_atelier(args, "GET", "/api/v1/atelier/dmi/meta", &qs, Value::Null)
            }
            "create" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'path'"))?;
                let body = json!({
                    "path": path,
                    "width": args.get("width").and_then(Value::as_u64).unwrap_or(32),
                    "height": args.get("height").and_then(Value::as_u64).unwrap_or(32),
                    "initial_state": args.get("initial_state").and_then(Value::as_str).unwrap_or("idle"),
                    "dirs": args.get("dirs").and_then(Value::as_u64).unwrap_or(1),
                    "frames": args.get("frames").and_then(Value::as_u64).unwrap_or(1),
                });
                self.call_atelier(args, "POST", "/api/v1/atelier/dmi/create", "", body)
            }
            other => bail!("unsupported dm_dmi_inspect action '{other}' (expected list, inspect, create)"),
        }
    }

    fn tool_gags_inspect(&self, args: &Value) -> Result<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("list");
        match action {
            "list" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200);
                let qs = format!("q={}&limit={}", url_encode(q), limit);
                self.call_atelier(args, "GET", "/api/v1/atelier/gags/list", &qs, Value::Null)
            }
            "inspect" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'path'"))?;
                let qs = format!("path={}", url_encode(path));
                self.call_atelier(args, "GET", "/api/v1/atelier/gags/config", &qs, Value::Null)
            }
            other => bail!("unsupported dm_gags_inspect action '{other}' (expected list, inspect)"),
        }
    }

    // -----------------------------------------------------------------------
    // 3. Engine Runtime, Hot Reload, and Replay/Snapshot Inspection
    // -----------------------------------------------------------------------

    fn resolve_binary(&self, explicit: Option<&Path>, env_key: &str, name: &str) -> Result<PathBuf> {
        if let Some(p) = explicit {
            if p.is_file() {
                return Ok(p.to_path_buf());
            }
        }
        if let Ok(env_val) = std::env::var(env_key) {
            let p = PathBuf::from(env_val.trim());
            if p.is_file() {
                return Ok(p);
            }
        }
        let exe_name = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_owned()
        };
        if let Ok(cur) = std::env::current_exe() {
            if let Some(dir) = cur.parent() {
                let sib = dir.join(&exe_name);
                if sib.is_file() {
                    return Ok(sib);
                }
            }
        }
        if let Some(ws) = &self.config.workspace_root {
            for rel in [
                format!("target/release/{exe_name}"),
                format!("target/debug/{exe_name}"),
            ] {
                let p = ws.join(rel);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            let home_p = PathBuf::from(home);
            for rel in [
                format!(".local/bin/{exe_name}"),
                format!(".cargo/bin/{exe_name}"),
            ] {
                let p = home_p.join(rel);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let cand = dir.join(&exe_name);
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
        bail!("could not locate '{exe_name}' binary (set {env_key} or add it to PATH)")
    }

    fn tool_run_headless(&self, args: &Value) -> Result<Value> {
        let (dme_path, defines) = self.resolve_dme_and_defines(args)?;
        let explicit_bin = args
            .get("dmrun_bin")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        let dmrun_bin = self.resolve_binary(
            explicit_bin.as_deref().or(self.config.dmrun_bin.as_deref()),
            "DMRUN_BIN",
            "dmrun",
        )?;

        let ticks = args.get("ticks").and_then(Value::as_u64).unwrap_or(20);
        let lenient = args
            .get("lenient")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(2, 180);

        let mut cmd = Command::new(&dmrun_bin);
        cmd.arg("run")
            .arg(&dme_path)
            .arg("--headless")
            .arg("--ticks")
            .arg(ticks.to_string());
        if lenient {
            cmd.arg("--lenient");
        }
        for (k, v) in &defines {
            cmd.arg("-D")
                .arg(if v == "1" { k.clone() } else { format!("{k}={v}") });
        }
        if let Some(extra) = args.get("extra_args").and_then(Value::as_array) {
            for item in extra {
                if let Some(s) = item.as_str() {
                    cmd.arg(s);
                }
            }
        }
        if let Some(dir) = dme_path.parent() {
            cmd.current_dir(dir);
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let started = Instant::now();
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {}", dmrun_bin.display()))?;
        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let out_handle = thread::spawn(move || {
            let mut s = String::new();
            if let Some(ref mut p) = out_pipe {
                let _ = p.read_to_string(&mut s);
            }
            s
        });
        let err_handle = thread::spawn(move || {
            let mut s = String::new();
            if let Some(ref mut p) = err_pipe {
                let _ = p.read_to_string(&mut s);
            }
            s
        });

        let deadline = started + Duration::from_secs(timeout_secs);
        let mut timed_out = false;
        let exit_code = loop {
            match child.try_wait()? {
                Some(status) => break status.code().unwrap_or(-1),
                None if Instant::now() >= deadline => {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break -1;
                }
                None => thread::sleep(Duration::from_millis(25)),
            }
        };

        let stdout = out_handle.join().unwrap_or_default();
        let stderr = err_handle.join().unwrap_or_default();
        let runtime_errors: Vec<String> = stdout
            .lines()
            .chain(stderr.lines())
            .filter(|l| {
                let low = l.to_ascii_lowercase();
                low.contains("runtime error")
                    || low.contains("error:")
                    || low.contains("panic")
                    || low.contains("crash(")
            })
            .take(50)
            .map(str::to_owned)
            .collect();

        Ok(json!({
            "dme_path": dme_path.display().to_string(),
            "dmrun_bin": dmrun_bin.display().to_string(),
            "ticks": ticks,
            "exit_code": exit_code,
            "timed_out": timed_out,
            "elapsed_ms": started.elapsed().as_millis(),
            "runtime_error_count": runtime_errors.len(),
            "runtime_errors": runtime_errors,
            "stdout_tail": tail_chars(&stdout, 6000),
            "stderr_tail": tail_chars(&stderr, 4000),
        }))
    }

    fn tool_hot_reload(&self, args: &Value) -> Result<Value> {
        let base_url = args
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("http://127.0.0.1:8380")
            .trim_end_matches('/');
        let token = args.get("token").and_then(Value::as_str);
        let target_path = args.get("path").and_then(Value::as_str);

        let full_url = match target_path {
            Some(p) if !p.trim().is_empty() => {
                format!("{base_url}/admin/reload?path={}", url_encode(p.trim()))
            }
            _ => format!("{base_url}/admin/reload"),
        };
        let (status, body) = http_post_json(&full_url, token, Duration::from_secs(15))?;
        let parsed: Value = serde_json::from_str(&body)
            .unwrap_or_else(|_| json!({ "raw": body }));
        Ok(json!({
            "status": status,
            "endpoint": full_url,
            "report": parsed,
        }))
    }

    fn tool_inspect_artifact(&self, args: &Value) -> Result<Value> {
        let kind = args
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required 'kind' ('replay' or 'snapshot')"))?;
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required 'path'"))?;
        let flag = match kind {
            "replay" => "--replay-inspect",
            "snapshot" => "--snapshot-inspect",
            other => bail!("unsupported kind '{other}' (expected 'replay' or 'snapshot')"),
        };
        let dmrun_bin = self.resolve_binary(self.config.dmrun_bin.as_deref(), "DMRUN_BIN", "dmrun")?;
        let output = Command::new(&dmrun_bin)
            .args(["run", flag, path])
            .output()
            .with_context(|| format!("failed to run {}", dmrun_bin.display()))?;
        if !output.status.success() {
            bail!(
                "dmrun {flag} failed (exit {:?}): {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let parsed: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|_| json!({ "raw": stdout.trim() }));
        Ok(parsed)
    }

    // -----------------------------------------------------------------------
    // 4. Live Interactive Debugging (DAP Kernel via sibling `dmrun-dap`)
    // -----------------------------------------------------------------------

    fn tool_debug_session(&mut self, args: &Value) -> Result<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                anyhow!(
                    "missing required 'action' (start, set_breakpoints, set_function_breakpoints, continue, pause, step, stack_trace, variables, evaluate, events, stop)"
                )
            })?;
        let wait_ms = args
            .get("wait_ms")
            .and_then(Value::as_u64)
            .unwrap_or(2000)
            .clamp(50, 30_000);

        match action {
            "start" => {
                if let Some(prev) = self.dap.take() {
                    prev.stop();
                }
                let (dme_path, defines) = self.resolve_dme_and_defines(args)?;
                let dap_bin =
                    self.resolve_binary(self.config.dap_bin.as_deref(), "DMRUN_DAP_PATH", "dmrun-dap")?;
                let dmrun_bin =
                    self.resolve_binary(self.config.dmrun_bin.as_deref(), "DMRUN_BIN", "dmrun")?;

                let mut session =
                    ManagedDapSession::spawn(&dap_bin, dme_path.display().to_string())?;
                let init_resp = session.request(
                    "initialize",
                    json!({
                        "clientID": "dmrun-mcp",
                        "adapterID": "dmrun",
                        "linesStartAt1": true,
                        "columnsStartAt1": true,
                        "pathFormat": "path"
                    }),
                    Duration::from_secs(10),
                )?;

                let defines_strings: Vec<String> = defines
                    .iter()
                    .map(|(k, v)| if v == "1" { k.clone() } else { format!("{k}={v}") })
                    .collect();
                let mut launch_args = json!({
                    "program": dme_path.display().to_string(),
                    "dmrunBin": dmrun_bin.display().to_string(),
                    "defines": defines_strings,
                    "lenient": args.get("lenient").and_then(Value::as_bool).unwrap_or(true),
                    "headless": args.get("headless").and_then(Value::as_bool).unwrap_or(true),
                });
                if let Some(ticks) = args.get("ticks").and_then(Value::as_u64) {
                    launch_args["ticks"] = json!(ticks);
                }
                if let Some(http_port) = args.get("http_port").and_then(Value::as_u64) {
                    launch_args["httpPort"] = json!(http_port);
                }
                let launch_resp =
                    session.request("launch", launch_args, Duration::from_secs(20))?;

                // Optional initial source breakpoints: [{ file, lines: [12, 34] }]
                let mut bp_results = Vec::new();
                if let Some(bps) = args.get("breakpoints").and_then(Value::as_array) {
                    for entry in bps {
                        if let Some(file) = entry.get("file").and_then(Value::as_str) {
                            let lines: Vec<Value> = entry
                                .get("lines")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|v| v.as_u64().map(|l| json!({ "line": l })))
                                        .collect()
                                })
                                .unwrap_or_default();
                            let resp = session.request(
                                "setBreakpoints",
                                json!({ "source": { "path": file }, "breakpoints": lines }),
                                Duration::from_secs(5),
                            )?;
                            bp_results.push(resp);
                        }
                    }
                }
                if let Some(fbps) = args.get("function_breakpoints").and_then(Value::as_array) {
                    let list: Vec<Value> = fbps
                        .iter()
                        .filter_map(|v| v.as_str().map(|n| json!({ "name": n })))
                        .collect();
                    if !list.is_empty() {
                        let resp = session.request(
                            "setFunctionBreakpoints",
                            json!({ "breakpoints": list }),
                            Duration::from_secs(5),
                        )?;
                        bp_results.push(resp);
                    }
                }

                let config_resp =
                    session.request("configurationDone", json!({}), Duration::from_secs(10))?;
                let events = session.wait_for_event(
                    &["stopped", "terminated", "exited"],
                    Duration::from_millis(wait_ms),
                );
                let dme_str = session.dme_path.clone();
                self.dap = Some(session);

                Ok(json!({
                    "started": true,
                    "dme": dme_str,
                    "initialize": init_resp.get("success").and_then(Value::as_bool).unwrap_or(false),
                    "launch": launch_resp,
                    "configuration_done": config_resp.get("success").and_then(Value::as_bool).unwrap_or(false),
                    "breakpoints": bp_results,
                    "events": events,
                }))
            }
            "set_breakpoints" => {
                let session = self
                    .dap
                    .as_mut()
                    .ok_or_else(|| anyhow!("no active debug session (call action='start' first)"))?;
                let file = args
                    .get("file")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'file'"))?;
                let lines: Vec<Value> = args
                    .get("lines")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| {
                                if let Some(l) = v.as_u64() {
                                    Some(json!({ "line": l }))
                                } else if v.is_object() {
                                    Some(v.clone())
                                } else {
                                    None
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let resp = session.request(
                    "setBreakpoints",
                    json!({ "source": { "path": file }, "breakpoints": lines }),
                    Duration::from_secs(5),
                )?;
                Ok(resp)
            }
            "set_function_breakpoints" => {
                let session = self
                    .dap
                    .as_mut()
                    .ok_or_else(|| anyhow!("no active debug session (call action='start' first)"))?;
                let names: Vec<Value> = args
                    .get("names")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|n| json!({ "name": n })))
                            .collect()
                    })
                    .unwrap_or_default();
                let resp = session.request(
                    "setFunctionBreakpoints",
                    json!({ "breakpoints": names }),
                    Duration::from_secs(5),
                )?;
                Ok(resp)
            }
            "continue" | "pause" | "step" => {
                let session = self
                    .dap
                    .as_mut()
                    .ok_or_else(|| anyhow!("no active debug session"))?;
                let cmd = match action {
                    "continue" => "continue",
                    "pause" => "pause",
                    "step" => match args.get("mode").and_then(Value::as_str).unwrap_or("next") {
                        "in" | "stepIn" => "stepIn",
                        "out" | "stepOut" => "stepOut",
                        _ => "next",
                    },
                    _ => unreachable!(),
                };
                let resp = session.request(cmd, json!({ "threadId": 1 }), Duration::from_secs(10))?;
                let events = session.wait_for_event(
                    &["stopped", "terminated", "exited"],
                    Duration::from_millis(wait_ms),
                );
                Ok(json!({ "response": resp, "events": events }))
            }
            "stack_trace" => {
                let session = self
                    .dap
                    .as_mut()
                    .ok_or_else(|| anyhow!("no active debug session"))?;
                let resp = session.request(
                    "stackTrace",
                    json!({ "threadId": 1 }),
                    Duration::from_secs(5),
                )?;
                Ok(resp)
            }
            "variables" => {
                let session = self
                    .dap
                    .as_mut()
                    .ok_or_else(|| anyhow!("no active debug session"))?;
                let frame_id = args.get("frame_id").and_then(Value::as_i64).unwrap_or(1);
                let scopes = session.request(
                    "scopes",
                    json!({ "frameId": frame_id }),
                    Duration::from_secs(5),
                )?;
                let mut out = Vec::new();
                if let Some(arr) = scopes.pointer("/body/scopes").and_then(Value::as_array) {
                    for sc in arr {
                        let name = sc.get("name").and_then(Value::as_str).unwrap_or("Scope");
                        let vref = sc
                            .get("variablesReference")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        if vref > 0 {
                            let vars = session.request(
                                "variables",
                                json!({ "variablesReference": vref }),
                                Duration::from_secs(5),
                            )?;
                            out.push(json!({
                                "scope": name,
                                "variables": vars.pointer("/body/variables").cloned().unwrap_or(json!([]))
                            }));
                        }
                    }
                }
                Ok(json!({ "frame_id": frame_id, "scopes": out }))
            }
            "evaluate" => {
                let session = self
                    .dap
                    .as_mut()
                    .ok_or_else(|| anyhow!("no active debug session"))?;
                let expr = args
                    .get("expression")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'expression'"))?;
                let frame_id = args.get("frame_id").and_then(Value::as_i64).unwrap_or(1);
                let resp = session.request(
                    "evaluate",
                    json!({
                        "expression": expr,
                        "frameId": frame_id,
                        "context": "repl"
                    }),
                    Duration::from_secs(10),
                )?;
                Ok(resp)
            }
            "events" => {
                let session = self
                    .dap
                    .as_ref()
                    .ok_or_else(|| anyhow!("no active debug session"))?;
                Ok(json!({
                    "dme": session.dme_path,
                    "events": session.drain_events(),
                }))
            }
            "stop" => {
                if let Some(session) = self.dap.take() {
                    session.stop();
                    Ok(json!({ "stopped": true }))
                } else {
                    Ok(json!({ "stopped": false, "message": "no active session" }))
                }
            }
            other => bail!("unsupported dm_debug_session action '{other}'"),
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal Stdlib HTTP/1.1 POST Helper & URL Encoding
// ---------------------------------------------------------------------------

fn resolve_input_file_for_index(index: &WorkspaceIndex, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        normalize_path(&p)
    } else {
        normalize_path(&index.env_dir.join(p))
    }
}

fn http_post_json(url: &str, token: Option<&str>, timeout: Duration) -> Result<(u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("dm_hot_reload only supports http:// URLs (got '{url}')"))?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let addr = host_port
        .to_socket_addrs()
        .with_context(|| format!("failed to resolve '{host_port}'"))?
        .next()
        .ok_or_else(|| anyhow!("no socket address for '{host_port}'"))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .with_context(|| format!("failed to connect to {host_port}"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\nContent-Length: 0\r\n"
    );
    if let Some(tok) = token {
        if !tok.trim().is_empty() {
            req.push_str(&format!("Authorization: Bearer {}\r\n", tok.trim()));
        }
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .ok_or_else(|| anyhow!("malformed HTTP response from {url}"))?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((status, body.trim().to_owned()))
}

fn url_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn tail_chars(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("...(truncated)...\n{}", &s[start..])
}

// ---------------------------------------------------------------------------
// MCP Tool Schemas (`tools/list`)
// ---------------------------------------------------------------------------

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "dm_workspace_info",
            "description": "Discover the active DreamMaker (.dme) project, preprocessor defines (including auto-detected SS13 CBT), and index statistics (files, types, procs, vars, macros, diagnostics). Pass refresh=true after editing .dm files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "description": "Workspace directory or .dme file path (defaults to cwd)." },
                    "dme": { "type": "string", "description": "Explicit .dme file path." },
                    "defines": { "type": "array", "items": { "type": "string" }, "description": "Extra preprocessor defines like ['CBT', 'UNIT_TESTS=1']." },
                    "refresh": { "type": "boolean", "description": "Force re-parsing the .dme workspace from disk." }
                }
            }
        },
        {
            "name": "dm_diagnostics",
            "description": "Get DM compile/parse errors, warnings, and DMI icon_state cross-validation issues across the workspace or a specific file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" },
                    "file": { "type": "string", "description": "Optional substring filter on relative file path." },
                    "severity": { "type": "string", "enum": ["all", "error", "warning", "info"], "default": "all" },
                    "include_dmi_validation": { "type": "boolean", "default": true },
                    "refresh": { "type": "boolean", "default": false },
                    "limit": { "type": "integer", "default": 100 }
                }
            }
        },
        {
            "name": "dm_type_info",
            "description": "Inspect a DreamMaker type path (e.g. '/obj/machinery/door/airlock'): parent chain, direct subtypes, declared/inherited vars with defaults, procs/verbs with signatures & source locations, and resolved DMI icon/icon_state.",
            "inputSchema": {
                "type": "object",
                "required": ["type_path"],
                "properties": {
                    "type_path": { "type": "string", "description": "DM type path, e.g. '/mob/living/carbon/human'." },
                    "include_inherited": { "type": "boolean", "default": false, "description": "Include inherited vars and procs from parent types." },
                    "limit": { "type": "integer", "default": 100 },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        },
        {
            "name": "dm_symbol_search",
            "description": "Search DreamMaker types, procs/verbs, vars, and #define macros across the entire indexed workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Case-insensitive substring query." },
                    "kind": { "type": "string", "enum": ["all", "type", "proc", "var", "macro"], "default": "all" },
                    "limit": { "type": "integer", "default": 60 },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        },
        {
            "name": "dm_inspect_position",
            "description": "Inspect the symbol at a 1-based (file, line, column) position: returns hover docs, definitions, type definition, implementations/overrides, and DMRun Rust engine source peek if built-in.",
            "inputSchema": {
                "type": "object",
                "required": ["file", "line"],
                "properties": {
                    "file": { "type": "string", "description": "File path (workspace-relative or absolute)." },
                    "line": { "type": "integer", "description": "1-based line number." },
                    "column": { "type": "integer", "default": 1, "description": "1-based column number." },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        },
        {
            "name": "dm_references",
            "description": "Find all references across the workspace to the DM symbol at a 1-based (file, line, column) position.",
            "inputSchema": {
                "type": "object",
                "required": ["file", "line"],
                "properties": {
                    "file": { "type": "string" },
                    "line": { "type": "integer" },
                    "column": { "type": "integer", "default": 1 },
                    "include_declaration": { "type": "boolean", "default": true },
                    "limit": { "type": "integer", "default": 100 },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        },
        {
            "name": "dm_engine_source",
            "description": "Look up DMRun's actual Rust engine source implementation for any DM built-in proc, type method, built-in var, built-in type, or rust_g function.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "kind": { "type": "string", "enum": ["proc", "method", "var", "type", "rustg"], "default": "proc" },
                    "name": { "type": "string", "description": "Built-in proc/method/var/type/rust_g name (e.g. 'animate', 'Blend', 'overlays', '/icon', 'hash_string')." },
                    "owner_type": { "type": "string", "description": "Optional DM owner type path for methods (e.g. '/icon', '/world')." },
                    "engine_source_path": { "type": "string", "description": "Optional path to local dmrun source checkout." }
                }
            }
        },
        {
            "name": "dm_dmm_lint",
            "description": "Run DMRun's SS13 engineering map linter on a .dmm map: cross-checks prefab types & vars against .dme, stack integrity, hull/atmos breaches, APC coverage, and pipe/cable connectivity.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative path to the .dmm map." },
                    "z": { "type": "integer", "default": 1 },
                    "dme": { "type": "string", "description": "Optional workspace-relative .dme path for type/var cross-checking." },
                    "max_issues": { "type": "integer", "default": 200 },
                    "workspace": { "type": "string" }
                }
            }
        },
        {
            "name": "dm_dmm_inspect",
            "description": "Inspect .dmm maps safely without reading raw map text: list maps/stations, get dimensions & minimap summary, inspect exact (x, y, z) tile prefab stacks & var overrides, or search prefabs across a map.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "stations", "summary", "tile", "search"], "default": "summary" },
                    "path": { "type": "string", "description": "Workspace-relative .dmm path (required for summary, tile, search)." },
                    "x": { "type": "integer", "description": "1-based X coordinate (for action='tile')." },
                    "y": { "type": "integer", "description": "1-based Y coordinate (for action='tile')." },
                    "z": { "type": "integer", "default": 1 },
                    "query": { "type": "string", "description": "Search query (for action='list' or 'search')." },
                    "limit": { "type": "integer", "default": 100 },
                    "workspace": { "type": "string" }
                }
            }
        },
        {
            "name": "dm_dmm_patch",
            "description": "Losslessly read, create, or atomically edit .dmm/TGM maps using DMRun Atelier's validated editor (prevents key/dictionary corruption). Call action='read_region' first to get sha256, then action='save' with validated edits.",
            "inputSchema": {
                "type": "object",
                "required": ["action", "path"],
                "properties": {
                    "action": { "type": "string", "enum": ["read_region", "save", "create"] },
                    "path": { "type": "string", "description": "Workspace-relative .dmm path." },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "z": { "type": "integer", "default": 1 },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "sha256": { "type": "string", "description": "Map sha256 from read_region (required for action='save')." },
                    "edits": { "type": "array", "description": "Array of tile edit objects ({x, y, z, turf?, area?, stack?, objects?, key?}) for action='save'." },
                    "prune_unused_keys": { "type": "boolean" },
                    "workspace": { "type": "string" }
                }
            }
        },
        {
            "name": "dm_dmi_inspect",
            "description": "List .dmi sprite sheets, inspect exact DMI metadata (dimensions, states, dirs, frames, delays, rewind, movement), or create a blank valid .dmi file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "inspect", "create"], "default": "inspect" },
                    "path": { "type": "string", "description": "Workspace-relative .dmi path (for inspect/create)." },
                    "query": { "type": "string", "description": "Filename filter (for list)." },
                    "width": { "type": "integer", "default": 32 },
                    "height": { "type": "integer", "default": 32 },
                    "initial_state": { "type": "string", "default": "idle" },
                    "dirs": { "type": "integer", "default": 1 },
                    "frames": { "type": "integer", "default": 1 },
                    "limit": { "type": "integer", "default": 200 },
                    "workspace": { "type": "string" }
                }
            }
        },
        {
            "name": "dm_gags_inspect",
            "description": "List or inspect GAGS (Greyscale-As-A-Service) sprite coloring JSON configs in the workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "inspect"], "default": "list" },
                    "path": { "type": "string", "description": "Workspace-relative GAGS JSON path (for inspect)." },
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "default": 200 },
                    "workspace": { "type": "string" }
                }
            }
        },
        {
            "name": "dm_run_headless",
            "description": "Compile and boot a DM world headlessly with `dmrun run --headless --ticks N` to verify initialization, run ticks, and capture runtime errors or stdout/stderr.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" },
                    "ticks": { "type": "integer", "default": 20 },
                    "lenient": { "type": "boolean", "default": true },
                    "defines": { "type": "array", "items": { "type": "string" } },
                    "timeout_secs": { "type": "integer", "default": 30 },
                    "extra_args": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "dm_hot_reload",
            "description": "Trigger live hot-reload (`POST /admin/reload`) on a running DMRun server and return recompiled procs, reloaded assets, errors, warnings, and needs_reboot items.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "default": "http://127.0.0.1:8380", "description": "Running DMRun server base URL." },
                    "token": { "type": "string", "description": "Optional admin bearer token." },
                    "path": { "type": "string", "description": "Optional game-relative file path for targeted reload." }
                }
            }
        },
        {
            "name": "dm_inspect_artifact",
            "description": "Inspect a DMRun `.dmreplay` replay archive or `.dmsnap` world snapshot as structured JSON.",
            "inputSchema": {
                "type": "object",
                "required": ["kind", "path"],
                "properties": {
                    "kind": { "type": "string", "enum": ["replay", "snapshot"] },
                    "path": { "type": "string", "description": "Path to .dmreplay or .dmsnap file." }
                }
            }
        },
        {
            "name": "dm_debug_session",
            "description": "Interactive live DM debugger backed by `dmrun-dap`: start a debug session with source or function breakpoints, pause/continue/step, read call stack & `src`/`usr`/local variables, evaluate live DM expressions, and stop.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["start", "set_breakpoints", "set_function_breakpoints", "continue", "pause", "step", "stack_trace", "variables", "evaluate", "events", "stop"]
                    },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" },
                    "headless": { "type": "boolean", "default": true },
                    "lenient": { "type": "boolean", "default": true },
                    "ticks": { "type": "integer" },
                    "http_port": { "type": "integer" },
                    "file": { "type": "string", "description": "File path for set_breakpoints." },
                    "lines": { "type": "array", "description": "Line numbers or breakpoint objects for set_breakpoints." },
                    "names": { "type": "array", "items": { "type": "string" }, "description": "Proc names for set_function_breakpoints." },
                    "breakpoints": { "type": "array", "description": "Initial [{file, lines}] for start." },
                    "function_breakpoints": { "type": "array", "items": { "type": "string" }, "description": "Initial function breakpoints for start." },
                    "mode": { "type": "string", "enum": ["next", "in", "out"], "default": "next" },
                    "frame_id": { "type": "integer", "default": 1 },
                    "expression": { "type": "string", "description": "DM expression to evaluate when action='evaluate'." },
                    "wait_ms": { "type": "integer", "default": 2000 }
                }
            }
        }
    ])
}
