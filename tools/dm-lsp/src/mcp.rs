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
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use dm::ast::ProcDeclKind;
use dm::Severity;
use serde_json::{json, Value};

use crate::engine_source::{discover_engine_source_root, EngineSourceIndex};
use crate::features::ReferenceFilter;
use crate::rpc::{read_message, write_message};
use crate::workspace::{
    detects_ss13_cbt, discover_dme, format_constant, format_proc_signature, format_var_detail,
    load_dmrun_defines, normalize_path, parse_define_arg, uri_to_path, SymbolKind, WorkspaceIndex,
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
    file_stamps: Vec<(PathBuf, Option<(u64, SystemTime)>)>,
}

struct ToolImage {
    mime_type: &'static str,
    data_base64: String,
}

struct ToolOutput {
    data: Value,
    images: Vec<ToolImage>,
}

impl ToolOutput {
    fn json(data: Value) -> Self {
        Self {
            data,
            images: Vec::new(),
        }
    }

    fn with_png(data: Value, png_base64: String) -> Self {
        Self {
            data,
            images: vec![ToolImage {
                mime_type: "image/png",
                data_base64: png_base64,
            }],
        }
    }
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
    env_dir: PathBuf,
}

impl ManagedDapSession {
    fn spawn(dap_bin: &Path, dme_path: String, env_dir: PathBuf) -> Result<Self> {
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
            env_dir,
        })
    }

    fn resolve_source_path(&self, raw: &str) -> String {
        let p = PathBuf::from(raw);
        let full = if p.is_absolute() {
            normalize_path(&p)
        } else {
            normalize_path(&self.env_dir.join(p))
        };
        full.display().to_string()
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
    last_active_defines: Option<(PathBuf, Vec<(String, String)>)>,
    engine_source: Option<EngineSourceIndex>,
    engine_source_checked: bool,
    dap: Option<ManagedDapSession>,
}

impl McpServer {
    pub fn new(config: McpConfig) -> Self {
        Self {
            config,
            workspace_cache: None,
            last_active_defines: None,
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
                "prompts/list" => Ok(json!({ "prompts": prompt_definitions() })),
                "prompts/get" => self.handle_prompt_get(&params),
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
                "tools": {},
                "prompts": {}
            },
            "serverInfo": {
                "name": "dmrun-mcp",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "Unified DMRun toolchain server for DreamMaker / SS13 codebases. Semantic tools auto-refresh on file edits, preserve active preprocessor defines (e.g. UNIT_TESTS) across calls, and return 1-based file:line locations with source previews: dm_workspace_info (with filtered/paginated unit_tests discovery), dm_diagnostics (compile, semantic body checks, DreamChecker contracts, and DMI validation), dm_type_info (location, filter, file_prefix, proc_overrides), dm_symbol_search (exact/prefix-ranked), dm_inspect_position (with TYPE_PROC_REF, ..(), AddComponent named args, dotted macros, and call-site macro expansion), dm_references (type-scoped), dm_rename (type-scoped dry-run/apply), dm_signal_graph (DCS signal emitters/listeners, Component/Element attachments, TGUI DM<->TSX mapping, and proc/signal/component call_graph), and dm_engine_source. Asset tools support lossless edits and multimodal PNG previews: dm_dmm_lint, dm_dmm_inspect (minimap PNG, tile/search, and workspace-wide type placements), dm_dmm_patch, dm_dmi_inspect (render PNG), and dm_gags_inspect (supports type_path, reference layers, and render PNG). Runtime & live debugging tools: dm_run_headless (strict lenient=false by default), dm_hot_reload, dm_live_world, dm_inspect_artifact, and dm_debug_session (real VM pause, line breakpoints, stepping, multi-frame stack, expandable variables, and live frame evaluation)."
        }))
    }

    fn handle_prompt_get(&self, params: &Value) -> std::result::Result<Value, (i32, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let args = params
            .get("arguments")
            .and_then(Value::as_object);
        let arg = |k: &str| {
            args.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        };
        let (description, prompt_text) = match name {
            "dm_audit_workspace" => {
                let target = arg("file").unwrap_or("the full workspace");
                (
                    "Audit a DreamMaker workspace for compile errors, DMI icon_state mismatches, and boot failures.",
                    format!(
                        "Audit {target} using DMRun MCP tools:\n\
                         1. Call dm_workspace_info to confirm the active .dme and preprocessor defines.\n\
                         2. Call dm_diagnostics(include_dmi_validation: true{}) to list all compile and DMI icon_state issues.\n\
                         3. For any broken types or proc overrides, inspect them with dm_type_info and dm_inspect_position.\n\
                         4. Optionally verify clean startup with dm_run_headless(ticks: 20).\n\
                         Summarize findings ordered by severity with exact file:line locations.",
                        arg("file").map(|f| format!(", file: \"{f}\"")).unwrap_or_default()
                    ),
                )
            }
            "dm_lint_map" => {
                let path = arg("path").unwrap_or("<target .dmm path>");
                let z = arg("z").unwrap_or("1");
                (
                    "Inspect and lint an SS13 .dmm map with minimap preview and engineering checks.",
                    format!(
                        "Audit the .dmm map '{path}' (z={z}):\n\
                         1. Call dm_dmm_inspect(action: \"summary\", path: \"{path}\", z: {z}) to inspect dimensions, counts, and the rendered minimap.\n\
                         2. Call dm_dmm_lint(path: \"{path}\", z: {z}) to find unknown types/vars, stack violations, hull/atmos breaches, missing APCs, and dangling pipes/cables.\n\
                         3. For critical issues, call dm_dmm_inspect(action: \"tile\", path: \"{path}\", x, y, z: {z}) to inspect the exact prefab stack.\n\
                         4. If edits are requested, always use dm_dmm_patch (read_region -> save with sha256) and re-run dm_dmm_lint."
                    ),
                )
            }
            "dm_debug_runtime" => {
                let symptom = arg("symptom").unwrap_or("the reported runtime error");
                (
                    "Reproduce and interactively debug a DreamMaker runtime error with DAP.",
                    format!(
                        "Diagnose {symptom}:\n\
                         1. Reproduce with dm_run_headless(ticks: 30) to capture exact runtime errors and stack output.\n\
                         2. Locate the involved proc/type via dm_symbol_search / dm_type_info (and dm_engine_source if built-in behavior is suspected).\n\
                         3. Launch dm_debug_session(action: \"start\", breakpoints or function_breakpoints, headless: true).\n\
                         4. When stopped, inspect dm_debug_session(action: \"stack_trace\"), dm_debug_session(action: \"variables\"), and dm_debug_session(action: \"evaluate\") to verify root cause.\n\
                         5. Always call dm_debug_session(action: \"stop\") when finished."
                    ),
                )
            }
            "dm_profile_live_server" => {
                let url = arg("url").unwrap_or("http://127.0.0.1:8380");
                (
                    "Profile CPU hotspots and inspect lag incidents on a running DMRun server.",
                    format!(
                        "Investigate live server performance at {url}:\n\
                         1. Call dm_live_world(action: \"status\", url: \"{url}\") and dm_live_world(action: \"incidents\", url: \"{url}\") to check world health and recorded lag spikes.\n\
                         2. Run dm_live_world(action: \"profile_start\", url: \"{url}\", max_ticks: 50, max_seconds: 10).\n\
                         3. After capture completes, call dm_live_world(action: \"profile_stop\", url: \"{url}\", format: \"json\") to identify the top CPU-consuming procs.\n\
                         4. Inspect those procs with dm_symbol_search / dm_type_info / dm_inspect_position and propose concrete optimizations."
                    ),
                )
            }
            _ => return Err((-32602, format!("Unknown prompt: '{name}'"))),
        };

        Ok(json!({
            "description": description,
            "messages": [{
                "role": "user",
                "content": {
                    "type": "text",
                    "text": prompt_text
                }
            }]
        }))
    }

    fn handle_tool_call(&mut self, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let outcome: Result<ToolOutput> = match name {
            "dm_workspace_info" => self.tool_workspace_info(&args).map(ToolOutput::json),
            "dm_diagnostics" => self.tool_diagnostics(&args).map(ToolOutput::json),
            "dm_type_info" => self.tool_type_info(&args).map(ToolOutput::json),
            "dm_symbol_search" => self.tool_symbol_search(&args).map(ToolOutput::json),
            "dm_inspect_position" => self.tool_inspect_position(&args).map(ToolOutput::json),
            "dm_references" => self.tool_references(&args).map(ToolOutput::json),
            "dm_rename" => self.tool_rename(&args).map(ToolOutput::json),
            "dm_signal_graph" => self.tool_signal_graph(&args).map(ToolOutput::json),
            "dm_engine_source" => self.tool_engine_source(&args).map(ToolOutput::json),
            "dm_dmm_lint" => self.tool_dmm_lint(&args).map(ToolOutput::json),
            "dm_dmm_inspect" => self.tool_dmm_inspect(&args),
            "dm_dmm_patch" => self.tool_dmm_patch(&args).map(ToolOutput::json),
            "dm_dmi_inspect" => self.tool_dmi_inspect(&args),
            "dm_gags_inspect" => self.tool_gags_inspect(&args),
            "dm_run_headless" => self.tool_run_headless(&args).map(ToolOutput::json),
            "dm_hot_reload" => self.tool_hot_reload(&args).map(ToolOutput::json),
            "dm_live_world" => self.tool_live_world(&args).map(ToolOutput::json),
            "dm_inspect_artifact" => self.tool_inspect_artifact(&args).map(ToolOutput::json),
            "dm_debug_session" => self.tool_debug_session(&args).map(ToolOutput::json),
            _ => Err(anyhow!("unknown tool '{name}'")),
        };

        match outcome {
            Ok(out) => {
                let text = serde_json::to_string(&out.data).unwrap_or_else(|_| out.data.to_string());
                let mut content = vec![json!({ "type": "text", "text": text })];
                for img in out.images {
                    content.push(json!({
                        "type": "image",
                        "data": img.data_base64,
                        "mimeType": img.mime_type
                    }));
                }
                json!({
                    "content": content,
                    "structuredContent": out.data,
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

        let explicit_defines = args.get("defines").and_then(Value::as_array);
        // When a caller omits `defines` on a follow-up semantic query for the same `.dme`
        // (e.g. after calling `dm_workspace_info(defines: ["UNIT_TESTS"])` or `dm_rename(dry_run=false)`),
        // preserve the active defines instead of silently dropping back to defaults!
        if explicit_defines.is_none() && args.get("auto_detect_defines").is_none() {
            if let Some(ref cached) = self.workspace_cache {
                if cached.dme_path == dme_path {
                    return Ok((dme_path, cached.defines.clone()));
                }
            }
            if let Some((ref last_dme, ref last_defs)) = self.last_active_defines {
                if *last_dme == dme_path {
                    return Ok((dme_path, last_defs.clone()));
                }
            }
        }

        let mut defines = self.config.defines.clone();
        if let Some(arr) = explicit_defines {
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
        let arg_refresh = args
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let extra_file = args
            .get("file")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|raw| {
                let p = PathBuf::from(raw);
                if p.is_absolute() {
                    normalize_path(&p)
                } else {
                    normalize_path(&dme_path.parent().unwrap_or_else(|| Path::new(".")).join(p))
                }
            });
        let hit = !force_refresh
            && !arg_refresh
            && self.workspace_cache.as_ref().is_some_and(|c| {
                c.dme_path == dme_path
                    && c.defines == defines
                    && !workspace_stamps_stale(&c.file_stamps, extra_file.as_deref())
            });
        if !hit {
            let index = WorkspaceIndex::build(&dme_path, &defines, &HashMap::new())?;
            let file_stamps = collect_workspace_stamps(&dme_path, &index.included_files);
            self.last_active_defines = Some((dme_path.clone(), defines.clone()));
            self.workspace_cache = Some(CachedWorkspace {
                dme_path,
                defines,
                index,
                file_stamps,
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
        let index = self.ensure_index(args, refresh)?;
        let defines_list: Vec<String> = index
            .active_defines
            .iter()
            .map(|(k, v)| {
                if v.is_empty() || v == "1" {
                    k.clone()
                } else {
                    format!("{k}={v}")
                }
            })
            .collect();
        let include_unit_tests = args
            .get("include_unit_tests")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut out = json!({
            "dme_path": index.dme_path.display().to_string(),
            "env_dir": index.env_dir.display().to_string(),
            "defines": defines_list,
            "stats": index.stats,
            "included_files_count": index.included_files.len(),
        });
        if include_unit_tests {
            let raw_ut = index.discover_unit_tests();
            let filter_lc = args
                .get("unit_test_filter")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let ut_limit = args
                .get("unit_test_limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .clamp(1, 500) as usize;
            let requires_define = raw_ut
                .get("requires_unit_tests_define")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let total = raw_ut.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
            let all_tests = raw_ut
                .get("tests")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let mut matched: Vec<Value> = Vec::new();
            let mut group_counts: BTreeMap<String, usize> = BTreeMap::new();
            for item in all_tests {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let tp = item.get("type_path").and_then(Value::as_str).unwrap_or("");
                let file = item.get("file").and_then(Value::as_str).unwrap_or("");
                let grp = item.get("group").and_then(Value::as_str).unwrap_or("");
                if let Some(ref f) = filter_lc {
                    if !name.to_ascii_lowercase().contains(f)
                        && !tp.to_ascii_lowercase().contains(f)
                        && !file.to_ascii_lowercase().contains(f)
                        && !grp.to_ascii_lowercase().contains(f)
                    {
                        continue;
                    }
                }
                *group_counts.entry(grp.to_owned()).or_insert(0) += 1;
                matched.push(json!({
                    "type_path": tp,
                    "name": name,
                    "file": file,
                    "line": item.get("line").cloned().unwrap_or(json!(1)),
                    "run_line": item.get("run_line").cloned().unwrap_or(Value::Null),
                    "group": grp,
                }));
            }
            let matched_count = matched.len();
            let truncated = matched_count > ut_limit;
            matched.truncate(ut_limit);

            let mut top_groups: Vec<(String, usize)> = group_counts.into_iter().collect();
            top_groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            top_groups.truncate(20);
            let groups_map: serde_json::Map<String, Value> = top_groups
                .into_iter()
                .map(|(k, v)| (k, json!(v)))
                .collect();

            out["unit_tests"] = json!({
                "discovery_mode": if requires_define { "filesystem_fallback" } else { "indexed_object_tree" },
                "requires_unit_tests_define": requires_define,
                "total": total,
                "matched": matched_count,
                "returned": matched.len(),
                "truncated": truncated,
                "groups": groups_map,
                "tests": matched,
            });
        }
        Ok(out)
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
        let include_semantic = args
            .get("include_semantic_checks")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let source_filter = args
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("all")
            .to_ascii_lowercase();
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
        let mut compile_errors = 0usize;
        let mut compile_warnings = 0usize;

        if source_filter == "all" || source_filter == "dmrun-lang" {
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
                                compile_errors += 1;
                                "error"
                            }
                            Severity::Warning => {
                                compile_warnings += 1;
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
                                "line": entry.line + 1,
                                "column": entry.column + 1,
                                "severity": sev,
                                "message": entry.message,
                            }));
                        }
                    }
                }
            }
        }

        let mut semantic_errors = 0usize;
        let mut semantic_warnings = 0usize;
        if include_semantic && (source_filter == "all" || source_filter == "dmrun-check") {
            for diag in index.semantic_diagnostics(file_filter.as_deref()) {
                let sev = diag.severity.as_str();
                match diag.severity {
                    crate::checker::CheckSeverity::Error => semantic_errors += 1,
                    crate::checker::CheckSeverity::Warning => semantic_warnings += 1,
                }
                if severity_filter != "all" && sev != severity_filter {
                    continue;
                }
                if items.len() < limit {
                    let rel = diag
                        .file
                        .strip_prefix(&index.env_dir)
                        .unwrap_or(&diag.file)
                        .to_string_lossy()
                        .replace('\\', "/");
                    items.push(json!({
                        "source": "dmrun-check",
                        "code": diag.code,
                        "file": rel,
                        "line": diag.line,
                        "column": diag.column,
                        "severity": sev,
                        "message": diag.message,
                    }));
                }
            }
        }

        let mut dmi_issues = 0usize;
        let mut dmi_errors = 0usize;
        let mut dmi_warnings = 0usize;
        if include_dmi && (source_filter == "all" || source_filter == "dmrun-dmi") {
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
                        Some(1) => {
                            dmi_errors += 1;
                            "error"
                        }
                        Some(2) => {
                            dmi_warnings += 1;
                            "warning"
                        }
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
                            "code": d.get("code").and_then(Value::as_str).unwrap_or("unknown-icon-state"),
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
            "source_filter": source_filter,
            "compile_errors": compile_errors,
            "compile_warnings": compile_warnings,
            "semantic_errors": semantic_errors,
            "semantic_warnings": semantic_warnings,
            "total_errors": compile_errors + semantic_errors + dmi_errors,
            "total_warnings": compile_warnings + semantic_warnings + dmi_warnings,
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
        let filter = args
            .get("filter")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let file_prefix = args
            .get("file_prefix")
            .and_then(Value::as_str)
            .map(|s| s.trim().replace('\\', "/").to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let proc_overrides_target = args
            .get("proc_overrides")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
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

        // Compute inheritance children via `parent_type_without_root()` so built-in root
        // types like `/atom` properly include `/turf`, `/area`, `/atom/movable` (and through it
        // `/obj` and `/mob`) as well as custom `parent_type = ...` overrides.
        let mut children_by_parent: HashMap<dm::objtree::NodeIndex, Vec<dm::objtree::TypeRef<'_>>> =
            HashMap::new();
        for node in index.tree.iter_types() {
            if let Some(p) = node.parent_type_without_root() {
                children_by_parent.entry(p.index()).or_default().push(node);
            }
        }
        let direct_children = children_by_parent.get(&ty.index()).cloned().unwrap_or_default();
        let all_subtypes_count = direct_children.len();
        let mut subtypes: Vec<String> = direct_children
            .iter()
            .map(|c| c.path.clone())
            .filter(|p| {
                filter
                    .as_ref()
                    .is_none_or(|f| p.to_ascii_lowercase().contains(f))
            })
            .collect();
        subtypes.sort();
        let total_subtypes = subtypes.len();
        subtypes.truncate(limit);

        let exclude_builtins = args
            .get("exclude_builtins")
            .and_then(Value::as_bool)
            .unwrap_or(include_inherited && !ty.location.is_builtins());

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
                if exclude_builtins && tvar.value.location.is_builtins() {
                    continue;
                }
                if let Some(ref f) = filter {
                    if !vname.to_ascii_lowercase().contains(f) {
                        continue;
                    }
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
                let declared_loc = tvar
                    .declaration
                    .as_ref()
                    .filter(|d| d.location != tvar.value.location && !d.location.is_builtins())
                    .and_then(|d| {
                        index.location_path(d.location).map(|p| {
                            format!(
                                "{}:{}",
                                p.strip_prefix(&index.env_dir)
                                    .unwrap_or(p)
                                    .to_string_lossy()
                                    .replace('\\', "/"),
                                d.location.line
                            )
                        })
                    });
                if let Some(ref fp) = file_prefix {
                    let matches_file = loc
                        .as_deref()
                        .is_some_and(|l| l.to_ascii_lowercase().contains(fp))
                        || declared_loc
                            .as_deref()
                            .is_some_and(|l| l.to_ascii_lowercase().contains(fp));
                    if !matches_file {
                        continue;
                    }
                }
                let mut var_obj = json!({
                    "name": vname,
                    "owner": owner,
                    "detail": format_var_detail(vname, tvar),
                    "default": val,
                    "location": loc,
                });
                if let Some(dl) = declared_loc {
                    var_obj["declared_at"] = json!(dl);
                }
                vars.insert(vname.clone(), var_obj);
            }
            for (pname, tproc) in &node.procs {
                if procs.contains_key(pname) {
                    continue;
                }
                let first_val = tproc.value.first();
                if exclude_builtins
                    && first_val.is_some_and(|pv| pv.location.is_builtins())
                    && tproc.value.iter().all(|pv| pv.location.is_builtins())
                {
                    continue;
                }
                if let Some(ref f) = filter {
                    if !pname.to_ascii_lowercase().contains(f) {
                        continue;
                    }
                }
                let kind = tproc.declaration.as_ref().map(|d| match d.kind {
                    ProcDeclKind::Proc => "proc",
                    ProcDeclKind::Verb => "verb",
                });
                let sig = first_val
                    .map(|pv| {
                        format_proc_signature(&owner, pname, tproc.declaration.as_deref(), pv)
                    })
                    .unwrap_or_else(|| format!("{pname}()"));
                let fmt_loc = |pv: &dm::objtree::ProcValue| {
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
                };
                let loc = first_val.and_then(fmt_loc);
                if let Some(ref fp) = file_prefix {
                    let any_match = tproc.value.iter().any(|pv| {
                        fmt_loc(pv).is_some_and(|l| l.to_ascii_lowercase().contains(fp))
                    });
                    if !any_match {
                        continue;
                    }
                }
                let mut entry = json!({
                    "name": pname,
                    "owner": owner,
                    "kind": kind.unwrap_or("override"),
                    "signature": sig,
                    "location": loc,
                });
                if tproc.value.len() > 1 {
                    let extras: Vec<Value> = tproc
                        .value
                        .iter()
                        .skip(1)
                        .filter_map(|pv| {
                            Some(json!({
                                "signature": format_proc_signature(&owner, pname, tproc.declaration.as_deref(), pv),
                                "location": fmt_loc(pv)?,
                            }))
                        })
                        .collect();
                    if !extras.is_empty() {
                        entry["additional_definitions"] = json!(extras);
                    }
                }
                procs.insert(pname.clone(), entry);
            }
        }

        // Optional: find all overrides of a specific proc across the entire inheritance subtree.
        let proc_overrides: Option<Vec<Value>> = proc_overrides_target.as_deref().map(|target| {
            let mut found = Vec::new();
            let mut stack = vec![ty];
            let mut visited = std::collections::HashSet::new();
            while let Some(node) = stack.pop() {
                if !visited.insert(node.index()) {
                    continue;
                }
                if let Some(tproc) = node.procs.get(target) {
                    for pv in &tproc.value {
                        let loc = index.location_path(pv.location).map(|p| {
                            format!(
                                "{}:{}",
                                p.strip_prefix(&index.env_dir)
                                    .unwrap_or(p)
                                    .to_string_lossy()
                                    .replace('\\', "/"),
                                pv.location.line
                            )
                        });
                        found.push(json!({
                            "type": node.path,
                            "signature": format_proc_signature(&node.path, target, tproc.declaration.as_deref(), pv),
                            "location": loc,
                        }));
                        if found.len() >= limit {
                            break;
                        }
                    }
                    if found.len() >= limit {
                        break;
                    }
                }
                if let Some(kids) = children_by_parent.get(&node.index()) {
                    let mut sorted = kids.clone();
                    sorted.sort_by(|a, b| b.path.cmp(&a.path));
                    stack.extend(sorted);
                }
            }
            found
        });

        let canonical_loc = index.canonical_type_location(ty);
        let fmt_type_loc = |loc: dm::Location| {
            index.location_path(loc).map(|p| {
                format!(
                    "{}:{}",
                    p.strip_prefix(&index.env_dir)
                        .unwrap_or(p)
                        .to_string_lossy()
                        .replace('\\', "/"),
                    loc.line
                )
            })
        };
        let location = fmt_type_loc(canonical_loc);
        let first_seen_location = (canonical_loc != ty.location)
            .then(|| fmt_type_loc(ty.location))
            .flatten();

        let icon_info = index.resolve_type_icon_info(ty).map(|(p, state)| {
            json!({
                "icon": p.strip_prefix(&index.env_dir).unwrap_or(&p).to_string_lossy().replace('\\', "/"),
                "icon_state": state,
            })
        });

        let total_vars = vars.len();
        let total_procs = procs.len();
        let vars_vec: Vec<Value> = vars.into_values().take(limit).collect();
        let procs_vec: Vec<Value> = procs.into_values().take(limit).collect();

        let mut resp = json!({
            "type_path": ty.path,
            "location": location,
            "parents": parents,
            "icon": icon_info,
            "exclude_builtins": exclude_builtins,
            "all_subtypes_count": all_subtypes_count,
            "total_subtypes": total_subtypes,
            "subtypes_count": subtypes.len(),
            "subtypes": subtypes,
            "total_vars": total_vars,
            "vars_count": vars_vec.len(),
            "vars": vars_vec,
            "total_procs": total_procs,
            "procs_count": procs_vec.len(),
            "procs": procs_vec,
            "truncated": subtypes.len() < total_subtypes || vars_vec.len() < total_vars || procs_vec.len() < total_procs,
        });
        if let Some(fsl) = first_seen_location {
            resp["first_seen_location"] = json!(fsl);
        }
        if let Some(overrides) = proc_overrides {
            resp["proc_overrides_query"] = json!(proc_overrides_target);
            resp["proc_overrides_count"] = json!(overrides.len());
            resp["proc_overrides"] = json!(overrides);
        }
        Ok(resp)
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
        let type_prefix = args
            .get("type_prefix")
            .and_then(Value::as_str)
            .map(|s| {
                let t = s.trim();
                if t.starts_with('/') {
                    t.to_ascii_lowercase()
                } else {
                    format!("/{}", t.to_ascii_lowercase())
                }
            })
            .filter(|s| s.len() > 1);
        let file_prefix = args
            .get("file_prefix")
            .and_then(Value::as_str)
            .map(|s| s.trim().replace('\\', "/").to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .clamp(1, 300) as usize;

        let index = self.ensure_index(args, false)?;
        let mut ranked: Vec<(u8, usize, Value)> = Vec::new();
        let mut total_matches = 0usize;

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
            if let Some(ref prefix) = type_prefix {
                let cont_low = sym.container.to_ascii_lowercase();
                let name_low = sym.name.to_ascii_lowercase();
                if !cont_low.starts_with(prefix) && !name_low.starts_with(prefix) {
                    continue;
                }
            }
            let rel = sym
                .path
                .strip_prefix(&index.env_dir)
                .unwrap_or(&sym.path)
                .to_string_lossy()
                .replace('\\', "/");
            if let Some(ref fp) = file_prefix {
                let rel_lc = rel.to_ascii_lowercase();
                if !rel_lc.starts_with(fp) && !rel_lc.contains(fp) {
                    continue;
                }
            }
            let rank: u8 = if query.is_empty() {
                3
            } else {
                let name_low = sym.name.to_ascii_lowercase();
                let leaf_low = name_low.rsplit('/').next().unwrap_or(&name_low);
                if name_low == query || leaf_low == query {
                    0 // Exact match
                } else if name_low.starts_with(&query) || leaf_low.starts_with(&query) {
                    1 // Prefix match
                } else if name_low.contains(&format!("_{query}"))
                    || name_low.contains(&format!("/{query}"))
                {
                    2 // Word/segment boundary match
                } else if name_low.contains(&query) {
                    3 // Substring match on symbol name
                } else if sym.container.to_ascii_lowercase().contains(&query) {
                    4 // Substring match on container
                } else {
                    continue;
                }
            };
            total_matches += 1;
            // Keep a generous working pool so top-ranked exact/prefix hits are never crowded out.
            if ranked.len() < limit * 8 || rank <= 1 {
                ranked.push((
                    rank,
                    sym.name.len(),
                    json!({
                        "name": sym.name,
                        "kind": kind_str,
                        "container": sym.container,
                        "detail": sym.detail,
                        "file": rel,
                        "line": sym.start_line + 1,
                        "column": sym.start_col + 1,
                    }),
                ));
            }
        }

        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let results: Vec<Value> = ranked.into_iter().take(limit).map(|(_, _, v)| v).collect();

        Ok(json!({
            "query": query,
            "kind": kind_filter,
            "type_prefix": type_prefix,
            "file_prefix": file_prefix,
            "total": total_matches,
            "count": results.len(),
            "truncated": results.len() < total_matches,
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
        let raw_col1 = args.get("column").and_then(Value::as_u64);
        let symbol_hint = args.get("symbol").and_then(Value::as_str);

        // Warm engine source index before borrowing workspace index.
        let _ = self.ensure_engine_source(args);
        let _ = self.ensure_index(args, false)?;
        let index = &self.workspace_cache.as_ref().unwrap().index;
        let engine_src = self.engine_source.as_ref();

        let full_path = resolve_input_file_for_index(index, raw_file);
        let col1 = resolve_target_column(&full_path, line1, raw_col1, symbol_hint)?;
        let line0 = line1.saturating_sub(1) as u32;
        let col0 = col1.saturating_sub(1) as u32;
        let overlays = HashMap::new();
        let mut line_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();

        let hover = index
            .hover(&full_path, line0, col0, &overlays)
            .and_then(|h| h.pointer("/contents/value").and_then(Value::as_str).map(strip_markdown_data_uris));
        let definitions = normalize_lsp_locations(
            index,
            &index
                .goto_definition(&full_path, line0, col0, &overlays)
                .unwrap_or(Value::Null),
            50,
            &mut line_cache,
        );
        let type_def = normalize_lsp_locations(
            index,
            &index
                .type_definition(&full_path, line0, col0, &overlays)
                .unwrap_or(Value::Null),
            20,
            &mut line_cache,
        );
        let impl_limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(1, 200) as usize;
        let implementations = normalize_lsp_locations(
            index,
            &index.implementation(&full_path, line0, col0, &overlays),
            impl_limit,
            &mut line_cache,
        );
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
            "hover": hover,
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
        let raw_col1 = args.get("column").and_then(Value::as_u64);
        let symbol_hint = args.get("symbol").and_then(Value::as_str);
        let include_decl = args
            .get("include_declaration")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 500) as usize;
        let filter = ReferenceFilter {
            type_prefix: args
                .get("type_prefix")
                .and_then(Value::as_str)
                .map(str::to_owned),
            file_prefix: args
                .get("file_prefix")
                .and_then(Value::as_str)
                .map(str::to_owned),
            calls_only: args
                .get("calls_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            strict_for_rename: false,
        };

        let index = self.ensure_index(args, false)?;
        let full_path = resolve_input_file_for_index(index, raw_file);
        let col1 = resolve_target_column(&full_path, line1, raw_col1, symbol_hint)?;
        let (resolved_symbol, refs_val) = index.references_filtered(
            &full_path,
            line1.saturating_sub(1) as u32,
            col1.saturating_sub(1) as u32,
            include_decl,
            &filter,
            500,
            &HashMap::new(),
        );
        let total = refs_val.as_array().map(|a| a.len()).unwrap_or(0);
        let mut line_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
        let refs = normalize_lsp_locations(index, &refs_val, limit, &mut line_cache);
        Ok(json!({
            "resolved_column": col1,
            "resolved_symbol": resolved_symbol,
            "total": total,
            "returned": refs.len(),
            "references": refs,
        }))
    }

    fn tool_signal_graph(&mut self, args: &Value) -> Result<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("signal");
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .clamp(1, 300) as usize;
        let file_prefix = args.get("file_prefix").and_then(Value::as_str);
        let index = self.ensure_index(args, false)?;
        match action {
            "signal" => {
                let signal = args
                    .get("signal")
                    .or_else(|| args.get("query"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("action='signal' requires 'signal' (e.g. 'COMSIG_ATOM_EXAMINE')"))?;
                Ok(index.signal_graph(signal, file_prefix, limit))
            }
            "type" | "component" => {
                let tp = args
                    .get("type_path")
                    .or_else(|| args.get("query"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("action='type' requires 'type_path' (e.g. '/datum/component/radioactive_emitter' or '/obj/machinery/reactor')"))?;
                Ok(index.component_graph(tp, file_prefix, limit))
            }
            "tgui" => {
                let q = args
                    .get("type_path")
                    .or_else(|| args.get("interface"))
                    .or_else(|| args.get("query"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("action='tgui' requires 'type_path' or 'interface' (e.g. '/obj/machinery/power/apc' or 'Apc')"))?;
                Ok(index.tgui_map(q, limit))
            }
            "call_graph" => {
                let depth = args.get("depth").and_then(Value::as_u64).unwrap_or(1) as usize;
                let max_nodes = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(60)
                    .clamp(1, 200) as usize;
                let overlays = HashMap::new();
                let mut graph = if let Some(proc_name) = args
                    .get("proc_name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let tp = args
                        .get("type_path")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    index.call_graph_for_proc_name(
                        tp,
                        proc_name,
                        depth,
                        max_nodes,
                        file_prefix,
                        &overlays,
                    )
                } else {
                    let raw_file = args
                        .get("file")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            anyhow!(
                                "action='call_graph' requires ('file' + 1-based 'line') or ('type_path' + 'proc_name')"
                            )
                        })?;
                    let line1 = args
                        .get("line")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| anyhow!("action='call_graph' requires 1-based 'line'"))?;
                    let file_path = {
                        let p = PathBuf::from(raw_file);
                        if p.is_absolute() {
                            normalize_path(&p)
                        } else {
                            normalize_path(&index.env_dir.join(p))
                        }
                    };
                    let line0 = line1.saturating_sub(1) as u32;
                    let col0 = if let Some(sym) = args
                        .get("symbol")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        std::fs::read_to_string(&file_path)
                            .ok()
                            .and_then(|txt| {
                                txt.lines()
                                    .nth(line0 as usize)
                                    .and_then(|l| l.find(sym))
                                    .map(|idx| l_utf16_prefix(&txt, line0 as usize, idx))
                            })
                            .unwrap_or(0)
                    } else {
                        args.get("column")
                            .and_then(Value::as_u64)
                            .unwrap_or(1)
                            .saturating_sub(1) as u32
                    };
                    index.call_graph_json_with_options(
                        &file_path,
                        line0,
                        col0,
                        depth,
                        max_nodes,
                        file_prefix,
                        &overlays,
                    )
                };

                // Strip redundant `abs_path` from MCP nodes to keep context compact.
                if let Some(nodes) = graph.get_mut("nodes").and_then(Value::as_array_mut) {
                    for node in nodes.iter_mut() {
                        if let Some(obj) = node.as_object_mut() {
                            obj.remove("abs_path");
                        }
                    }
                    if nodes.is_empty() {
                        graph["hint"] = json!(
                            "No enclosing proc found at the requested location; pass a proc declaration/body line or 'type_path' + 'proc_name'."
                        );
                    }
                }
                Ok(graph)
            }
            other => bail!("unsupported dm_signal_graph action '{other}' (expected signal, type, tgui, or call_graph)"),
        }
    }

    fn tool_rename(&mut self, args: &Value) -> Result<Value> {
        let raw_file = args
            .get("file")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required 'file'"))?;
        let line1 = args
            .get("line")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("missing required 1-based 'line'"))?;
        let raw_col1 = args.get("column").and_then(Value::as_u64);
        let symbol_hint = args.get("symbol").and_then(Value::as_str);
        let new_name = args
            .get("new_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("missing required 'new_name'"))?;
        let dry_run = args
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let line0 = line1.saturating_sub(1) as u32;
        let overlays = HashMap::new();

        let (env_dir, old_name, edit_plan) = {
            let index = self.ensure_index(args, false)?;
            let full_path = resolve_input_file_for_index(index, raw_file);
            let col1 = resolve_target_column(&full_path, line1, raw_col1, symbol_hint)?;
            let col0 = col1.saturating_sub(1) as u32;
            let prep = index.prepare_rename(&full_path, line0, col0, &overlays);
            if prep.is_null() {
                bail!("symbol at {raw_file}:{line1}:{col1} cannot be renamed (built-in, keyword, or unresolved)");
            }
            let old_name = prep
                .get("placeholder")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let rename_filter = ReferenceFilter {
                type_prefix: args
                    .get("type_prefix")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                file_prefix: args
                    .get("file_prefix")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                calls_only: false,
                strict_for_rename: true,
            };
            let ws_edit = index.rename_filtered(&full_path, line0, col0, new_name, &rename_filter, &overlays);
            let Some(changes) = ws_edit.get("changes").and_then(Value::as_object) else {
                bail!("rename produced no workspace edits (verify '{new_name}' is a valid DM identifier)");
            };
            let mut plan: Vec<(PathBuf, Vec<PendingTextEdit>)> = Vec::new();
            for (uri, edits_val) in changes {
                let Some(path) = uri_to_path(uri) else {
                    continue;
                };
                let mut file_edits = Vec::new();
                if let Some(arr) = edits_val.as_array() {
                    for ed in arr {
                        let sl = ed.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let sc = ed.pointer("/range/start/character").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let el = ed.pointer("/range/end/line").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let ec = ed.pointer("/range/end/character").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let nt = ed.get("newText").and_then(Value::as_str).unwrap_or(new_name).to_owned();
                        file_edits.push(PendingTextEdit {
                            start_line0: sl,
                            start_col0: sc,
                            end_line0: el,
                            end_col0: ec,
                            new_text: nt,
                        });
                    }
                }
                if !file_edits.is_empty() {
                    plan.push((path, file_edits));
                }
            }
            (index.env_dir.clone(), old_name, plan)
        };

        let mut summary_edits = Vec::new();
        let mut total_edits = 0usize;
        let files_affected = edit_plan.len();

        for (path, edits) in &edit_plan {
            let rel = path
                .strip_prefix(&env_dir)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(path).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            for ed in edits {
                total_edits += 1;
                if summary_edits.len() < 150 {
                    let preview = lines
                        .get(ed.start_line0)
                        .map(|l| l.trim().to_owned())
                        .unwrap_or_default();
                    summary_edits.push(json!({
                        "file": rel,
                        "line": ed.start_line0 + 1,
                        "column": ed.start_col0 + 1,
                        "new_text": ed.new_text,
                        "preview": preview,
                    }));
                }
            }
        }

        if !dry_run {
            for (path, edits) in &edit_plan {
                apply_text_edits_to_file(path, edits)?;
            }
            // Invalidate workspace cache so the next semantic call sees updated symbols immediately.
            self.workspace_cache = None;
        }

        Ok(json!({
            "old_name": old_name,
            "new_name": new_name,
            "dry_run": dry_run,
            "applied": !dry_run,
            "files_affected": files_affected,
            "total_edits": total_edits,
            "edits": summary_edits,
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

        let max_lines = args
            .get("max_lines")
            .and_then(Value::as_u64)
            .unwrap_or(45)
            .clamp(5, 150) as usize;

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
            Some(h) => {
                let snippet = es.snippet_for_hit(&h, max_lines);
                Ok(json!({
                    "found": true,
                    "label": h.label,
                    "file": h.rel_path,
                    "abs_path": h.file.display().to_string(),
                    "line": h.line,
                    "snippet": snippet,
                }))
            }
            None => {
                let suggestions = es.suggest(kind.as_str(), name);
                Ok(json!({
                    "found": false,
                    "kind": kind,
                    "name": name,
                    "owner_type": owner_type,
                    "suggestions": suggestions,
                }))
            }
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
            bail!("{msg}");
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
        if let Some(codes) = args.get("codes").and_then(Value::as_array) {
            body["codes"] = json!(codes);
        }
        if let Some(exclude_codes) = args.get("exclude_codes").and_then(Value::as_array) {
            body["exclude_codes"] = json!(exclude_codes);
        }
        if let Some(severity) = args.get("severity").and_then(Value::as_str) {
            body["severity"] = json!(severity);
        }
        self.call_atelier(args, "POST", "/api/v1/atelier/dmm/lint", "", body)
    }

    fn tool_dmm_inspect(&mut self, args: &Value) -> Result<ToolOutput> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("summary");
        match action {
            "list" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200);
                let qs = format!("q={}&limit={}", url_encode(q), limit);
                Ok(ToolOutput::json(self.call_atelier(
                    args,
                    "GET",
                    "/api/v1/atelier/dmm/list",
                    &qs,
                    Value::Null,
                )?))
            }
            "stations" => Ok(ToolOutput::json(self.call_atelier(
                args,
                "GET",
                "/api/v1/atelier/dmm/stations",
                "",
                Value::Null,
            )?)),
            "summary" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'path'"))?;
                let z = args.get("z").and_then(Value::as_i64).unwrap_or(1);
                let include_image = args
                    .get("include_image")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let requested_scale = args.get("scale").and_then(Value::as_u64).map(|s| s as u32);
                let qs = format!("path={}&z={}", url_encode(path), z);
                let mut data = self.call_atelier(
                    args,
                    "GET",
                    "/api/v1/atelier/dmm/summary",
                    &qs,
                    Value::Null,
                )?;
                let mut minimap_b64 = None;
                if let Some(map) = data.as_object_mut() {
                    let mw = map.get("minimap_width").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let mh = map.get("minimap_height").and_then(Value::as_u64).unwrap_or(0) as u32;
                    if let Some(raw) = map.remove("minimap_png_base64") {
                        if let Some(s) = raw.as_str().filter(|s| !s.is_empty()) {
                            let stripped = s.strip_prefix("data:image/png;base64,").unwrap_or(s);
                            // Upscale tiny minimaps (e.g. 32x24 -> 64x48) so vision models can read them crisply.
                            let auto_factor = if mw.max(mh) > 0 && mw.max(mh) < 200 {
                                (256 / mw.max(mh)).clamp(1, 8)
                            } else {
                                1
                            };
                            let factor = requested_scale.unwrap_or(auto_factor).clamp(1, 16);
                            let mut final_b64 = stripped.to_owned();
                            if include_image && factor > 1 {
                                if let Ok(decoded) = dmrun_atelier::base64::decode(stripped) {
                                    if let Ok((ow, oh, scaled_png)) =
                                        dmrun_atelier::upscale_png_nearest(&decoded, factor)
                                    {
                                        map.insert("minimap_width".to_owned(), json!(ow));
                                        map.insert("minimap_height".to_owned(), json!(oh));
                                        final_b64 = dmrun_atelier::base64::encode(&scaled_png);
                                    }
                                }
                            }
                            minimap_b64 = Some(final_b64);
                        }
                    }
                    map.insert(
                        "minimap_image_attached".to_owned(),
                        json!(include_image && minimap_b64.is_some()),
                    );
                }
                if include_image {
                    if let Some(b64) = minimap_b64 {
                        return Ok(ToolOutput::with_png(data, b64));
                    }
                }
                Ok(ToolOutput::json(data))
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
                Ok(ToolOutput::json(self.call_atelier(
                    args,
                    "GET",
                    "/api/v1/atelier/dmm/tile",
                    &qs,
                    Value::Null,
                )?))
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
                let unique_only = args
                    .get("unique_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100);
                let fetch_limit = if unique_only { 5000 } else { limit };
                let mut qs = format!(
                    "path={}&q={}&limit={}",
                    url_encode(path),
                    url_encode(query),
                    fetch_limit
                );
                if let Some(z) = args.get("z").and_then(Value::as_i64) {
                    qs.push_str(&format!("&z={z}"));
                }
                let raw = self.call_atelier(
                    args,
                    "GET",
                    "/api/v1/atelier/dmm/search",
                    &qs,
                    Value::Null,
                )?;
                if !unique_only {
                    return Ok(ToolOutput::json(raw));
                }
                let mut grouped: BTreeMap<String, (String, usize, Value)> = BTreeMap::new();
                if let Some(arr) = raw.get("matches").and_then(Value::as_array) {
                    for m in arr {
                        let p = m.get("path").and_then(Value::as_str).unwrap_or("").to_owned();
                        let kind = m.get("kind").and_then(Value::as_str).unwrap_or("").to_owned();
                        let entry = grouped.entry(p).or_insert_with(|| {
                            (
                                kind,
                                0,
                                json!({
                                    "x": m.get("x").cloned().unwrap_or(Value::Null),
                                    "y": m.get("y").cloned().unwrap_or(Value::Null),
                                    "z": m.get("z").cloned().unwrap_or(Value::Null),
                                }),
                            )
                        });
                        entry.1 += 1;
                    }
                }
                let mut items: Vec<Value> = grouped
                    .into_iter()
                    .map(|(p, (kind, count, first))| {
                        json!({
                            "path": p,
                            "kind": kind,
                            "count": count,
                            "first": first,
                        })
                    })
                    .collect();
                items.sort_by(|a, b| {
                    b["count"]
                        .as_u64()
                        .unwrap_or(0)
                        .cmp(&a["count"].as_u64().unwrap_or(0))
                });
                let total_unique = items.len();
                items.truncate(limit as usize);
                Ok(ToolOutput::json(json!({
                    "path": path,
                    "query": query,
                    "unique_only": true,
                    "total_matches": raw.get("total_matches").cloned().unwrap_or(json!(0)),
                    "total_unique": total_unique,
                    "returned": items.len(),
                    "unique_prefabs": items,
                })))
            }
            "placements" => {
                let tp = args
                    .get("type_path")
                    .or_else(|| args.get("query"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("action='placements' requires 'type_path' (e.g. '/obj/machinery/power/apc')"))?;
                let include_subtypes = args
                    .get("include_subtypes")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let group_by_map = args
                    .get("group_by_map")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50)
                    .clamp(1, 500) as usize;
                let index = self.ensure_index(args, false)?;
                let fetch_limit = if group_by_map { 5000 } else { limit };
                let mut res = index.find_dmm_placements(tp, include_subtypes, fetch_limit);

                if group_by_map {
                    let mut by_map: BTreeMap<String, (usize, Value)> = BTreeMap::new();
                    if let Some(arr) = res.get("placements").and_then(Value::as_array) {
                        for item in arr {
                            let mp = item
                                .get("map_path")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let count_in_map = item
                                .get("count_in_map")
                                .and_then(Value::as_u64)
                                .unwrap_or(1) as usize;
                            by_map.entry(mp).or_insert_with(|| {
                                (
                                    count_in_map,
                                    json!({
                                        "x": item.get("x").cloned().unwrap_or(Value::Null),
                                        "y": item.get("y").cloned().unwrap_or(Value::Null),
                                        "z": item.get("z").cloned().unwrap_or(Value::Null),
                                        "exact_path": item.get("exact_path").cloned().unwrap_or(Value::Null),
                                    }),
                                )
                            });
                        }
                    }
                    let mut maps: Vec<Value> = by_map
                        .into_iter()
                        .map(|(mp, (count, sample))| {
                            json!({ "path": mp, "count": count, "sample": sample })
                        })
                        .collect();
                    maps.sort_by(|a, b| {
                        b["count"]
                            .as_u64()
                            .unwrap_or(0)
                            .cmp(&a["count"].as_u64().unwrap_or(0))
                    });
                    let truncated = maps.len() > limit;
                    maps.truncate(limit);
                    return Ok(ToolOutput::json(json!({
                        "type_path": res.get("type_path").cloned().unwrap_or(json!(tp)),
                        "group_by_map": true,
                        "total_maps_matched": res.get("total_maps_matched").cloned().unwrap_or(json!(0)),
                        "total_placements": res.get("total_placements").cloned().unwrap_or(json!(0)),
                        "returned_maps": maps.len(),
                        "truncated": truncated,
                        "maps": maps,
                    })));
                }

                // Compact MCP placement entries: add canonical `path` alias and drop redundant `abs_path`.
                if let Some(arr) = res.get_mut("placements").and_then(Value::as_array_mut) {
                    for item in arr.iter_mut() {
                        if let Some(obj) = item.as_object_mut() {
                            obj.remove("abs_path");
                            if let Some(mp) = obj.get("map_path").cloned() {
                                obj.insert("path".to_owned(), mp);
                            }
                        }
                    }
                }
                Ok(ToolOutput::json(res))
            }
            other => bail!("unsupported dm_dmm_inspect action '{other}' (expected list, stations, summary, tile, search, or placements)"),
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
            if action == "create" {
                if !map.contains_key("z_levels") {
                    if let Some(z) = map.remove("z") {
                        map.insert("z_levels".to_owned(), z);
                    }
                } else {
                    map.remove("z");
                }
            }
        }
        let route = match action {
            "read_region" => "/api/v1/atelier/dmm/region",
            "save" => "/api/v1/atelier/dmm/save",
            "create" => "/api/v1/atelier/dmm/create",
            other => bail!("unsupported dm_dmm_patch action '{other}' (expected read_region, save, create)"),
        };
        self.call_atelier(args, "POST", route, "", payload)
    }

    fn tool_dmi_inspect(&self, args: &Value) -> Result<ToolOutput> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("inspect");
        match action {
            "list" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200);
                let qs = format!("q={}&limit={}", url_encode(q), limit);
                Ok(ToolOutput::json(self.call_atelier(
                    args,
                    "GET",
                    "/api/v1/atelier/dmi/tree",
                    &qs,
                    Value::Null,
                )?))
            }
            "inspect" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'path'"))?;
                let qs = format!("path={}", url_encode(path));
                Ok(ToolOutput::json(self.call_atelier(
                    args,
                    "GET",
                    "/api/v1/atelier/dmi/meta",
                    &qs,
                    Value::Null,
                )?))
            }
            "render" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing required 'path'"))?;
                let state = args.get("state").and_then(Value::as_str);
                let dir = args.get("dir").and_then(Value::as_i64).unwrap_or(2) as i32;
                let frame = args.get("frame").and_then(Value::as_u64).unwrap_or(0) as u32;
                let default_scale = if state.is_some() { 4 } else { 1 };
                let scale = args
                    .get("scale")
                    .and_then(Value::as_u64)
                    .unwrap_or(default_scale) as u32;
                let ws = self.resolve_workspace_root(args)?;
                let rendered =
                    dmrun_atelier::render_dmi_preview(&ws, path, state, dir, frame, scale)?;
                let png_b64 = dmrun_atelier::base64::encode(&rendered.png_bytes);
                let meta = json!({
                    "path": rendered.path,
                    "state": rendered.state,
                    "dir": rendered.dir,
                    "frame": rendered.frame,
                    "cell_width": rendered.cell_width,
                    "cell_height": rendered.cell_height,
                    "output_width": rendered.output_width,
                    "output_height": rendered.output_height,
                    "scale": rendered.scale,
                    "image_attached": true,
                });
                Ok(ToolOutput::with_png(meta, png_b64))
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
                Ok(ToolOutput::json(self.call_atelier(
                    args,
                    "POST",
                    "/api/v1/atelier/dmi/create",
                    "",
                    body,
                )?))
            }
            other => bail!("unsupported dm_dmi_inspect action '{other}' (expected list, inspect, render, create)"),
        }
    }

    fn tool_gags_inspect(&self, args: &Value) -> Result<ToolOutput> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("list");
        match action {
            "list" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200);
                let qs = format!("q={}&limit={}", url_encode(q), limit);
                Ok(ToolOutput::json(self.call_atelier(
                    args,
                    "GET",
                    "/api/v1/atelier/gags/list",
                    &qs,
                    Value::Null,
                )?))
            }
            "inspect" => {
                let ws = self.resolve_workspace_root(args)?;
                let slot = args.get("slot").and_then(Value::as_str);
                let mut resolved_meta: Option<(String, String, Option<String>, Vec<String>, Option<String>)> = None;
                let path = if let Some(tp) = args.get("type_path").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    let info = dmrun_atelier::resolve_gags_for_typepath_slot(&ws, tp, slot)
                        .ok_or_else(|| anyhow!("could not resolve GAGS config for DM type_path '{tp}'"))?;
                    let p = info.1.clone();
                    resolved_meta = Some(info);
                    p
                } else {
                    args.get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("missing required 'path' or 'type_path'"))?
                        .to_owned()
                };
                let qs = format!("path={}", url_encode(&path));
                let mut data = self.call_atelier(
                    args,
                    "GET",
                    "/api/v1/atelier/gags/config",
                    &qs,
                    Value::Null,
                )?;
                if let (Some(map), Some((cfg_ty, _, icon_rel, def_colors, def_state))) =
                    (data.as_object_mut(), resolved_meta)
                {
                    map.insert("resolved_config_type".to_owned(), json!(cfg_ty));
                    if let Some(ic) = icon_rel {
                        map.insert("resolved_icon_path".to_owned(), json!(ic));
                    }
                    if !def_colors.is_empty() {
                        map.insert("default_colors".to_owned(), json!(def_colors));
                    }
                    if let Some(st) = def_state {
                        map.insert("default_icon_state".to_owned(), json!(st));
                    }
                }
                Ok(ToolOutput::json(data))
            }
            "render" => {
                let ws = self.resolve_workspace_root(args)?;
                let slot = args.get("slot").and_then(Value::as_str);
                let mut resolved_icon: Option<String> = None;
                let mut resolved_colors: Vec<String> = Vec::new();
                let mut resolved_state: Option<String> = None;
                let path: String = if let Some(tp) = args.get("type_path").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    let (_, json_rel, icon_rel, def_colors, def_state) =
                        dmrun_atelier::resolve_gags_for_typepath_slot(&ws, tp, slot)
                            .ok_or_else(|| anyhow!("could not resolve GAGS config for DM type_path '{tp}'"))?;
                    resolved_icon = icon_rel;
                    resolved_colors = def_colors;
                    resolved_state = def_state;
                    json_rel
                } else {
                    args.get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("missing required 'path' or 'type_path'"))?
                        .to_owned()
                };
                let mut colors: Vec<String> = args
                    .get("colors")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                if colors.is_empty() && !resolved_colors.is_empty() {
                    colors = resolved_colors;
                }

                // Inspect config metadata so we can prefer a state matching the filename stem
                // and surface `available_states` + `color_slots` in the response.
                let cfg_info = self
                    .call_atelier(
                        args,
                        "GET",
                        "/api/v1/atelier/gags/config",
                        &format!("path={}", url_encode(&path)),
                        Value::Null,
                    )
                    .ok();
                let available_states: Vec<String> = cfg_info
                    .as_ref()
                    .and_then(|c| c.get("states"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let color_slots = cfg_info
                    .as_ref()
                    .and_then(|c| c.get("color_slots"))
                    .and_then(Value::as_u64);

                let user_state = args
                    .get("icon_state")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty());
                let valid_resolved_state = resolved_state.as_deref().filter(|st| {
                    available_states.is_empty()
                        || available_states.iter().any(|a| a == st)
                });
                let explicit_state = user_state.or(valid_resolved_state);
                let inferred_state = if explicit_state.is_none() {
                    let stem = Path::new(&path)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    available_states
                        .iter()
                        .find(|st| st.eq_ignore_ascii_case(stem))
                        .or_else(|| available_states.first())
                        .map(String::as_str)
                } else {
                    None
                };

                let mut body = json!({
                    "config_path": path,
                    "colors": colors,
                    "dir": args.get("dir").and_then(Value::as_i64).unwrap_or(2),
                    "frame": args.get("frame").and_then(Value::as_u64).unwrap_or(0),
                });
                if let Some(st) = explicit_state.or(inferred_state) {
                    body["icon_state"] = json!(st);
                }
                if let Some(ic) = args
                    .get("icon_path")
                    .and_then(Value::as_str)
                    .or(resolved_icon.as_deref())
                {
                    body["icon_path"] = json!(ic);
                }
                let mut data = self.call_atelier(
                    args,
                    "POST",
                    "/api/v1/atelier/gags/render",
                    "",
                    body,
                )?;
                let scale = args.get("scale").and_then(Value::as_u64).unwrap_or(4) as u32;
                let mut final_b64 = None;
                if let Some(map) = data.as_object_mut() {
                    if !available_states.is_empty() {
                        map.insert("available_states".to_owned(), json!(available_states));
                    }
                    if let Some(slots) = color_slots {
                        map.insert("color_slots".to_owned(), json!(slots));
                    }
                    if let Some(raw) = map.remove("png_base64") {
                        if let Some(s) = raw.as_str().filter(|s| !s.is_empty()) {
                            let stripped = s.strip_prefix("data:image/png;base64,").unwrap_or(s);
                            if scale > 1 {
                                if let Ok(decoded) = dmrun_atelier::base64::decode(stripped) {
                                    if let Ok((ow, oh, scaled_png)) =
                                        dmrun_atelier::upscale_png_nearest(&decoded, scale)
                                    {
                                        map.insert("output_width".to_owned(), json!(ow));
                                        map.insert("output_height".to_owned(), json!(oh));
                                        map.insert("scale".to_owned(), json!(scale));
                                        final_b64 = Some(dmrun_atelier::base64::encode(&scaled_png));
                                    }
                                }
                            }
                            if final_b64.is_none() {
                                final_b64 = Some(stripped.to_owned());
                            }
                        }
                    }
                    map.insert("image_attached".to_owned(), json!(final_b64.is_some()));
                }
                if let Some(b64) = final_b64 {
                    Ok(ToolOutput::with_png(data, b64))
                } else {
                    Ok(ToolOutput::json(data))
                }
            }
            other => bail!("unsupported dm_gags_inspect action '{other}' (expected list, inspect, render)"),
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
        // Default to strict (`lenient: false`) so undefined procs and runtime typos fail loudly
        // instead of silently returning `null`.
        let lenient = args
            .get("lenient")
            .and_then(Value::as_bool)
            .unwrap_or(false);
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
        let mut seen_errs = std::collections::HashSet::new();
        let runtime_errors: Vec<String> = stderr
            .lines()
            .chain(stdout.lines())
            .filter_map(|l| {
                let trimmed = l.trim();
                let low = trimmed.to_ascii_lowercase();
                let is_err = low.contains("runtime error")
                    || low.contains("runtime in ")
                    || low.contains("error:")
                    || low.contains("panic")
                    || low.contains("crash(");
                if !is_err {
                    return None;
                }
                // Deduplicate identical messages echoed to both `[world.log]` stdout and stderr
                // (e.g. `runtime error: X` vs `runtime error at file.dm:56: X`), preferring the
                // location-annotated line when both appear.
                let canonical = trimmed
                    .strip_prefix("[world.log]")
                    .unwrap_or(trimmed)
                    .trim()
                    .to_owned();
                let dedup_key = if let Some(rest) = canonical.strip_prefix("runtime error at ") {
                    rest.split_once(": ")
                        .map(|(_, msg)| format!("runtime error: {msg}"))
                        .unwrap_or_else(|| canonical.clone())
                } else {
                    canonical.clone()
                };
                if seen_errs.insert(dedup_key) {
                    Some(canonical)
                } else {
                    None
                }
            })
            .take(50)
            .collect();

        Ok(json!({
            "dme_path": dme_path.display().to_string(),
            "dmrun_bin": dmrun_bin.display().to_string(),
            "ticks": ticks,
            "lenient": lenient,
            "exit_code": exit_code,
            "clean_boot": exit_code == 0 && !timed_out && runtime_errors.is_empty(),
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
        let env_token = std::env::var("DMRUN_ADMIN_TOKEN").ok();
        let token = args
            .get("token")
            .and_then(Value::as_str)
            .or(env_token.as_deref());
        let target_path = args.get("path").and_then(Value::as_str);

        let full_url = match target_path {
            Some(p) if !p.trim().is_empty() => {
                format!("{base_url}/admin/reload?path={}", url_encode(p.trim()))
            }
            _ => format!("{base_url}/admin/reload"),
        };
        let (status, body) = http_request("POST", &full_url, token, None, Duration::from_secs(15))?;
        let parsed: Value = serde_json::from_str(&body)
            .unwrap_or_else(|_| json!({ "raw": body }));
        Ok(json!({
            "status": status,
            "endpoint": full_url,
            "report": parsed,
        }))
    }

    fn tool_live_world(&self, args: &Value) -> Result<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing required 'action'"))?;
        let base_url = args
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("http://127.0.0.1:8380")
            .trim_end_matches('/');
        let env_token = std::env::var("DMRUN_ADMIN_TOKEN").ok();
        let token = args
            .get("token")
            .and_then(Value::as_str)
            .or(env_token.as_deref());

        let (method, path, body, timeout) = match action {
            "status" => ("GET", "/admin/map/status".to_owned(), None, Duration::from_secs(15)),
            "clients" => ("GET", "/admin/map/clients".to_owned(), None, Duration::from_secs(15)),
            "areas" => {
                let z = args.get("z").and_then(Value::as_i64).unwrap_or(1);
                ("GET", format!("/admin/map/areas?z={z}"), None, Duration::from_secs(15))
            }
            "hot_reload_status" => ("GET", "/admin/hot-reload/status".to_owned(), None, Duration::from_secs(10)),
            "pause" => ("POST", "/admin/map/pause".to_owned(), None, Duration::from_secs(15)),
            "resume" => ("POST", "/admin/map/resume".to_owned(), None, Duration::from_secs(15)),
            "step" => {
                let ticks = args.get("ticks").and_then(Value::as_u64).unwrap_or(1);
                ("POST", "/admin/map/step".to_owned(), Some(json!({ "ticks": ticks })), Duration::from_secs(20))
            }
            "vv_tile" => {
                let x = args.get("x").and_then(Value::as_i64).ok_or_else(|| anyhow!("vv_tile requires 'x'"))?;
                let y = args.get("y").and_then(Value::as_i64).ok_or_else(|| anyhow!("vv_tile requires 'y'"))?;
                let z = args.get("z").and_then(Value::as_i64).unwrap_or(1);
                ("GET", format!("/admin/vv/tile?x={x}&y={y}&z={z}"), None, Duration::from_secs(15))
            }
            "vv_obj" => {
                let id = args.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow!("vv_obj requires 'id'"))?;
                ("GET", format!("/admin/vv/obj?id={id}"), None, Duration::from_secs(15))
            }
            "vv_set" => {
                let id = args.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow!("vv_set requires 'id'"))?;
                let key = args.get("key").and_then(Value::as_str).ok_or_else(|| anyhow!("vv_set requires 'key'"))?;
                let value = args
                    .get("value")
                    .map(to_dm_literal)
                    .ok_or_else(|| anyhow!("vv_set requires 'value'"))?;
                ("POST", "/admin/vv/set".to_owned(), Some(json!({ "id": id, "key": key, "value": value })), Duration::from_secs(15))
            }
            "vv_spawn" => {
                let type_path = args
                    .get("path")
                    .or_else(|| args.get("type_path"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("vv_spawn requires 'path' (DM type path, e.g. '/obj/item/crowbar')"))?;
                let x = args.get("x").and_then(Value::as_i64).ok_or_else(|| anyhow!("vv_spawn requires 'x'"))?;
                let y = args.get("y").and_then(Value::as_i64).ok_or_else(|| anyhow!("vv_spawn requires 'y'"))?;
                let z = args.get("z").and_then(Value::as_i64).unwrap_or(1);
                let mut payload = json!({ "path": type_path, "x": x, "y": y, "z": z });
                if let Some(vars) = args.get("vars") {
                    payload["vars"] = coerce_spawn_vars(vars);
                }
                if let Some(skip) = args.get("skip_new").and_then(Value::as_bool) {
                    payload["skip_new"] = json!(skip);
                }
                ("POST", "/admin/vv/spawn".to_owned(), Some(payload), Duration::from_secs(15))
            }
            "vv_delete" => {
                let id = args.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow!("vv_delete requires 'id'"))?;
                ("POST", "/admin/vv/delete".to_owned(), Some(json!({ "id": id })), Duration::from_secs(15))
            }
            "patch_tiles" => {
                let edits = args
                    .get("edits")
                    .cloned()
                    .ok_or_else(|| anyhow!("patch_tiles requires 'edits' array"))?;
                ("POST", "/admin/map/patch".to_owned(), Some(json!({ "edits": edits })), Duration::from_secs(20))
            }
            "capture_tiles" => {
                let x = args.get("x").and_then(Value::as_i64).ok_or_else(|| anyhow!("capture_tiles requires 'x'"))?;
                let y = args.get("y").and_then(Value::as_i64).ok_or_else(|| anyhow!("capture_tiles requires 'y'"))?;
                let z = args.get("z").and_then(Value::as_i64).unwrap_or(1);
                let width = args.get("width").and_then(Value::as_i64).unwrap_or(1);
                let height = args.get("height").and_then(Value::as_i64).unwrap_or(1);
                let strip = args.get("strip_runtime_noise").and_then(Value::as_bool).unwrap_or(true);
                (
                    "POST",
                    "/admin/map/capture".to_owned(),
                    Some(json!({ "x": x, "y": y, "z": z, "width": width, "height": height, "strip_runtime_noise": strip })),
                    Duration::from_secs(20),
                )
            }
            "map_control" => {
                let control_action = args
                    .get("control_action")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("map_control requires 'control_action'"))?;
                let mut payload = json!({ "action": control_action });
                for k in ["ckey", "x", "y", "z", "relative_z", "type_path", "mob_id", "resume"] {
                    if let Some(v) = args.get(k) {
                        payload[k] = v.clone();
                    }
                }
                ("POST", "/admin/map/control".to_owned(), Some(payload), Duration::from_secs(15))
            }
            "snapshot_save" => {
                let name = args.get("name").and_then(Value::as_str).unwrap_or("mcp_checkpoint");
                ("POST", "/admin/map/snapshot/save".to_owned(), Some(json!({ "name": name })), Duration::from_secs(60))
            }
            "snapshot_restore" => {
                let name = args.get("name").and_then(Value::as_str).unwrap_or("mcp_checkpoint");
                ("POST", "/admin/map/snapshot/restore".to_owned(), Some(json!({ "name": name })), Duration::from_secs(60))
            }
            "profile_start" => {
                let mut payload = json!({});
                if let Some(t) = args.get("max_ticks").and_then(Value::as_u64) {
                    payload["max_ticks"] = json!(t);
                }
                if let Some(s) = args.get("max_seconds").and_then(Value::as_f64) {
                    payload["max_seconds"] = json!(s);
                }
                ("POST", "/admin/profile/start".to_owned(), Some(payload), Duration::from_secs(10))
            }
            "profile_status" => ("GET", "/admin/profile/status".to_owned(), None, Duration::from_secs(10)),
            "profile_stop" => {
                let fmt = args.get("format").and_then(Value::as_str).unwrap_or("json");
                ("POST", format!("/admin/profile/stop?format={}", url_encode(fmt)), None, Duration::from_secs(20))
            }
            "incidents" => ("GET", "/admin/incidents".to_owned(), None, Duration::from_secs(10)),
            "incident_detail" => {
                let id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("incident_detail requires string 'id'"))?;
                ("GET", format!("/admin/incidents/{}", url_encode(id)), None, Duration::from_secs(10))
            }
            "incident_capture" => ("POST", "/admin/incidents/capture".to_owned(), None, Duration::from_secs(10)),
            "reboot" => ("POST", "/admin/reboot".to_owned(), None, Duration::from_secs(15)),
            other => bail!("unsupported dm_live_world action '{other}'"),
        };

        let full_url = format!("{base_url}{path}");
        let (status, resp_body) = http_request(method, &full_url, token, body.as_ref(), timeout)?;
        let mut parsed: Value = serde_json::from_str(&resp_body)
            .unwrap_or_else(|_| json!({ "raw": tail_chars(&resp_body, 12_000) }));
        if status >= 400 {
            bail!("DMRun server HTTP {status} on {method} {path}: {parsed}");
        }
        // When stepping paused ticks, wait briefly for step_budget to drain so chained vv_obj calls
        // read post-step state deterministically (avoid async race).
        if action == "step" {
            let requested_ticks = args.get("ticks").and_then(Value::as_u64).unwrap_or(1);
            let wait = args
                .get("wait")
                .and_then(Value::as_bool)
                .unwrap_or(requested_ticks <= 100);
            if wait && parsed.get("step_budget").and_then(Value::as_u64).unwrap_or(0) > 0 {
                let status_url = format!("{base_url}/admin/map/status");
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(15));
                    if let Ok((200, st_body)) =
                        http_request("GET", &status_url, token, None, Duration::from_secs(2))
                    {
                        if let Ok(st_val) = serde_json::from_str::<Value>(&st_body) {
                            let rem = st_val
                                .get("step_budget")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            if rem == 0 {
                                if let Some(map) = parsed.as_object_mut() {
                                    map.insert("step_budget".to_owned(), json!(0));
                                    if let Some(tc) = st_val.get("tick_count").cloned() {
                                        map.insert("tick_count".to_owned(), tc);
                                    }
                                    if let Some(wt) = st_val.get("world_time").cloned() {
                                        map.insert("world_time".to_owned(), wt);
                                    }
                                    map.insert("waited".to_owned(), json!(true));
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
        Ok(json!({
            "action": action,
            "status": status,
            "endpoint": full_url,
            "result": parsed,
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

                let env_dir = dme_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(normalize_path)
                    .unwrap_or_else(|| PathBuf::from("."));
                let mut session =
                    ManagedDapSession::spawn(&dap_bin, dme_path.display().to_string(), env_dir)?;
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
                    .map(|(k, v)| {
                        if v.is_empty() || v == "1" {
                            k.clone()
                        } else {
                            format!("{k}={v}")
                        }
                    })
                    .collect();
                let mut launch_args = json!({
                    "program": dme_path.display().to_string(),
                    "dmrunBin": dmrun_bin.display().to_string(),
                    "defines": defines_strings,
                    "lenient": args.get("lenient").and_then(Value::as_bool).unwrap_or(false),
                    "headless": args.get("headless").and_then(Value::as_bool).unwrap_or(true),
                    "stopOnEntry": args.get("stop_on_entry").and_then(Value::as_bool).unwrap_or(false),
                });
                if let Some(ticks) = args.get("ticks").and_then(Value::as_u64) {
                    launch_args["ticks"] = json!(ticks);
                }
                if let Some(http_port) = args.get("http_port").and_then(Value::as_u64) {
                    launch_args["httpPort"] = json!(http_port);
                }
                let launch_resp =
                    session.request("launch", launch_args, Duration::from_secs(20))?;

                // Optional initial source breakpoints: [{ file, lines: [12, 34] or [{ line, condition?, hitCondition?, logMessage? }] }]
                // Automatically resolves workspace-relative file paths against the .dme directory!
                let mut bp_results = Vec::new();
                if let Some(bps) = args.get("breakpoints").and_then(Value::as_array) {
                    for entry in bps {
                        if let Some(file) = entry.get("file").and_then(Value::as_str) {
                            let resolved_file = session.resolve_source_path(file);
                            let lines: Vec<Value> = entry
                                .get("lines")
                                .or_else(|| entry.get("breakpoints"))
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(normalize_dap_breakpoint_spec)
                                        .collect()
                                })
                                .unwrap_or_default();
                            let resp = session.request(
                                "setBreakpoints",
                                json!({ "source": { "path": resolved_file }, "breakpoints": lines }),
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
                let (state, unverified_breakpoints, output) =
                    summarize_dap_outcome(&bp_results, &events);
                let dme_str = session.dme_path.clone();
                self.dap = Some(session);

                Ok(json!({
                    "started": state != "terminated",
                    "state": state,
                    "dme": dme_str,
                    "unverified_breakpoints": unverified_breakpoints,
                    "output": output,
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
                let resolved_file = session.resolve_source_path(file);
                let lines: Vec<Value> = args
                    .get("lines")
                    .or_else(|| args.get("breakpoints"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(normalize_dap_breakpoint_spec)
                            .collect()
                    })
                    .unwrap_or_default();
                let resp = session.request(
                    "setBreakpoints",
                    json!({ "source": { "path": resolved_file }, "breakpoints": lines }),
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
                    "step" => match args
                        .get("mode")
                        .or_else(|| args.get("step_kind"))
                        .and_then(Value::as_str)
                        .unwrap_or("next")
                    {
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
                // If caller supplies an explicit `variables_reference` (e.g. expanding `src` or a list),
                // query that child container directly.
                if let Some(vref) = args
                    .get("variables_reference")
                    .or_else(|| args.get("variablesReference"))
                    .and_then(Value::as_i64)
                    .filter(|&r| r > 0)
                {
                    let vars = session.request(
                        "variables",
                        json!({ "variablesReference": vref }),
                        Duration::from_secs(5),
                    )?;
                    return Ok(json!({
                        "variables_reference": vref,
                        "variables": vars.pointer("/body/variables").cloned().unwrap_or(json!([]))
                    }));
                }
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
                                "variablesReference": vref,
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
// Workspace Mtime Stamps, Location Normalization, Safe Rename & HTTP Helpers
// ---------------------------------------------------------------------------

fn file_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    Some((meta.len(), mtime))
}

fn collect_workspace_stamps(
    dme_path: &Path,
    included_files: &[PathBuf],
) -> Vec<(PathBuf, Option<(u64, SystemTime)>)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(included_files.len() + 2);
    let mut push = |p: PathBuf| {
        if seen.insert(p.clone()) {
            let st = file_stamp(&p);
            out.push((p, st));
        }
    };
    push(dme_path.to_path_buf());
    if let Some(dir) = dme_path.parent() {
        push(dir.join("dmrun.json"));
    }
    for f in included_files {
        push(f.clone());
    }
    out
}

fn workspace_stamps_stale(
    stamps: &[(PathBuf, Option<(u64, SystemTime)>)],
    extra_file: Option<&Path>,
) -> bool {
    for (path, prev) in stamps {
        if &file_stamp(path) != prev {
            return true;
        }
    }
    if let Some(ef) = extra_file {
        if ef.is_file() && !stamps.iter().any(|(p, _)| p == ef) {
            return true;
        }
    }
    false
}

fn read_cached_lines<'a>(
    path: &Path,
    cache: &'a mut HashMap<PathBuf, Vec<String>>,
) -> &'a [String] {
    if !cache.contains_key(path) {
        let lines = std::fs::read_to_string(path)
            .map(|s| s.lines().map(str::to_owned).collect())
            .unwrap_or_default();
        cache.insert(path.to_path_buf(), lines);
    }
    cache.get(path).map(Vec::as_slice).unwrap_or(&[])
}

fn normalize_single_lsp_location(
    index: &WorkspaceIndex,
    loc: &Value,
    line_cache: &mut HashMap<PathBuf, Vec<String>>,
) -> Option<Value> {
    let uri = loc.get("uri").and_then(Value::as_str)?;
    let start_line0 = loc.pointer("/range/start/line").and_then(Value::as_u64)?;
    let start_col0 = loc
        .pointer("/range/start/character")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let end_line0 = loc
        .pointer("/range/end/line")
        .and_then(Value::as_u64)
        .unwrap_or(start_line0);
    let end_col0 = loc
        .pointer("/range/end/character")
        .and_then(Value::as_u64)
        .unwrap_or(start_col0);

    let path = uri_to_path(uri);
    let (file_str, preview) = match path {
        Some(ref p) => {
            let rel = p
                .strip_prefix(&index.env_dir)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/");
            let lines = read_cached_lines(p, line_cache);
            let prev = lines
                .get(start_line0 as usize)
                .map(|l| l.trim().to_owned())
                .unwrap_or_default();
            (rel, prev)
        }
        None => (uri.to_owned(), String::new()),
    };

    Some(json!({
        "file": file_str,
        "line": start_line0 + 1,
        "column": start_col0 + 1,
        "end_line": end_line0 + 1,
        "end_column": end_col0 + 1,
        "preview": preview,
    }))
}

fn normalize_lsp_locations(
    index: &WorkspaceIndex,
    val: &Value,
    limit: usize,
    line_cache: &mut HashMap<PathBuf, Vec<String>>,
) -> Vec<Value> {
    let mut out = Vec::new();
    match val {
        Value::Array(arr) => {
            for item in arr {
                if out.len() >= limit {
                    break;
                }
                if let Some(norm) = normalize_single_lsp_location(index, item, line_cache) {
                    out.push(norm);
                }
            }
        }
        Value::Object(_) => {
            if let Some(norm) = normalize_single_lsp_location(index, val, line_cache) {
                out.push(norm);
            }
        }
        _ => {}
    }
    out
}

#[derive(Debug, Clone)]
struct PendingTextEdit {
    start_line0: usize,
    start_col0: usize,
    end_line0: usize,
    end_col0: usize,
    new_text: String,
}

fn line_col_to_byte(text: &str, line_starts: &[usize], line0: usize, col0: usize) -> Option<usize> {
    let start = *line_starts.get(line0)?;
    let line_end = line_starts
        .get(line0 + 1)
        .copied()
        .unwrap_or(text.len());
    let slice = &text[start..line_end];
    let mut char_idx = 0usize;
    for (byte_off, ch) in slice.char_indices() {
        if char_idx == col0 {
            return Some(start + byte_off);
        }
        if ch == '\n' || ch == '\r' {
            return Some(start + byte_off);
        }
        char_idx += 1;
    }
    Some(line_end)
}

fn apply_text_edits_to_file(path: &Path, edits: &[PendingTextEdit]) -> Result<()> {
    let mut text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let mut line_starts = vec![0usize];
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(idx + 1);
        }
    }

    let mut byte_edits: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());
    for ed in edits {
        let s = line_col_to_byte(&text, &line_starts, ed.start_line0, ed.start_col0)
            .ok_or_else(|| anyhow!("edit start out of range in {}", path.display()))?;
        let e = line_col_to_byte(&text, &line_starts, ed.end_line0, ed.end_col0)
            .ok_or_else(|| anyhow!("edit end out of range in {}", path.display()))?;
        if s > e {
            bail!("invalid edit range ({s}..{e}) in {}", path.display());
        }
        byte_edits.push((s, e, ed.new_text.as_str()));
    }
    // Sort descending by start byte so earlier offsets stay valid; skip exact duplicates.
    byte_edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut prev_start = usize::MAX;
    for (s, e, repl) in byte_edits {
        if e > prev_start {
            continue;
        }
        text.replace_range(s..e, repl);
        prev_start = s;
    }

    std::fs::write(path, text)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

fn resolve_input_file_for_index(index: &WorkspaceIndex, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        normalize_path(&p)
    } else {
        normalize_path(&index.env_dir.join(p))
    }
}

fn decode_chunked_body(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    loop {
        let Some((size_line, after_line)) = rest
            .split_once("\r\n")
            .or_else(|| rest.split_once('\n'))
        else {
            break;
        };
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(hex, 16) else {
            return raw.to_owned();
        };
        if len == 0 {
            break;
        }
        if after_line.len() < len {
            out.push_str(after_line);
            break;
        }
        out.push_str(&after_line[..len]);
        rest = &after_line[len..];
        rest = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
            .unwrap_or(rest);
    }
    out
}

fn http_request(
    method: &str,
    url: &str,
    token: Option<&str>,
    json_body: Option<&Value>,
    timeout: Duration,
) -> Result<(u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("only http:// URLs are supported (got '{url}')"))?;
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

    let body_bytes = match json_body {
        Some(v) => serde_json::to_vec(v)?,
        None => Vec::new(),
    };
    let mut req_buf = Vec::with_capacity(256 + body_bytes.len());
    req_buf.extend_from_slice(
        format!("{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n").as_bytes(),
    );
    if !body_bytes.is_empty() {
        req_buf.extend_from_slice(b"Content-Type: application/json\r\n");
    }
    if method != "GET" || !body_bytes.is_empty() {
        req_buf.extend_from_slice(format!("Content-Length: {}\r\n", body_bytes.len()).as_bytes());
    }
    if let Some(tok) = token {
        if !tok.trim().is_empty() {
            req_buf.extend_from_slice(format!("Authorization: Bearer {}\r\n", tok.trim()).as_bytes());
        }
    }
    req_buf.extend_from_slice(b"\r\n");
    req_buf.extend_from_slice(&body_bytes);
    stream.write_all(&req_buf)?;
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
    let is_chunked = head.lines().any(|l| {
        let low = l.to_ascii_lowercase();
        low.starts_with("transfer-encoding:") && low.contains("chunked")
    });
    let final_body = if is_chunked {
        decode_chunked_body(body)
    } else {
        body.to_owned()
    };
    Ok((status, final_body.trim().to_owned()))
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

fn is_dm_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_dm_path_byte(b: u8) -> bool {
    is_dm_ident_byte(b) || b == b'/'
}

fn byte_to_1based_char_col(line: &str, byte_idx: usize) -> u64 {
    let clamped = byte_idx.min(line.len());
    (line[..clamped].chars().count() as u64) + 1
}

/// Resolve a 1-based column for position-based MCP tools.
/// Supports explicit `symbol` lookup on the line, auto-snaps omitted columns or
/// whitespace/leading-`/` positions (e.g. `dm_symbol_search` returning col 1 on `/obj/foo/bar`)
/// to the target leaf identifier.
fn resolve_target_column(
    path: &Path,
    line1: u64,
    raw_col1: Option<u64>,
    symbol_hint: Option<&str>,
) -> Result<u64> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => {
            if let Some(sym) = symbol_hint.map(str::trim).filter(|s| !s.is_empty()) {
                bail!("cannot read '{}' to locate symbol '{sym}' on line {line1}", path.display());
            }
            return Ok(raw_col1.unwrap_or(1));
        }
    };
    let Some(line_str) = text.lines().nth(line1.saturating_sub(1) as usize) else {
        if let Some(sym) = symbol_hint.map(str::trim).filter(|s| !s.is_empty()) {
            bail!("line {line1} is out of range in '{}' while locating symbol '{sym}'", path.display());
        }
        return Ok(raw_col1.unwrap_or(1));
    };
    let bytes = line_str.as_bytes();

    // 1. Explicit `symbol` hint: find exact whole-identifier match on this line; error loudly if absent
    // rather than silently falling back to column 1 (which could target a keyword or unrelated token).
    if let Some(sym) = symbol_hint.map(str::trim).filter(|s| !s.is_empty()) {
        let needle = sym.rsplit('/').next().unwrap_or(sym);
        let mut from = 0usize;
        while let Some(rel) = line_str[from..].find(needle) {
            let start = from + rel;
            let end = start + needle.len();
            let left_ok = start == 0 || !is_dm_ident_byte(bytes[start - 1]);
            let right_ok = end >= bytes.len() || !is_dm_ident_byte(bytes[end]);
            if left_ok && right_ok {
                return Ok(byte_to_1based_char_col(line_str, start));
            }
            from = start + 1;
        }
        if let Some(idx) = line_str.find(needle) {
            return Ok(byte_to_1based_char_col(line_str, idx));
        }
        bail!(
            "symbol '{sym}' not found on line {line1} of '{}' (line text: `{}`)",
            path.display(),
            line_str.trim()
        );
    }

    let snap_from = |mut pos: usize| -> u64 {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            return raw_col1.unwrap_or(1);
        }
        // If landing on a DM path (leading `/`, or `var/...`, `proc/...`, `verb/...`), snap to its leaf identifier!
        if bytes[pos] == b'/'
            || line_str[pos..].starts_with("var/")
            || line_str[pos..].starts_with("proc/")
            || line_str[pos..].starts_with("verb/")
        {
            let mut end = pos;
            while end < bytes.len() && is_dm_path_byte(bytes[end]) {
                end += 1;
            }
            let seg = &line_str[pos..end];
            if let Some(slash_off) = seg.rfind('/') {
                let leaf_start = pos + slash_off + 1;
                if leaf_start < end && is_dm_ident_byte(bytes[leaf_start]) {
                    return byte_to_1based_char_col(line_str, leaf_start);
                }
            }
        }
        byte_to_1based_char_col(line_str, pos)
    };

    Ok(match raw_col1 {
        Some(col1) => {
            let byte_pos = line_str
                .char_indices()
                .nth(col1.saturating_sub(1) as usize)
                .map(|(i, _)| i)
                .unwrap_or(bytes.len());
            if byte_pos < bytes.len() && (bytes[byte_pos].is_ascii_whitespace() || bytes[byte_pos] == b'/') {
                snap_from(byte_pos)
            } else {
                col1
            }
        }
        None => snap_from(0),
    })
}

/// Remove inline `![alt](data:image/...;base64,...)` tags from LSP hover markdown so
/// MCP JSON responses stay concise and token-clean.
fn strip_markdown_data_uris(raw: &str) -> String {
    let mut out_lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("![") && trimmed.contains("](data:image/") {
            continue;
        }
        out_lines.push(line);
    }
    out_lines.join("\n").trim().to_owned()
}

/// Auto-coerce JSON values into valid DM literal syntax for `/admin/vv/set` and `/admin/vv/spawn`.
/// Accepts already-formatted DM literals (`"\"text\""`, `"/obj/item"`, `"'icons/a.dmi'"`, `"100"`, `"null"`, `"list(...)"`)
/// as well as plain JSON strings/numbers/booleans/null.
fn to_dm_literal(v: &Value) -> String {
    match v {
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "1".to_owned(),
        Value::Bool(false) => "0".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let t = s.trim();
            if t.eq_ignore_ascii_case("null") {
                return "null".to_owned();
            }
            if t == "TRUE" {
                return "1".to_owned();
            }
            if t == "FALSE" {
                return "0".to_owned();
            }
            if (t.len() >= 2 && t.starts_with('"') && t.ends_with('"'))
                || (t.len() >= 2 && t.starts_with('\'') && t.ends_with('\''))
            {
                return t.to_owned();
            }
            if t.parse::<f64>().is_ok() {
                return t.to_owned();
            }
            if t.starts_with('/') && !t.chars().any(char::is_whitespace) {
                return t.to_owned();
            }
            if t.starts_with("list(") || t.starts_with("rgb(") || t.starts_with("new ") {
                return t.to_owned();
            }
            let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{escaped}\"")
        }
        other => other.to_string(),
    }
}

fn coerce_spawn_vars(vars: &Value) -> Value {
    match vars {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), Value::String(to_dm_literal(v)));
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            let coerced: Vec<Value> = arr
                .iter()
                .map(|item| {
                    if let Some(obj) = item.as_object() {
                        let mut m = obj.clone();
                        if let Some(v) = m.get("value").cloned() {
                            m.insert("value".to_owned(), Value::String(to_dm_literal(&v)));
                        }
                        Value::Object(m)
                    } else if let Some(pair) = item.as_array() {
                        if pair.len() == 2 {
                            json!([pair[0], to_dm_literal(&pair[1])])
                        } else {
                            item.clone()
                        }
                    } else {
                        item.clone()
                    }
                })
                .collect();
            Value::Array(coerced)
        }
        other => other.clone(),
    }
}

fn summarize_dap_outcome(bp_results: &[Value], events: &[Value]) -> (&'static str, Vec<Value>, String) {
    let mut unverified = Vec::new();
    for resp in bp_results {
        if let Some(arr) = resp.pointer("/body/breakpoints").and_then(Value::as_array) {
            for bp in arr {
                if bp.get("verified").and_then(Value::as_bool) == Some(false) {
                    unverified.push(bp.clone());
                }
            }
        }
    }
    let mut state = "running";
    let mut output = String::new();
    for ev in events {
        match ev.get("event").and_then(Value::as_str) {
            Some("stopped") => state = "stopped",
            Some("terminated") | Some("exited") => state = "terminated",
            Some("output") => {
                if let Some(s) = ev.pointer("/body/output").and_then(Value::as_str) {
                    output.push_str(s);
                }
            }
            _ => {}
        }
    }
    (state, unverified, tail_chars(&output, 4000))
}

// ---------------------------------------------------------------------------
// MCP Prompts (`prompts/list`) & Tool Schemas (`tools/list`)
// ---------------------------------------------------------------------------

pub fn prompt_definitions() -> Value {
    json!([
        {
            "name": "dm_audit_workspace",
            "description": "Audit a DreamMaker workspace for compile errors, DMI icon_state mismatches, and startup failures.",
            "arguments": [
                { "name": "file", "description": "Optional relative file filter to focus the audit.", "required": false }
            ]
        },
        {
            "name": "dm_lint_map",
            "description": "Inspect a .dmm map (including minimap image) and run DMRun's SS13 engineering linter.",
            "arguments": [
                { "name": "path", "description": "Workspace-relative path to the .dmm map.", "required": true },
                { "name": "z", "description": "1-based Z-level (default 1).", "required": false }
            ]
        },
        {
            "name": "dm_debug_runtime",
            "description": "Reproduce a DM runtime error headlessly and inspect live stack frames and variables with DAP.",
            "arguments": [
                { "name": "symptom", "description": "Description of the runtime error or proc to trace.", "required": false }
            ]
        },
        {
            "name": "dm_profile_live_server",
            "description": "Capture a live CPU profile and lag-spike incident report from a running DMRun server.",
            "arguments": [
                { "name": "url", "description": "Base URL of running DMRun server (default http://127.0.0.1:8380).", "required": false }
            ]
        }
    ])
}

pub fn tool_definitions() -> Value {
    let ro = || json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false });
    let write_local = || json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false });
    let runtime_local = || json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true });

    Value::Array(vec![
        json!({
            "name": "dm_workspace_info",
            "description": "Discover the active DreamMaker (.dme) project, preprocessor defines (including auto-detected SS13 CBT), and index statistics. Automatically re-indexes when tracked files change on disk.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "description": "Workspace directory or .dme file path (defaults to cwd)." },
                    "dme": { "type": "string", "description": "Explicit .dme file path." },
                    "defines": { "type": "array", "items": { "type": "string" }, "description": "Extra preprocessor defines like ['CBT', 'UNIT_TESTS=1']." },
                    "include_unit_tests": { "type": "boolean", "default": false, "description": "Include discovered /datum/unit_test/* suites in the workspace (paginated by unit_test_limit)." },
                    "unit_test_filter": { "type": "string", "description": "Optional case-insensitive substring filter for discovered unit tests (matches name, type_path, file, or group)." },
                    "unit_test_limit": { "type": "integer", "default": 50, "description": "Maximum unit tests to return when include_unit_tests=true (1..500, default 50)." },
                    "refresh": { "type": "boolean", "description": "Force re-parsing the .dme workspace from disk." }
                }
            }
        }),
        json!({
            "name": "dm_diagnostics",
            "description": "Get DM compile/parse errors, warnings, and DMI icon_state cross-validation issues across the workspace or a specific file (auto-refreshes when files change on disk).",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "description": "Workspace directory or .dme path (defaults to cwd)." },
                    "dme": { "type": "string", "description": "Optional explicit .dme path." },
                    "defines": { "type": "array", "items": { "type": "string" }, "description": "Optional preprocessor defines (e.g. ['CBT', 'UNIT_TESTS']); omits preserve active cached defines." },
                    "file": { "type": "string", "description": "Optional substring filter on relative file path." },
                    "source": { "type": "string", "enum": ["all", "dmrun-lang", "dmrun-check", "dmrun-dmi"], "default": "all", "description": "Filter by diagnostic source: compiler ('dmrun-lang'), static semantic/DreamChecker ('dmrun-check'), or DMI check ('dmrun-dmi')." },
                    "severity": { "type": "string", "enum": ["all", "error", "warning", "info"], "default": "all" },
                    "include_dmi_validation": { "type": "boolean", "default": true },
                    "include_semantic_checks": { "type": "boolean", "default": true, "description": "Run static proc-body & DreamChecker contract checks (undefined procs/typed members, arg counts, SIGNAL_HANDLER sleep, SHOULD_CALL_PARENT)." },
                    "refresh": { "type": "boolean", "default": false },
                    "limit": { "type": "integer", "default": 100 }
                }
            }
        }),
        json!({
            "name": "dm_type_info",
            "description": "Inspect a DreamMaker type path (e.g. '/obj/machinery/door/airlock'): parent chain, direct subtypes, declared/inherited vars with defaults, procs/verbs (including same-type modular overrides) with signatures & source locations, resolved DMI icon/icon_state, and optional subtree proc_overrides lookup.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "required": ["type_path"],
                "properties": {
                    "type_path": { "type": "string", "description": "DM type path, e.g. '/mob/living/carbon/human'." },
                    "include_inherited": { "type": "boolean", "default": false, "description": "Include inherited vars and procs from parent types." },
                    "exclude_builtins": { "type": "boolean", "description": "Exclude built-in /datum & /atom stubs when inspecting user types (defaults to true when include_inherited=true)." },
                    "filter": { "type": "string", "description": "Optional case-insensitive substring filter on var/proc/subtype names." },
                    "file_prefix": { "type": "string", "description": "Optional file path filter (e.g. 'modular_skyrat/') to inspect only vars/procs defined or overridden under that path." },
                    "proc_overrides": { "type": "string", "description": "Optional proc name (e.g. 'Initialize', 'attackby') to list all descendant types overriding it." },
                    "limit": { "type": "integer", "default": 100 },
                    "defines": { "type": "array", "items": { "type": "string" } },
                    "refresh": { "type": "boolean", "default": false },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_symbol_search",
            "description": "Search DreamMaker types, procs/verbs, vars, and #define macros across the entire indexed workspace (ranked exact -> prefix -> boundary -> substring) with kind, type_prefix, and file_prefix filters.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Case-insensitive query (exact and prefix matches rank first)." },
                    "kind": { "type": "string", "enum": ["all", "type", "proc", "var", "macro"], "default": "all" },
                    "type_prefix": { "type": "string", "description": "Optional DM type subtree prefix filter (e.g. '/obj/machinery')." },
                    "file_prefix": { "type": "string", "description": "Optional relative file prefix/substring filter (e.g. 'modular_skyrat/')." },
                    "limit": { "type": "integer", "default": 60 },
                    "defines": { "type": "array", "items": { "type": "string" } },
                    "refresh": { "type": "boolean", "default": false },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_inspect_position",
            "description": "Inspect the symbol at a 1-based (file, line) position (specify 'symbol' name or 1-based 'column'; leading whitespace or '/' auto-snaps to the leaf symbol): returns hover docs, 1-based definitions/type_definition/implementations with source previews, and DMRun Rust engine source peek if built-in.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "required": ["file", "line"],
                "properties": {
                    "file": { "type": "string", "description": "File path (workspace-relative or absolute)." },
                    "line": { "type": "integer", "description": "1-based line number." },
                    "column": { "type": "integer", "description": "Optional 1-based column number (omit or pass 'symbol' to auto-locate on the line)." },
                    "symbol": { "type": "string", "description": "Optional identifier name on 'line' to locate automatically without counting columns." },
                    "limit": { "type": "integer", "default": 30, "description": "Maximum number of implementations/overrides to return (1..200)." },
                    "defines": { "type": "array", "items": { "type": "string" } },
                    "refresh": { "type": "boolean", "default": false },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_references",
            "description": "Find type-scoped references across the workspace (tracking multiline strings & nested interpolations accurately) to the symbol at a 1-based (file, line) position, with optional type_prefix, file_prefix, and calls_only filters.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "required": ["file", "line"],
                "properties": {
                    "file": { "type": "string" },
                    "line": { "type": "integer" },
                    "column": { "type": "integer", "description": "Optional 1-based column number (omit or pass 'symbol' to auto-locate)." },
                    "symbol": { "type": "string", "description": "Optional identifier name on 'line' to locate automatically." },
                    "include_declaration": { "type": "boolean", "default": true },
                    "type_prefix": { "type": "string", "description": "Optional DM type subtree prefix to further narrow member references (e.g. '/obj/machinery/power')." },
                    "file_prefix": { "type": "string", "description": "Optional relative file prefix/substring filter." },
                    "calls_only": { "type": "boolean", "default": false, "description": "For procs: return call sites & PROC_REF/TYPE_PROC_REF references only." },
                    "limit": { "type": "integer", "default": 100 },
                    "defines": { "type": "array", "items": { "type": "string" } },
                    "refresh": { "type": "boolean", "default": false },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_rename",
            "description": "Type-scoped semantic rename of a DreamMaker proc, var, local, macro, or type leaf across the workspace (skipping comments, multiline strings, unrelated types, and shadowing locals). Defaults to dry_run=true to preview affected files and lines; pass dry_run=false to apply atomically.",
            "annotations": write_local(),
            "inputSchema": {
                "type": "object",
                "required": ["file", "line", "new_name"],
                "properties": {
                    "file": { "type": "string", "description": "Workspace-relative or absolute .dm file path." },
                    "line": { "type": "integer", "description": "1-based line number of the symbol." },
                    "column": { "type": "integer", "description": "Optional 1-based column number (omit or pass 'symbol' to auto-locate)." },
                    "symbol": { "type": "string", "description": "Optional identifier name on 'line' to locate automatically." },
                    "new_name": { "type": "string", "description": "New valid DM identifier." },
                    "type_prefix": { "type": "string", "description": "Optional DM type subtree filter to restrict rename scope." },
                    "file_prefix": { "type": "string", "description": "Optional file path prefix filter to restrict rename scope." },
                    "dry_run": { "type": "boolean", "default": true, "description": "Preview edits without modifying files (default true)." },
                    "defines": { "type": "array", "items": { "type": "string" } },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_signal_graph",
            "description": "SS13 architecture navigator: (1) action='signal' splits a COMSIG_* signal into SEND_SIGNAL emitters (with args), RegisterSignal/connect_loc listeners (with resolved handler signatures), and UnregisterSignal calls; (2) action='type' maps AddComponent/AddElement attachments and validates named kwargs against Initialize/Attach; (3) action='tgui' maps DM ui_interact/ui_data/ui_act bidirectionally to tgui/packages/tgui/interfaces/*.tsx and cross-checks act() names; (4) action='call_graph' returns an incoming+outgoing proc/signal/component call graph around a proc at file:line.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["signal", "type", "tgui", "call_graph"], "default": "signal" },
                    "signal": { "type": "string", "description": "For action='signal': COMSIG_* macro name (e.g. 'COMSIG_ATOM_EXAMINE')." },
                    "type_path": { "type": "string", "description": "For action='type' or 'tgui': DM type path (e.g. '/datum/component/radioactive_emitter', '/obj/machinery/power/apc')." },
                    "interface": { "type": "string", "description": "For action='tgui': TGUI interface name (e.g. 'Apc')." },
                    "file": { "type": "string", "description": "For action='call_graph': DM source file path (optional when type_path + proc_name are passed)." },
                    "line": { "type": "integer", "description": "For action='call_graph': 1-based line number (optional when type_path + proc_name are passed)." },
                    "column": { "type": "integer", "default": 1, "description": "For action='call_graph': 1-based column (defaults to 1, resolving enclosing proc automatically)." },
                    "symbol": { "type": "string", "description": "For action='call_graph': optional callee/proc identifier on 'line' to target without counting columns." },
                    "proc_name": { "type": "string", "description": "For action='call_graph': direct proc name on 'type_path' (e.g. 'close') without needing file:line." },
                    "depth": { "type": "integer", "default": 1, "description": "For action='call_graph': traversal depth (1..3)." },
                    "file_prefix": { "type": "string", "description": "Optional file filter." },
                    "limit": { "type": "integer", "default": 60 },
                    "defines": { "type": "array", "items": { "type": "string" } },
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_engine_source",
            "description": "Look up DMRun's actual Rust engine source implementation for any DM built-in proc, type method, built-in var, built-in type, or rust_g function.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "kind": { "type": "string", "enum": ["proc", "method", "var", "type", "rustg"], "default": "proc" },
                    "name": { "type": "string", "description": "Built-in proc/method/var/type/rust_g name (e.g. 'animate', 'Blend', 'overlays', '/icon', 'hash_string')." },
                    "owner_type": { "type": "string", "description": "Optional DM owner type path for methods (e.g. '/icon', '/world')." },
                    "max_lines": { "type": "integer", "default": 45, "description": "Maximum Rust source lines to return in snippet (5..150)." },
                    "engine_source_path": { "type": "string", "description": "Optional path to local dmrun source checkout." }
                }
            }
        }),
        json!({
            "name": "dm_dmm_lint",
            "description": "Run DMRun's SS13 engineering map linter on a .dmm map: cross-checks prefab types & vars against .dme, stack integrity, hull/atmos breaches, APC coverage, and pipe/cable connectivity.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative path to the .dmm map." },
                    "z": { "type": "integer", "default": 1 },
                    "dme": { "type": "string", "description": "Optional workspace-relative .dme path for type/var cross-checking (also honors requires_power=0 and initial_gas_mix)." },
                    "severity": { "type": "string", "enum": ["all", "error", "warning", "info"], "default": "all", "description": "Optional severity filter." },
                    "codes": { "type": "array", "items": { "type": "string" }, "description": "Optional allowlist of lint codes (e.g. ['unknown_type', 'invalid_dir', 'area_missing_apc'])." },
                    "exclude_codes": { "type": "array", "items": { "type": "string" }, "description": "Optional denylist of lint codes (e.g. ['redundant_default_var'])." },
                    "max_issues": { "type": "integer", "default": 200 },
                    "workspace": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_dmm_inspect",
            "description": "Inspect .dmm maps safely without reading raw map text: list maps/stations, get dimensions & crisp minimap PNG (auto-upscaled on small maps), inspect exact (x, y, z) tile prefab stacks, search prefabs across a map (pass unique_only=true to group/count distinct prefabs or areas), or find all workspace .dmm placements of a DM type path (action='placements').",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "stations", "summary", "tile", "search", "placements"], "default": "summary" },
                    "path": { "type": "string", "description": "Workspace-relative .dmm path (required for summary, tile, search)." },
                    "type_path": { "type": "string", "description": "For action='placements': DM type path to locate across all workspace .dmm maps (e.g. '/obj/machinery/power/apc')." },
                    "include_subtypes": { "type": "boolean", "default": true, "description": "For action='placements': include subtype placements." },
                    "group_by_map": { "type": "boolean", "default": false, "description": "For action='placements': return per-map counts and sample coordinates instead of listing individual tiles." },
                    "x": { "type": "integer", "description": "1-based X coordinate (for action='tile')." },
                    "y": { "type": "integer", "description": "1-based Y coordinate (for action='tile')." },
                    "z": { "type": "integer", "default": 1 },
                    "include_image": { "type": "boolean", "default": true, "description": "Attach color-coded minimap PNG as a visual image block for action='summary'." },
                    "scale": { "type": "integer", "description": "Optional nearest-neighbor upscale multiplier for action='summary' minimap (auto-upscaled on small maps)." },
                    "unique_only": { "type": "boolean", "default": false, "description": "For action='search': group matches by distinct prefab path with tile counts instead of listing every tile." },
                    "query": { "type": "string", "description": "Search query (for action='list' or 'search')." },
                    "limit": { "type": "integer", "default": 50, "description": "Maximum results to return (default 50 for placements, 100 for search, 200 for list)." },
                    "workspace": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_dmm_patch",
            "description": "Losslessly read, create, or atomically edit .dmm/TGM maps using DMRun Atelier's validated editor (prevents key/dictionary corruption). Call action='read_region' first to get sha256, then action='save' with validated edits.",
            "annotations": write_local(),
            "inputSchema": {
                "type": "object",
                "required": ["action", "path"],
                "properties": {
                    "action": { "type": "string", "enum": ["read_region", "save", "create"] },
                    "path": { "type": "string", "description": "Workspace-relative .dmm path." },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "z": { "type": "integer", "default": 1, "description": "1-based Z-level (for read_region; mapped to z_levels for create)." },
                    "z_levels": { "type": "integer", "default": 1, "description": "Number of Z-levels (1..16) for action='create'." },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "turf": { "type": "string", "description": "Default turf path for action='create'." },
                    "area": { "type": "string", "description": "Default area path for action='create'." },
                    "tgm": { "type": "boolean", "description": "Write TGM format (default true) for action='create'." },
                    "overwrite": { "type": "boolean", "description": "Overwrite existing map for action='create'." },
                    "sha256": { "type": "string", "description": "Map sha256 from read_region (required for action='save')." },
                    "edits": {
                        "type": "array",
                        "description": "Array of tile edit objects ({x, y, z, turf?, area?, objects?: [{path?, dir?, source_index?}], stack?: [{path, kind?, vars?: [[key, value]]}], key?}) for action='save'. Use `stack` when setting custom vars on placed objects."
                    },
                    "prune_unused_keys": { "type": "boolean" },
                    "workspace": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_dmi_inspect",
            "description": "List .dmi sprite sheets, inspect exact DMI metadata (dimensions, states, dirs, frames, delays, rewind, movement), render a crisp PNG image of a sprite state or whole sheet (action='render'), or create a blank valid .dmi file.",
            "annotations": write_local(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "inspect", "render", "create"], "default": "inspect" },
                    "path": { "type": "string", "description": "Workspace-relative .dmi path (for inspect/render/create)." },
                    "state": { "type": "string", "description": "Optional icon_state name to extract for action='render' (omit to render full sheet)." },
                    "dir": { "type": "integer", "default": 2, "description": "BYOND direction bitmask for action='render' (1=N, 2=S, 4=E, 8=W, 5=NE, 6=SE, 9=NW, 10=SW)." },
                    "frame": { "type": "integer", "default": 0, "description": "0-based frame index for action='render'." },
                    "scale": { "type": "integer", "description": "Nearest-neighbor pixel upscale factor (1..16; defaults to 4 for single state, 1 for sheet)." },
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
        }),
        json!({
            "name": "dm_gags_inspect",
            "description": "List, inspect, or visually render (action='render' -> PNG image block + layer trace) GAGS sprite coloring configs. Accepts either a workspace-relative JSON 'path' OR a DM 'type_path' (e.g. '/datum/greyscale_config/beret_badge' or '/obj/item/clothing/head/beret') with inherited icon_file and reference-layer compositing.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "inspect", "render"], "default": "list" },
                    "path": { "type": "string", "description": "Workspace-relative GAGS JSON path (for inspect/render)." },
                    "type_path": { "type": "string", "description": "Optional DM type path (either /datum/greyscale_config/... or an item type with greyscale_config / greyscale_config_worn) to auto-resolve JSON, inherited icon_file, and default colors." },
                    "slot": { "type": "string", "description": "Optional GAGS config slot when resolving an item type_path (e.g. 'default', 'worn', 'inhand_left', 'inhand_right', 'belt', 'worn_digi', 'worn_muzzled'; auto-falls back across standard slots if omitted)." },
                    "icon_state": { "type": "string", "description": "Optional icon_state to render (for action='render')." },
                    "icon_path": { "type": "string", "description": "Optional explicit .dmi icon path override (for action='render')." },
                    "colors": { "type": "array", "items": { "type": "string" }, "description": "Hex palette colors for action='render', e.g. ['#cc2222', '#222222']." },
                    "dir": { "type": "integer", "default": 2 },
                    "frame": { "type": "integer", "default": 0 },
                    "scale": { "type": "integer", "default": 4 },
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "default": 200 },
                    "workspace": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dm_run_headless",
            "description": "Compile and boot a DM world headlessly with `dmrun run --headless --ticks N` to verify initialization, run ticks, and capture deduplicated runtime errors or stdout/stderr. Defaults to strict lenient=false.",
            "annotations": runtime_local(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string" },
                    "dme": { "type": "string" },
                    "ticks": { "type": "integer", "default": 20 },
                    "lenient": { "type": "boolean", "default": false, "description": "When false (default), missing procs fail loudly instead of returning null." },
                    "defines": { "type": "array", "items": { "type": "string" } },
                    "timeout_secs": { "type": "integer", "default": 30 },
                    "extra_args": { "type": "array", "items": { "type": "string" } }
                }
            }
        }),
        json!({
            "name": "dm_hot_reload",
            "description": "Trigger live hot-reload (`POST /admin/reload`) on a running DMRun server and return recompiled procs, reloaded assets, errors, warnings, and needs_reboot items.",
            "annotations": runtime_local(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "default": "http://127.0.0.1:8380", "description": "Running DMRun server base URL." },
                    "token": { "type": "string", "description": "Optional admin bearer token (defaults to DMRUN_ADMIN_TOKEN env var)." },
                    "path": { "type": "string", "description": "Optional game-relative file path for targeted reload." }
                }
            }
        }),
        json!({
            "name": "dm_live_world",
            "description": "Live game-engine runtime bridge to a running DMRun server (/admin/*): inspect live world/clients/areas, pause/resume/step ticks, View-Variables (vv_tile, vv_obj, vv_set, vv_spawn, vv_delete), live tile patch/capture, save/restore checkpoints, profile real CPU hotspots (profile_start/status/stop), and inspect flight-recorder lag incidents.",
            "annotations": runtime_local(),
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "status", "clients", "areas", "hot_reload_status",
                            "pause", "resume", "step",
                            "vv_tile", "vv_obj", "vv_set", "vv_spawn", "vv_delete",
                            "patch_tiles", "capture_tiles", "map_control",
                            "snapshot_save", "snapshot_restore",
                            "profile_start", "profile_status", "profile_stop",
                            "incidents", "incident_detail", "incident_capture",
                            "reboot"
                        ]
                    },
                    "url": { "type": "string", "default": "http://127.0.0.1:8380" },
                    "token": { "type": "string", "description": "Optional admin bearer token (falls back to DMRUN_ADMIN_TOKEN)." },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "z": { "type": "integer", "default": 1 },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "id": { "description": "Numeric entity ID (vv_obj/vv_set/vv_delete) or string incident ID (incident_detail)." },
                    "key": { "type": "string", "description": "Variable name for vv_set." },
                    "value": { "description": "Variable value for vv_set (JSON strings/numbers/booleans/null auto-coerce to DM literals, or pass DM literals like '/obj/item', \"'icons/objs.dmi'\", 'list(...)')." },
                    "path": { "type": "string", "description": "DM type path for vv_spawn (e.g. '/obj/item/crowbar')." },
                    "vars": { "description": "Optional initial vars object/pairs for vv_spawn (plain JSON strings/numbers auto-coerce to DM literals, e.g. {\"name\": \"Crate\", \"anchored\": 1})." },
                    "skip_new": { "type": "boolean" },
                    "ticks": { "type": "integer", "default": 1, "description": "Ticks to step for action='step'." },
                    "wait": { "type": "boolean", "description": "For action='step': wait until step_budget reaches 0 before returning post-step tick_count (defaults to true when ticks <= 100)." },
                    "edits": {
                        "type": "array",
                        "description": "Live tile patch entries for action='patch_tiles': each item MUST be {x, y, z, stack: [{kind: 'obj'|'mob'|'turf'|'area', path: '/...', vars?: [[k, v]]}]} (exact format returned by capture_tiles)."
                    },
                    "strip_runtime_noise": { "type": "boolean", "default": true },
                    "name": { "type": "string", "description": "Checkpoint name for snapshot_save/snapshot_restore." },
                    "control_action": { "type": "string", "description": "Sub-action for map_control (e.g. teleport, ghost, possess)." },
                    "ckey": { "type": "string" },
                    "type_path": { "type": "string" },
                    "mob_id": { "type": "integer" },
                    "relative_z": { "type": "boolean" },
                    "resume": { "type": "boolean" },
                    "max_ticks": { "type": "integer", "description": "Profiler cap in ticks for profile_start." },
                    "max_seconds": { "type": "number", "description": "Profiler cap in seconds for profile_start." },
                    "format": { "type": "string", "enum": ["json", "folded", "chrome"], "default": "json", "description": "Export format for profile_stop." }
                }
            }
        }),
        json!({
            "name": "dm_inspect_artifact",
            "description": "Inspect a DMRun `.dmreplay` replay archive or `.dmsnap` world snapshot as structured JSON.",
            "annotations": ro(),
            "inputSchema": {
                "type": "object",
                "required": ["kind", "path"],
                "properties": {
                    "kind": { "type": "string", "enum": ["replay", "snapshot"] },
                    "path": { "type": "string", "description": "Path to .dmreplay or .dmsnap file." }
                }
            }
        }),
        json!({
            "name": "dm_debug_session",
            "description": "Real synchronous interactive DM VM debugger backed by `dmrun-dap` + VM `DMRUN_DAP_ADDR`: pauses the VM on exact source line breakpoints, function breakpoints, conditional breakpoints, hit counts, or stop_on_entry; supports true next/in/out stepping, full multi-frame call stacks, recursively expandable live variables (locals, src, objects, lists, live globals via variables_reference), and live DM expression evaluation (with automatic macro expansion) in any paused frame.",
            "annotations": runtime_local(),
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
                    "defines": { "type": "array", "items": { "type": "string" } },
                    "headless": { "type": "boolean", "default": true },
                    "lenient": { "type": "boolean", "default": false },
                    "stop_on_entry": { "type": "boolean", "default": false },
                    "ticks": { "type": "integer" },
                    "http_port": { "type": "integer" },
                    "file": { "type": "string", "description": "File path for set_breakpoints." },
                    "lines": { "type": "array", "description": "Line numbers or breakpoint objects ({line, condition?, hitCondition?, logMessage?}) for set_breakpoints." },
                    "names": { "type": "array", "items": { "type": "string" }, "description": "Proc names for set_function_breakpoints." },
                    "breakpoints": { "type": "array", "description": "Initial [{file, lines}] for start." },
                    "function_breakpoints": { "type": "array", "items": { "type": "string" }, "description": "Initial function breakpoints for start." },
                    "mode": { "type": "string", "enum": ["next", "in", "out"], "default": "next" },
                    "frame_id": { "type": "integer", "default": 1 },
                    "variables_reference": { "type": "integer", "description": "Expand a nested object/list variablesReference returned by variables or evaluate." },
                    "expression": { "type": "string", "description": "DM expression (macros auto-expanded) to evaluate live in frame_id when action='evaluate'." },
                    "wait_ms": { "type": "integer", "default": 5000 }
                }
            }
        }),
    ])
}

fn normalize_dap_breakpoint_spec(v: &Value) -> Option<Value> {
    if let Some(l) = v.as_u64() {
        return Some(json!({ "line": l }));
    }
    let obj = v.as_object()?;
    let mut out = obj.clone();
    if !out.contains_key("hitCondition") {
        if let Some(hc) = out.remove("hit_condition") {
            out.insert("hitCondition".to_owned(), hc);
        }
    }
    if !out.contains_key("logMessage") {
        if let Some(lm) = out.remove("log_message") {
            out.insert("logMessage".to_owned(), lm);
        }
    }
    Some(Value::Object(out))
}

fn l_utf16_prefix(text: &str, line0: usize, byte_idx: usize) -> u32 {
    text.lines()
        .nth(line0)
        .map(|l| l[..byte_idx.min(l.len())].encode_utf16().count() as u32)
        .unwrap_or(0)
}
