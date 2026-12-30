//! Debug Adapter Protocol (DAP) server (`dmrun-dap`) over `Content-Length` stdio framing.
//!
//! Orchestrates `dmrun run <world.dme>` using `dmrun-lang` source-to-proc mapping,
//! `DMRUN_TRACE` / `DMRUN_TRACE_FILE` breakpoint tracing, and `DMRUN_EVAL_FILE`
//! live expression evaluation.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};

use crate::rpc::{read_message, write_message};
use crate::workspace::{format_constant, normalize_path, parse_define_arg, WorkspaceIndex};

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

struct DapWriter<W: Write + Send + 'static> {
    writer: W,
    seq: u64,
}

impl<W: Write + Send + 'static> DapWriter<W> {
    fn new(writer: W) -> Self {
        Self { writer, seq: 0 }
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn send_response(
        &mut self,
        request_seq: u64,
        command: &str,
        success: bool,
        message: Option<&str>,
        body: Option<Value>,
    ) -> Result<()> {
        let seq = self.next_seq();
        let mut payload = json!({
            "seq": seq,
            "type": "response",
            "request_seq": request_seq,
            "success": success,
            "command": command,
        });
        if let Some(msg) = message {
            payload["message"] = Value::String(msg.to_owned());
        }
        if let Some(b) = body {
            payload["body"] = b;
        }
        write_message(&mut self.writer, &payload)?;
        Ok(())
    }

    fn send_event(&mut self, event: &str, body: Option<Value>) -> Result<()> {
        let seq = self.next_seq();
        let mut payload = json!({
            "seq": seq,
            "type": "event",
            "event": event,
        });
        if let Some(b) = body {
            payload["body"] = b;
        }
        write_message(&mut self.writer, &payload)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct BoundBreakpoint {
    id: u64,
    source_path: PathBuf,
    line: u32,
    trace_pattern: String,
    qualified_name: String,
    hits: u64,
    condition: Option<String>,
    hit_condition: Option<String>,
    log_message: Option<String>,
}

#[derive(Debug, Clone)]
struct TraceFrame {
    name: String,
    source_path: Option<PathBuf>,
    line: u32,
    column: u32,
    src_val: String,
    usr_val: String,
    args: Vec<(String, String)>,
    depth: u32,
    last_return: Option<String>,
}

#[derive(Debug, Clone)]
struct LaunchConfig {
    dme_path: PathBuf,
    dmrun_bin: PathBuf,
    defines: Vec<String>,
    lenient: bool,
    headless: bool,
    fast: bool,
    ticks: Option<u64>,
    http_port: Option<u16>,
    stop_on_entry: bool,
    extra_trace: Vec<String>,
    jit: Option<bool>,
    jit_threshold: Option<u32>,
    extra_args: Vec<String>,
    extra_env: BTreeMap<String, String>,
}

struct SharedDebugState {
    breakpoints: Vec<BoundBreakpoint>,
    function_breakpoints: Vec<String>,
    live_stack: Vec<TraceFrame>,
    stopped_frames: Option<Vec<TraceFrame>>,
    last_runtime_error: Option<String>,
    eval_results: VecDeque<(String, String)>,
    child_exited: Option<i32>,
    session_dir: Option<PathBuf>,
    trace_file: Option<PathBuf>,
    eval_file: Option<PathBuf>,
    index: Option<Arc<WorkspaceIndex>>,
}

impl SharedDebugState {
    fn new() -> Self {
        Self {
            breakpoints: Vec::new(),
            function_breakpoints: Vec::new(),
            live_stack: Vec::new(),
            stopped_frames: None,
            last_runtime_error: None,
            eval_results: VecDeque::new(),
            child_exited: None,
            session_dir: None,
            trace_file: None,
            eval_file: None,
            index: None,
        }
    }

    fn active_trace_patterns(&self, extra: &[String]) -> Vec<String> {
        let mut set = BTreeSet::new();
        for bp in &self.breakpoints {
            set.insert(bp.trace_pattern.clone());
        }
        for fp in &self.function_breakpoints {
            set.insert(fp.clone());
        }
        for pat in extra {
            if !pat.trim().is_empty() {
                set.insert(pat.trim().to_owned());
            }
        }
        set.into_iter().collect()
    }

    fn sync_trace_file(&self, extra: &[String]) {
        if let Some(path) = &self.trace_file {
            let patterns = self.active_trace_patterns(extra);
            let _ = fs::write(path, patterns.join("\n"));
        }
    }
}

struct LiveBridgeInner {
    writer: Option<TcpStream>,
    attached: bool,
    paused: bool,
    closed: bool,
    next_seq: u64,
    responses: HashMap<u64, Value>,
}

/// Synchronous loopback TCP controller connected to `dmrun`'s live VM debugger (`DMRUN_DAP_ADDR`).
#[derive(Clone)]
struct LiveDebugBridge {
    addr: String,
    inner: Arc<(Mutex<LiveBridgeInner>, Condvar)>,
}

impl LiveDebugBridge {
    fn start<W: Write + Send + 'static>(
        state: Arc<Mutex<SharedDebugState>>,
        out: Arc<Mutex<DapWriter<W>>>,
        stop_on_entry: bool,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?.to_string();
        let inner = Arc::new((
            Mutex::new(LiveBridgeInner {
                writer: None,
                attached: false,
                paused: false,
                closed: false,
                next_seq: 1,
                responses: HashMap::new(),
            }),
            Condvar::new(),
        ));
        let bg_inner = Arc::clone(&inner);
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                let (lock, cv) = &*bg_inner;
                lock.lock().unwrap().closed = true;
                cv.notify_all();
                return;
            };
            let _ = stream.set_nodelay(true);
            let Ok(reader_stream) = stream.try_clone() else {
                return;
            };
            {
                let (lock, cv) = &*bg_inner;
                let mut guard = lock.lock().unwrap();
                guard.writer = Some(stream);
                guard.attached = true;
                cv.notify_all();
            }

            // Immediately push all configured source/function breakpoints and release `start`
            // BEFORE `/world/New()` runs!
            let bridge_handle = LiveDebugBridge {
                addr: String::new(),
                inner: Arc::clone(&bg_inner),
            };
            let (bps_by_file, fn_bps) = {
                let st = state.lock().unwrap();
                let mut by_file: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
                for bp in &st.breakpoints {
                    let mut obj = json!({ "id": bp.id, "line": bp.line });
                    if let Some(ref c) = bp.condition {
                        let expanded = st
                            .index
                            .as_ref()
                            .map(|idx| idx.expand_expression_macros(c))
                            .unwrap_or_else(|| c.clone());
                        obj["condition"] = json!(expanded);
                    }
                    if let Some(ref hc) = bp.hit_condition {
                        obj["hitCondition"] = json!(hc);
                    }
                    if let Some(ref lm) = bp.log_message {
                        let expanded = st
                            .index
                            .as_ref()
                            .map(|idx| expand_logpoint_macros(idx, lm))
                            .unwrap_or_else(|| lm.clone());
                        obj["logMessage"] = json!(expanded);
                    }
                    by_file.entry(bp.source_path.clone()).or_default().push(obj);
                }
                (by_file, st.function_breakpoints.clone())
            };
            for (file, bps) in bps_by_file {
                let _ = bridge_handle.send_raw(json!({
                    "cmd": "set_breakpoints",
                    "file": file.display().to_string(),
                    "breakpoints": bps,
                }));
            }
            if !fn_bps.is_empty() {
                let _ = bridge_handle.send_raw(json!({
                    "cmd": "set_function_breakpoints",
                    "names": fn_bps,
                }));
            }
            let _ = bridge_handle.send_raw(json!({
                "cmd": "start",
                "stop_on_entry": stop_on_entry,
            }));

            let mut br = BufReader::new(reader_stream);
            let mut line = String::new();
            loop {
                line.clear();
                match br.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        if let Some(seq) = msg.get("seq").and_then(Value::as_u64) {
                            if msg.get("resp").is_some() {
                                let (lock, cv) = &*bg_inner;
                                lock.lock().unwrap().responses.insert(seq, msg);
                                cv.notify_all();
                                continue;
                            }
                        }
                        if let Some(ev) = msg.get("event").and_then(Value::as_str) {
                            match ev {
                                "stopped" => {
                                    {
                                        let (lock, _) = &*bg_inner;
                                        lock.lock().unwrap().paused = true;
                                    }
                                    let reason = msg
                                        .get("reason")
                                        .and_then(Value::as_str)
                                        .unwrap_or("breakpoint");
                                    let mut body = json!({
                                        "reason": reason,
                                        "threadId": 1,
                                        "allThreadsStopped": true,
                                    });
                                    if let Some(ids) = msg.get("hit_breakpoint_ids").cloned() {
                                        body["hitBreakpointIds"] = ids;
                                    }
                                    let _ = out.lock().unwrap().send_event("stopped", Some(body));
                                }
                                "logpoint" => {
                                    if let Some(m) = msg.get("message").and_then(Value::as_str) {
                                        let _ = out.lock().unwrap().send_event(
                                            "output",
                                            Some(json!({
                                                "category": "console",
                                                "output": format!("[logpoint] {m}\n")
                                            })),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            let (lock, cv) = &*bg_inner;
            let mut guard = lock.lock().unwrap();
            guard.closed = true;
            guard.paused = false;
            guard.writer = None;
            cv.notify_all();
        });

        Ok(Self { addr, inner })
    }

    fn is_attached(&self) -> bool {
        let (lock, _) = &*self.inner;
        let g = lock.lock().unwrap();
        g.attached && !g.closed && g.writer.is_some()
    }

    fn is_paused(&self) -> bool {
        let (lock, _) = &*self.inner;
        let g = lock.lock().unwrap();
        g.attached && g.paused && !g.closed && g.writer.is_some()
    }

    fn set_paused(&self, paused: bool) {
        let (lock, _) = &*self.inner;
        lock.lock().unwrap().paused = paused;
    }

    fn send_raw(&self, mut payload: Value) -> Option<u64> {
        let (lock, _) = &*self.inner;
        let mut g = lock.lock().unwrap();
        let seq = g.next_seq;
        g.next_seq += 1;
        payload["seq"] = json!(seq);
        let stream = g.writer.as_mut()?;
        let line = serde_json::to_string(&payload).ok()?;
        stream.write_all(line.as_bytes()).ok()?;
        stream.write_all(b"\n").ok()?;
        stream.flush().ok()?;
        Some(seq)
    }

    fn request(&self, payload: Value, timeout: Duration) -> Option<Value> {
        let seq = self.send_raw(payload)?;
        let (lock, cv) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut g = lock.lock().unwrap();
        loop {
            if let Some(resp) = g.responses.remove(&seq) {
                return Some(resp);
            }
            if g.closed {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (ng, _) = cv.wait_timeout(g, deadline - now).unwrap();
            g = ng;
        }
    }

    fn close(&self) {
        let _ = self.send_raw(json!({ "cmd": "terminate" }));
        let (lock, cv) = &*self.inner;
        let mut g = lock.lock().unwrap();
        g.closed = true;
        g.writer = None;
        cv.notify_all();
    }
}

pub struct DapServer<W: Write + Send + 'static> {
    out: Arc<Mutex<DapWriter<W>>>,
    state: Arc<Mutex<SharedDebugState>>,
    eval_cv: Arc<Condvar>,
    next_bp_id: u64,
    launch_config: Option<LaunchConfig>,
    live_bridge: Option<LiveDebugBridge>,
    child: Option<Child>,
    started: bool,
}

impl<W: Write + Send + 'static> DapServer<W> {
    pub fn new(writer: W) -> Self {
        Self {
            out: Arc::new(Mutex::new(DapWriter::new(writer))),
            state: Arc::new(Mutex::new(SharedDebugState::new())),
            eval_cv: Arc::new(Condvar::new()),
            next_bp_id: 1,
            launch_config: None,
            live_bridge: None,
            child: None,
            started: false,
        }
    }

    pub fn run<R: BufRead>(&mut self, reader: &mut R) -> Result<()> {
        while let Some(msg) = read_message(reader)? {
            if msg.get("type").and_then(Value::as_str) != Some("request") {
                continue;
            }
            let req_seq = msg.get("seq").and_then(Value::as_u64).unwrap_or(0);
            let command = msg
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let args = msg.get("arguments").cloned().unwrap_or(Value::Null);

            match command.as_str() {
                "initialize" => self.handle_initialize(req_seq)?,
                "launch" => self.handle_launch(req_seq, &args)?,
                "setBreakpoints" => self.handle_set_breakpoints(req_seq, &args)?,
                "setFunctionBreakpoints" => self.handle_set_function_breakpoints(req_seq, &args)?,
                "configurationDone" => self.handle_configuration_done(req_seq)?,
                "threads" => self.handle_threads(req_seq)?,
                "stackTrace" => self.handle_stack_trace(req_seq, &args)?,
                "scopes" => self.handle_scopes(req_seq, &args)?,
                "variables" => self.handle_variables(req_seq, &args)?,
                "evaluate" => self.handle_evaluate(req_seq, &args)?,
                "continue" => self.handle_continue(req_seq)?,
                "pause" => self.handle_pause(req_seq)?,
                "next" | "stepIn" | "stepOut" => {
                    self.handle_step(req_seq, &command)?;
                }
                "terminate" => {
                    self.stop_child();
                    self.send_response(req_seq, "terminate", true, None, None)?;
                }
                "disconnect" => {
                    self.stop_child();
                    self.send_response(req_seq, "disconnect", true, None, None)?;
                    break;
                }
                other => {
                    self.send_response(
                        req_seq,
                        other,
                        false,
                        Some(&format!("unsupported DAP command: {other}")),
                        None,
                    )?;
                }
            }
        }
        self.stop_child();
        Ok(())
    }

    fn send_response(
        &self,
        request_seq: u64,
        command: &str,
        success: bool,
        message: Option<&str>,
        body: Option<Value>,
    ) -> Result<()> {
        self.out
            .lock()
            .unwrap()
            .send_response(request_seq, command, success, message, body)
    }

    fn send_event(&self, event: &str, body: Option<Value>) -> Result<()> {
        self.out.lock().unwrap().send_event(event, body)
    }

    fn handle_initialize(&mut self, req_seq: u64) -> Result<()> {
        self.send_response(
            req_seq,
            "initialize",
            true,
            None,
            Some(json!({
                "supportsConfigurationDoneRequest": true,
                "supportsFunctionBreakpoints": true,
                "supportsEvaluateForHovers": true,
                "supportsTerminateRequest": true,
                "supportsConditionalBreakpoints": true,
                "supportsHitConditionalBreakpoints": true,
                "supportsLogPoints": true,
                "supportsSetVariable": false,
            })),
        )?;
        self.send_event("initialized", None)?;
        Ok(())
    }

    fn handle_launch(&mut self, req_seq: u64, args: &Value) -> Result<()> {
        let Some(raw_program) = args
            .get("program")
            .or_else(|| args.get("dme"))
            .and_then(Value::as_str)
        else {
            return self.send_response(
                req_seq,
                "launch",
                false,
                Some("missing required `program` (path to .dme) in launch arguments"),
                None,
            );
        };
        let dme_path = normalize_path(Path::new(raw_program));
        if !dme_path.is_file() {
            return self.send_response(
                req_seq,
                "launch",
                false,
                Some(&format!("DME file not found: {}", dme_path.display())),
                None,
            );
        }

        let defines: Vec<String> = args
            .get("defines")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let parsed_defines: Vec<(String, String)> =
            defines.iter().map(|s| parse_define_arg(s)).collect();

        let index = match WorkspaceIndex::build(&dme_path, &parsed_defines, &HashMap::new()) {
            Ok(idx) => Arc::new(idx),
            Err(err) => {
                return self.send_response(
                    req_seq,
                    "launch",
                    false,
                    Some(&format!("failed to index {}: {err}", dme_path.display())),
                    None,
                );
            }
        };

        let explicit_bin = args
            .get("dmrunBin")
            .or_else(|| args.get("dmrunPath"))
            .or_else(|| args.get("runtimeExecutable"))
            .and_then(Value::as_str)
            .map(PathBuf::from);
        let dmrun_bin = discover_dmrun_binary(explicit_bin.as_deref(), &dme_path);

        let headless = args
            .get("headless")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fast = args.get("fast").and_then(Value::as_bool).unwrap_or(headless);
        let ticks = args.get("ticks").and_then(Value::as_u64);
        let http_port = args
            .get("httpPort")
            .and_then(Value::as_u64)
            .map(|p| p as u16);
        let lenient = args.get("lenient").and_then(Value::as_bool).unwrap_or(false);
        let stop_on_entry = args
            .get("stopOnEntry")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let extra_trace: Vec<String> = args
            .get("trace")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let jit = match args.get("jit") {
            Some(Value::Bool(b)) => Some(*b),
            Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "1" => Some(true),
                "off" | "false" | "0" => Some(false),
                _ => None,
            },
            _ => None,
        };
        let jit_threshold = args
            .get("jitThreshold")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v >= 1);
        let extra_args: Vec<String> = args
            .get("extraArgs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let extra_env: BTreeMap<String, String> = args
            .get("env")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| match v {
                        Value::String(s) => Some((k.clone(), s.clone())),
                        Value::Number(n) => Some((k.clone(), n.to_string())),
                        Value::Bool(b) => Some((k.clone(), b.to_string())),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        {
            let mut st = self.state.lock().unwrap();
            st.index = Some(index);
            st.child_exited = None;
            st.live_stack.clear();
            st.stopped_frames = None;
            st.eval_results.clear();
        }

        self.launch_config = Some(LaunchConfig {
            dme_path,
            dmrun_bin,
            defines,
            lenient,
            headless,
            fast,
            ticks,
            http_port,
            stop_on_entry,
            extra_trace,
            jit,
            jit_threshold,
            extra_args,
            extra_env,
        });
        self.started = false;

        self.send_response(req_seq, "launch", true, None, None)?;
        Ok(())
    }

    fn handle_set_breakpoints(&mut self, req_seq: u64, args: &Value) -> Result<()> {
        let source_path = args
            .pointer("/source/path")
            .and_then(Value::as_str)
            .map(|p| normalize_path(Path::new(p)));
        struct RequestedBp {
            line: u32,
            condition: Option<String>,
            hit_condition: Option<String>,
            log_message: Option<String>,
        }
        let requested_bps: Vec<RequestedBp> = args
            .get("breakpoints")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|bp| {
                        let line = bp.get("line").and_then(Value::as_u64)? as u32;
                        let opt_str = |key: &str| {
                            bp.get(key)
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        };
                        Some(RequestedBp {
                            line,
                            condition: opt_str("condition"),
                            hit_condition: opt_str("hitCondition"),
                            log_message: opt_str("logMessage"),
                        })
                    })
                    .collect()
            })
            .or_else(|| {
                args.get("lines").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(|l| {
                            Some(RequestedBp {
                                line: l.as_u64()? as u32,
                                condition: None,
                                hit_condition: None,
                                log_message: None,
                            })
                        })
                        .collect()
                })
            })
            .unwrap_or_default();

        let mut response_bps = Vec::new();
        let extra = self
            .launch_config
            .as_ref()
            .map(|c| c.extra_trace.clone())
            .unwrap_or_default();

        let mut st = self.state.lock().unwrap();
        if let Some(ref sp) = source_path {
            st.breakpoints.retain(|bp| bp.source_path != *sp);
        }

        let index = st.index.clone();
        for req_bp in requested_bps {
            let line = req_bp.line;
            let bp_id = self.next_bp_id;
            self.next_bp_id += 1;
            if let Some(ref hc) = req_bp.hit_condition {
                if !is_valid_hit_condition(hc) {
                    response_bps.push(json!({
                        "id": bp_id,
                        "verified": false,
                        "line": line,
                        "message": format!("Invalid hitCondition `{hc}` (expected N, ==N, >N, >=N, or %N)")
                    }));
                    continue;
                }
            }
            if let (Some(sp), Some(idx)) = (&source_path, &index) {
                if let Some(proc_range) = idx.proc_at(sp, line) {
                    let trace_pattern = proc_range.trace_pattern();
                    let qualified_name = proc_range.qualified_name();
                    let kind_label = if req_bp.log_message.is_some() {
                        "Logpoint bound to"
                    } else if req_bp.condition.is_some() || req_bp.hit_condition.is_some() {
                        "Conditional breakpoint bound to"
                    } else {
                        "Bound to"
                    };
                    st.breakpoints.push(BoundBreakpoint {
                        id: bp_id,
                        source_path: sp.clone(),
                        line,
                        trace_pattern,
                        qualified_name: qualified_name.clone(),
                        hits: 0,
                        condition: req_bp.condition,
                        hit_condition: req_bp.hit_condition,
                        log_message: req_bp.log_message,
                    });
                    response_bps.push(json!({
                        "id": bp_id,
                        "verified": true,
                        "line": line,
                        "source": {
                            "name": sp.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                            "path": sp.display().to_string()
                        },
                        "message": format!("{kind_label} {qualified_name}")
                    }));
                    continue;
                }
            }
            response_bps.push(json!({
                "id": bp_id,
                "verified": false,
                "line": line,
                "message": "Line is not inside a DM proc body"
            }));
        }
        st.sync_trace_file(&extra);
        let live_bps: Option<(String, Vec<Value>)> = source_path.as_ref().map(|sp| {
            let list = st
                .breakpoints
                .iter()
                .filter(|bp| bp.source_path == *sp)
                .map(|bp| {
                    let mut obj = json!({ "id": bp.id, "line": bp.line });
                    if let Some(ref c) = bp.condition {
                        let expanded = st
                            .index
                            .as_ref()
                            .map(|idx| idx.expand_expression_macros(c))
                            .unwrap_or_else(|| c.clone());
                        obj["condition"] = json!(expanded);
                    }
                    if let Some(ref hc) = bp.hit_condition {
                        obj["hitCondition"] = json!(hc);
                    }
                    if let Some(ref lm) = bp.log_message {
                        let expanded = st
                            .index
                            .as_ref()
                            .map(|idx| expand_logpoint_macros(idx, lm))
                            .unwrap_or_else(|| lm.clone());
                        obj["logMessage"] = json!(expanded);
                    }
                    obj
                })
                .collect();
            (sp.display().to_string(), list)
        });
        drop(st);

        if let (Some(bridge), Some((file, bps))) = (&self.live_bridge, live_bps) {
            if bridge.is_attached() {
                let _ = bridge.request(
                    json!({ "cmd": "set_breakpoints", "file": file, "breakpoints": bps }),
                    Duration::from_secs(3),
                );
            }
        }

        self.send_response(
            req_seq,
            "setBreakpoints",
            true,
            None,
            Some(json!({ "breakpoints": response_bps })),
        )
    }

    fn handle_set_function_breakpoints(&mut self, req_seq: u64, args: &Value) -> Result<()> {
        let names: Vec<String> = args
            .get("breakpoints")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|bp| bp.get("name").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let extra = self
            .launch_config
            .as_ref()
            .map(|c| c.extra_trace.clone())
            .unwrap_or_default();

        let mut response_bps = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            st.function_breakpoints = names.clone();
            let idx = st.index.clone();
            for name in &names {
                let id = self.next_bp_id;
                self.next_bp_id += 1;
                let verified = match &idx {
                    Some(index) => function_breakpoint_exists(index, name),
                    None => true,
                };
                response_bps.push(json!({
                    "id": id,
                    "verified": verified,
                    "message": if verified {
                        format!("Function breakpoint bound to `{name}`")
                    } else {
                        format!("No proc matching `{name}` found in DM workspace")
                    }
                }));
            }
            st.sync_trace_file(&extra);
        }
        if let Some(bridge) = &self.live_bridge {
            if bridge.is_attached() {
                let _ = bridge.request(
                    json!({ "cmd": "set_function_breakpoints", "names": names }),
                    Duration::from_secs(3),
                );
            }
        }
        self.send_response(
            req_seq,
            "setFunctionBreakpoints",
            true,
            None,
            Some(json!({ "breakpoints": response_bps })),
        )
    }

    fn handle_configuration_done(&mut self, req_seq: u64) -> Result<()> {
        self.send_response(req_seq, "configurationDone", true, None, None)?;
        self.ensure_started()?;
        Ok(())
    }

    fn ensure_started(&mut self) -> Result<()> {
        if self.started {
            return Ok(());
        }
        let Some(cfg) = self.launch_config.clone() else {
            return Ok(());
        };
        self.started = true;

        let sid = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
        let session_dir =
            std::env::temp_dir().join(format!("dmrun-dap-{}-{sid}", std::process::id()));
        fs::create_dir_all(&session_dir)?;
        let trace_file = session_dir.join("trace.txt");
        let eval_file = session_dir.join("eval.txt");
        fs::write(&eval_file, "")?;

        let initial_patterns = {
            let mut st = self.state.lock().unwrap();
            st.session_dir = Some(session_dir.clone());
            st.trace_file = Some(trace_file.clone());
            st.eval_file = Some(eval_file.clone());
            let pats = st.active_trace_patterns(&cfg.extra_trace);
            fs::write(&trace_file, pats.join("\n"))?;
            pats
        };

        let live_bridge = LiveDebugBridge::start(
            Arc::clone(&self.state),
            Arc::clone(&self.out),
            cfg.stop_on_entry,
        )
        .ok();
        let live_addr = live_bridge.as_ref().map(|b| b.addr.clone());
        self.live_bridge = live_bridge;

        let mut cmd = Command::new(&cfg.dmrun_bin);
        cmd.arg("run").arg(&cfg.dme_path);
        if cfg.lenient {
            cmd.arg("--lenient");
        }
        for def in &cfg.defines {
            cmd.arg("-D").arg(def);
        }
        if cfg.headless {
            cmd.arg("--headless");
            if cfg.fast {
                cmd.arg("--fast");
            }
            if let Some(ticks) = cfg.ticks {
                cmd.arg("--ticks").arg(ticks.to_string());
            }
        } else {
            let port = cfg.http_port.unwrap_or_else(pick_free_port);
            cmd.arg("--http").arg(port.to_string());
            self.send_event(
                "output",
                Some(json!({
                    "category": "console",
                    "output": format!("[dmrun-dap] Launching {} on http://127.0.0.1:{port}/\n", cfg.dme_path.display())
                })),
            )?;
        }

        for extra in &cfg.extra_args {
            cmd.arg(extra);
        }
        if let Some(jit_on) = cfg.jit {
            cmd.env("DMRUN_JIT", if jit_on { "1" } else { "0" });
        }
        if let Some(thresh) = cfg.jit_threshold {
            cmd.env("DMRUN_JIT_THRESHOLD", thresh.to_string());
        }
        for (k, v) in &cfg.extra_env {
            cmd.env(k, v);
        }
        if let Some(addr) = live_addr {
            // Enable real synchronous VM debugger (auto-forces AST interpreter for exact line hooks).
            cmd.env("DMRUN_DAP_ADDR", addr);
            cmd.env("DMRUN_VM", "0");
        } else if !initial_patterns.is_empty() {
            cmd.env("DMRUN_TRACE", initial_patterns.join(","));
        }
        cmd.env("DMRUN_TRACE_FILE", &trace_file);
        cmd.env("DMRUN_EVAL_FILE", &eval_file);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                self.send_event(
                    "output",
                    Some(json!({
                        "category": "stderr",
                        "output": format!("[dmrun-dap] Failed to launch `{}`: {err}\n", cfg.dmrun_bin.display())
                    })),
                )?;
                self.state.lock().unwrap().child_exited = Some(-1);
                self.send_event("terminated", None)?;
                return Ok(());
            }
        };

        let pid = child.id();
        self.send_event(
            "process",
            Some(json!({
                "name": cfg.dme_path.display().to_string(),
                "systemProcessId": pid,
                "isLocalProcess": true,
                "startMethod": "launch"
            })),
        )?;

        if let Some(stdout) = child.stdout.take() {
            let out = Arc::clone(&self.out);
            std::thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    let _ = out.lock().unwrap().send_event(
                        "output",
                        Some(json!({
                            "category": "stdout",
                            "output": format!("{line}\n")
                        })),
                    );
                }
            });
        }

        if let Some(stderr) = child.stderr.take() {
            let out = Arc::clone(&self.out);
            let state = Arc::clone(&self.state);
            let eval_cv = Arc::clone(&self.eval_cv);
            std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let _ = out.lock().unwrap().send_event(
                        "output",
                        Some(json!({
                            "category": "stderr",
                            "output": format!("{line}\n")
                        })),
                    );
                    process_dmrun_stderr_line(&line, &state, &eval_cv, &out);
                }
                // Signal completion when stderr closes (child process finished).
                let mut st = state.lock().unwrap();
                if st.child_exited.is_none() {
                    st.child_exited = Some(0);
                }
                eval_cv.notify_all();
                drop(st);
                let _ = out
                    .lock()
                    .unwrap()
                    .send_event("exited", Some(json!({ "exitCode": 0 })));
                let _ = out.lock().unwrap().send_event("terminated", None);
            });
        }

        self.child = Some(child);
        Ok(())
    }

    fn handle_threads(&mut self, req_seq: u64) -> Result<()> {
        self.send_response(
            req_seq,
            "threads",
            true,
            None,
            Some(json!({
                "threads": [
                    { "id": 1, "name": "DM World Main Loop" }
                ]
            })),
        )
    }

    fn handle_stack_trace(&mut self, req_seq: u64, _args: &Value) -> Result<()> {
        if let Some(bridge) = &self.live_bridge {
            if bridge.is_paused() {
                if let Some(resp) =
                    bridge.request(json!({ "cmd": "stack_trace" }), Duration::from_secs(5))
                {
                    let frames = resp
                        .get("frames")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    return self.send_response(
                        req_seq,
                        "stackTrace",
                        true,
                        None,
                        Some(json!({
                            "totalFrames": frames.len(),
                            "stackFrames": frames
                        })),
                    );
                }
            } else {
                let exited = self.state.lock().unwrap().child_exited.is_some();
                let msg = if exited {
                    "Debug session has exited (no active stack frames)"
                } else {
                    "VM is running (not paused); call pause or hit a breakpoint before inspecting stackTrace"
                };
                return self.send_response(req_seq, "stackTrace", false, Some(msg), None);
            }
        }
        let frames: Vec<TraceFrame> = {
            let st = self.state.lock().unwrap();
            if let Some(stopped) = &st.stopped_frames {
                stopped.clone()
            } else if !st.live_stack.is_empty() {
                st.live_stack.clone()
            } else {
                vec![self.entry_frame_unlocked(&st)]
            }
        };

        let dap_frames: Vec<Value> = frames
            .iter()
            .rev()
            .enumerate()
            .map(|(idx, frame)| {
                let mut obj = json!({
                    "id": idx + 1,
                    "name": frame.name,
                    "line": frame.line,
                    "column": frame.column.max(1),
                });
                if let Some(sp) = &frame.source_path {
                    obj["source"] = json!({
                        "name": sp.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        "path": sp.display().to_string()
                    });
                }
                obj
            })
            .collect();

        self.send_response(
            req_seq,
            "stackTrace",
            true,
            None,
            Some(json!({
                "totalFrames": dap_frames.len(),
                "stackFrames": dap_frames
            })),
        )
    }

    fn entry_frame_unlocked(&self, st: &SharedDebugState) -> TraceFrame {
        if let Some(idx) = &st.index {
            if let Some((path, pr)) = idx.find_proc_location("/world/New") {
                return TraceFrame {
                    name: pr.qualified_name(),
                    source_path: Some(path),
                    line: pr.start_line,
                    column: pr.start_col as u32,
                    src_val: "/world".to_owned(),
                    usr_val: "null".to_owned(),
                    args: Vec::new(),
                    depth: 0,
                    last_return: None,
                };
            }
        }
        TraceFrame {
            name: "/world/New".to_owned(),
            source_path: self.launch_config.as_ref().map(|c| c.dme_path.clone()),
            line: 1,
            column: 1,
            src_val: "/world".to_owned(),
            usr_val: "null".to_owned(),
            args: Vec::new(),
            depth: 0,
            last_return: None,
        }
    }

    fn handle_scopes(&mut self, req_seq: u64, args: &Value) -> Result<()> {
        let frame_id = args.get("frameId").and_then(Value::as_u64).unwrap_or(1);
        if let Some(bridge) = &self.live_bridge {
            if bridge.is_paused() {
                if let Some(resp) = bridge.request(
                    json!({ "cmd": "scopes", "frame_id": frame_id }),
                    Duration::from_secs(5),
                ) {
                    if resp.get("ok").and_then(Value::as_bool) == Some(false) {
                        let msg = resp
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("invalid frameId");
                        return self.send_response(req_seq, "scopes", false, Some(msg), None);
                    }
                    let scopes = resp.get("scopes").cloned().unwrap_or_else(|| json!([]));
                    return self.send_response(
                        req_seq,
                        "scopes",
                        true,
                        None,
                        Some(json!({ "scopes": scopes })),
                    );
                }
            } else {
                let exited = self.state.lock().unwrap().child_exited.is_some();
                let msg = if exited {
                    "Debug session has exited"
                } else {
                    "VM is running (not paused)"
                };
                return self.send_response(req_seq, "scopes", false, Some(msg), None);
            }
        }
        self.send_response(
            req_seq,
            "scopes",
            true,
            None,
            Some(json!({
                "scopes": [
                    {
                        "name": "Locals & Arguments",
                        "variablesReference": frame_id * 10 + 1,
                        "expensive": false
                    },
                    {
                        "name": "World Globals",
                        "variablesReference": frame_id * 10 + 2,
                        "expensive": false
                    },
                    {
                        "name": "Breakpoints & Trace",
                        "variablesReference": frame_id * 10 + 3,
                        "expensive": false
                    }
                ]
            })),
        )
    }

    fn handle_variables(&mut self, req_seq: u64, args: &Value) -> Result<()> {
        let var_ref = args
            .get("variablesReference")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if let Some(bridge) = &self.live_bridge {
            if bridge.is_paused() {
                if let Some(resp) = bridge.request(
                    json!({ "cmd": "variables", "variables_reference": var_ref }),
                    Duration::from_secs(5),
                ) {
                    let vars = resp.get("variables").cloned().unwrap_or_else(|| json!([]));
                    return self.send_response(
                        req_seq,
                        "variables",
                        true,
                        None,
                        Some(json!({ "variables": vars })),
                    );
                }
            } else {
                return self.send_response(
                    req_seq,
                    "variables",
                    true,
                    None,
                    Some(json!({ "variables": [] })),
                );
            }
        }
        let scope_kind = var_ref % 10;
        let frame_idx = (var_ref / 10).saturating_sub(1) as usize;

        let st = self.state.lock().unwrap();
        let mut vars = Vec::new();
        match scope_kind {
            1 => {
                // Locals & Arguments for the selected frame.
                let frames = st
                    .stopped_frames
                    .as_ref()
                    .unwrap_or(&st.live_stack);
                let frame = frames
                    .iter()
                    .rev()
                    .nth(frame_idx)
                    .cloned()
                    .unwrap_or_else(|| self.entry_frame_unlocked(&st));
                vars.push(json!({
                    "name": "src",
                    "value": frame.src_val,
                    "type": "datum",
                    "variablesReference": 0
                }));
                vars.push(json!({
                    "name": "usr",
                    "value": if frame.usr_val.is_empty() { "null" } else { &frame.usr_val },
                    "type": "mob",
                    "variablesReference": 0
                }));
                vars.push(json!({
                    "name": "depth",
                    "value": frame.depth.to_string(),
                    "type": "num",
                    "variablesReference": 0
                }));
                for (pname, pval) in &frame.args {
                    vars.push(json!({
                        "name": pname,
                        "value": pval,
                        "type": "arg",
                        "variablesReference": 0
                    }));
                }
                if let Some(ret) = &frame.last_return {
                    vars.push(json!({
                        "name": ". (return)",
                        "value": ret,
                        "type": "value",
                        "variablesReference": 0
                    }));
                }
            }
            2 => {
                // World & global constants from the indexed ObjectTree.
                if let Some(idx) = &st.index {
                    if let Some(world_ty) = idx.tree.find("/world") {
                        for key in ["name", "mob", "view", "fps", "icon_size"] {
                            if let Some(val) = world_ty.get_value(key).and_then(|v| v.constant.as_ref()) {
                                vars.push(json!({
                                    "name": format!("world.{key}"),
                                    "value": format_constant(val),
                                    "type": "world",
                                    "variablesReference": 0
                                }));
                            }
                        }
                    }
                    for (name, tv) in idx.tree.root().vars.iter() {
                        if tv.value.location.is_builtins() {
                            continue;
                        }
                        let rendered = tv
                            .value
                            .constant
                            .as_ref()
                            .map(format_constant)
                            .unwrap_or_else(|| "null".to_owned());
                        vars.push(json!({
                            "name": name,
                            "value": rendered,
                            "type": "global",
                            "variablesReference": 0
                        }));
                    }
                }
            }
            3 => {
                for bp in &st.breakpoints {
                    vars.push(json!({
                        "name": bp.qualified_name,
                        "value": format!("hits={} (line {})", bp.hits, bp.line),
                        "type": "breakpoint",
                        "variablesReference": 0
                    }));
                }
                if let Some(err) = &st.last_runtime_error {
                    vars.push(json!({
                        "name": "lastRuntimeError",
                        "value": err,
                        "type": "error",
                        "variablesReference": 0
                    }));
                }
            }
            _ => {}
        }
        drop(st);

        self.send_response(
            req_seq,
            "variables",
            true,
            None,
            Some(json!({ "variables": vars })),
        )
    }

    fn handle_evaluate(&mut self, req_seq: u64, args: &Value) -> Result<()> {
        let expr = args
            .get("expression")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if expr.is_empty() {
            return self.send_response(
                req_seq,
                "evaluate",
                false,
                Some("empty evaluate expression"),
                None,
            );
        }
        let frame_id = args.get("frameId").and_then(Value::as_u64).unwrap_or(1);

        // 0. Live evaluation directly inside the paused VM frame (with automatic macro expansion!).
        if let Some(bridge) = &self.live_bridge {
            if bridge.is_paused() {
                let expanded_expr = {
                    let st = self.state.lock().unwrap();
                    st.index
                        .as_ref()
                        .map(|idx| idx.expand_expression_macros(expr))
                        .unwrap_or_else(|| expr.to_owned())
                };
                if let Some(resp) = bridge.request(
                    json!({
                        "cmd": "evaluate",
                        "frame_id": frame_id,
                        "expression": expanded_expr,
                    }),
                    Duration::from_secs(8),
                ) {
                    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                        return self.send_response(
                            req_seq,
                            "evaluate",
                            true,
                            None,
                            Some(json!({
                                "result": resp.get("result").and_then(Value::as_str).unwrap_or("null"),
                                "type": resp.get("type").and_then(Value::as_str).unwrap_or("value"),
                                "variablesReference": resp.get("variablesReference").and_then(Value::as_u64).unwrap_or(0),
                            })),
                        );
                    } else {
                        let msg = resp
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("evaluation failed");
                        return self.send_response(req_seq, "evaluate", false, Some(msg), None);
                    }
                }
            } else {
                // Live VM is running (not paused) or already exited:
                // - In non-headless live server mode, allow DMRUN_EVAL_FILE live world eval.
                // - Otherwise return an explicit error instead of falling back to a bogus `Null`.
                let is_live_server = self
                    .launch_config
                    .as_ref()
                    .is_some_and(|c| !c.headless);
                let exited = self.state.lock().unwrap().child_exited.is_some();
                if is_live_server && !exited {
                    if let Some(live_val) = self.try_live_eval(expr) {
                        return self.send_response(
                            req_seq,
                            "evaluate",
                            true,
                            None,
                            Some(json!({
                                "result": live_val,
                                "type": "dm-runtime",
                                "variablesReference": 0
                            })),
                        );
                    }
                }
                let msg = if exited {
                    "Debug session has exited; cannot evaluate expressions"
                } else {
                    "VM is running (not paused); pause or hit a breakpoint to evaluate expressions in a stack frame"
                };
                return self.send_response(req_seq, "evaluate", false, Some(msg), None);
            }
        }

        // 1. Check active frame locals (`src`, `usr`, captured parameters).
        {
            let st = self.state.lock().unwrap();
            let top = st
                .stopped_frames
                .as_ref()
                .and_then(|v| v.last())
                .or_else(|| st.live_stack.last());
            if let Some(frame) = top {
                if expr == "src" {
                    return self.send_response(
                        req_seq,
                        "evaluate",
                        true,
                        None,
                        Some(json!({ "result": frame.src_val, "variablesReference": 0 })),
                    );
                }
                if expr == "usr" {
                    let v = if frame.usr_val.is_empty() {
                        "null".to_owned()
                    } else {
                        frame.usr_val.clone()
                    };
                    return self.send_response(
                        req_seq,
                        "evaluate",
                        true,
                        None,
                        Some(json!({ "result": v, "variablesReference": 0 })),
                    );
                }
                if let Some((_, val)) = frame.args.iter().find(|(k, _)| k == expr) {
                    return self.send_response(
                        req_seq,
                        "evaluate",
                        true,
                        None,
                        Some(json!({ "result": val, "variablesReference": 0 })),
                    );
                }
            }
        }

        // 2. Live evaluation via DMRUN_EVAL_FILE while child `dmrun` is running.
        let live_result = self.try_live_eval(expr);
        if let Some(res) = live_result {
            return self.send_response(
                req_seq,
                "evaluate",
                true,
                None,
                Some(json!({
                    "result": res,
                    "type": "dm-runtime",
                    "variablesReference": 0
                })),
            );
        }

        // 3. Static fallback against indexed ObjectTree constants & macros.
        if let Some(static_val) = self.try_static_eval(expr) {
            return self.send_response(
                req_seq,
                "evaluate",
                true,
                None,
                Some(json!({
                    "result": static_val,
                    "type": "dm-const",
                    "variablesReference": 0
                })),
            );
        }

        self.send_response(
            req_seq,
            "evaluate",
            false,
            Some(&format!("unable to evaluate `{expr}` (runtime not active or symbol not found)")),
            None,
        )
    }

    fn try_live_eval(&self, expr: &str) -> Option<String> {
        let eval_file = {
            let st = self.state.lock().unwrap();
            if st.child_exited.is_some() {
                return None;
            }
            st.eval_file.clone()?
        };

        // Rewrite `world.foo` -> `#1.foo` and `world` -> `#1` to match dmrun's eval_var_path.
        let wire_expr = rewrite_world_eval(expr);
        {
            let mut st = self.state.lock().unwrap();
            st.eval_results.retain(|(e, _)| e != &wire_expr);
        }
        fs::write(&eval_file, format!("{wire_expr}\n")).ok()?;

        let deadline = Instant::now() + Duration::from_millis(3500);
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(pos) = st.eval_results.iter().position(|(e, _)| e == &wire_expr) {
                let (_, value) = st.eval_results.remove(pos).unwrap();
                return Some(value);
            }
            if st.child_exited.is_some() {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, timeout) = self.eval_cv.wait_timeout(st, deadline - now).unwrap();
            st = guard;
            if timeout.timed_out() {
                return None;
            }
        }
    }

    fn try_static_eval(&self, expr: &str) -> Option<String> {
        let st = self.state.lock().unwrap();
        let idx = st.index.as_ref()?;
        if let Some(rest) = expr.strip_prefix("world.") {
            let world_ty = idx.tree.find("/world")?;
            let c = world_ty.get_value(rest)?.constant.as_ref()?;
            return Some(format_constant(c));
        }
        if let Some((path, field)) = expr.rsplit_once('.') {
            if path.starts_with('/') {
                let ty = idx.tree.find(path)?;
                let c = ty.get_value(field)?.constant.as_ref()?;
                return Some(format_constant(c));
            }
        }
        if let Some(c) = idx.tree.root().get_value(expr).and_then(|v| v.constant.as_ref()) {
            return Some(format_constant(c));
        }
        if let Some(m) = idx.macros.get(expr) {
            return Some(m.signature.clone());
        }
        None
    }

    fn handle_continue(&mut self, req_seq: u64) -> Result<()> {
        self.state.lock().unwrap().stopped_frames = None;
        if let Some(bridge) = &self.live_bridge {
            if bridge.is_attached() {
                bridge.set_paused(false);
                let _ = bridge.request(json!({ "cmd": "continue" }), Duration::from_secs(3));
            }
        }
        self.send_response(
            req_seq,
            "continue",
            true,
            None,
            Some(json!({ "allThreadsContinued": true })),
        )?;
        self.handle_continue_event()
    }

    fn handle_step(&mut self, req_seq: u64, command: &str) -> Result<()> {
        self.state.lock().unwrap().stopped_frames = None;
        if let Some(bridge) = &self.live_bridge {
            if bridge.is_attached() {
                bridge.set_paused(false);
                let wire_cmd = match command {
                    "stepIn" => "step_in",
                    "stepOut" => "step_out",
                    _ => "next",
                };
                let _ = bridge.request(json!({ "cmd": wire_cmd }), Duration::from_secs(3));
            }
        }
        self.send_response(req_seq, command, true, None, None)?;
        self.handle_continue_event()
    }

    fn handle_continue_event(&self) -> Result<()> {
        self.send_event(
            "continued",
            Some(json!({
                "threadId": 1,
                "allThreadsContinued": true
            })),
        )
    }

    fn handle_pause(&mut self, req_seq: u64) -> Result<()> {
        if let Some(bridge) = &self.live_bridge {
            if bridge.is_attached() {
                let _ = bridge.request(json!({ "cmd": "pause" }), Duration::from_secs(3));
                return self.send_response(req_seq, "pause", true, None, None);
            }
        }
        {
            let mut st = self.state.lock().unwrap();
            let snapshot = if st.live_stack.is_empty() {
                vec![self.entry_frame_unlocked(&st)]
            } else {
                st.live_stack.clone()
            };
            st.stopped_frames = Some(snapshot);
        }
        self.send_response(req_seq, "pause", true, None, None)?;
        self.send_event(
            "stopped",
            Some(json!({
                "reason": "pause",
                "threadId": 1,
                "allThreadsStopped": true
            })),
        )
    }

    fn stop_child(&mut self) {
        if let Some(bridge) = self.live_bridge.take() {
            bridge.close();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let session_dir = {
            let mut st = self.state.lock().unwrap();
            st.child_exited = Some(0);
            self.eval_cv.notify_all();
            st.session_dir.take()
        };
        if let Some(dir) = session_dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl<W: Write + Send + 'static> Drop for DapServer<W> {
    fn drop(&mut self) {
        self.stop_child();
    }
}

fn process_dmrun_stderr_line<W: Write + Send + 'static>(
    line: &str,
    state: &Arc<Mutex<SharedDebugState>>,
    eval_cv: &Arc<Condvar>,
    out: &Arc<Mutex<DapWriter<W>>>,
) {
    if let Some(rest) = line.strip_prefix("[eval] ") {
        if let Some((expr, val)) = rest.split_once(" = ") {
            let mut st = state.lock().unwrap();
            st.eval_results
                .push_back((expr.trim().to_owned(), val.trim().to_owned()));
            eval_cv.notify_all();
        }
        return;
    }

    if let Some(rest) = line.strip_prefix("[trace] <- ") {
        // Format: `[trace] <- /world/New = Null depth=0` or `error: ... depth=0`
        let mut st = state.lock().unwrap();
        if let Some(top) = st.live_stack.last_mut() {
            top.last_return = Some(rest.to_owned());
        }
        st.live_stack.pop();
        return;
    }

    if let Some(rest) = line.strip_prefix("[trace] ") {
        if rest.starts_with("patterns now ") {
            return;
        }
        if let Some(parsed) = parse_trace_enter_line(rest) {
            let mut hit_event: Option<Value> = None;
            {
                let mut st = state.lock().unwrap();
                let (source_path, line_num, col_num, param_names) = st
                    .index
                    .as_ref()
                    .and_then(|idx| idx.find_proc_location(&parsed.full_proc))
                    .map(|(p, pr)| (Some(p), pr.start_line, pr.start_col as u32, pr.params.clone()))
                    .unwrap_or((None, 1, 1, Vec::new()));

                let named_args: Vec<(String, String)> = parsed
                    .raw_args
                    .into_iter()
                    .enumerate()
                    .map(|(i, v)| {
                        let name = param_names
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| format!("arg{}", i + 1));
                        (name, v)
                    })
                    .collect();

                let frame = TraceFrame {
                    name: parsed.full_proc.clone(),
                    source_path,
                    line: line_num,
                    column: col_num,
                    src_val: parsed.src_val,
                    usr_val: parsed.usr_val,
                    args: named_args,
                    depth: parsed.depth,
                    last_return: None,
                };
                let frame_snapshot = frame.clone();
                st.live_stack.push(frame);

                // Match against active breakpoints (supporting hitCondition, condition, and logMessage).
                let mut matched_ids = Vec::new();
                let mut log_outputs: Vec<String> = Vec::new();
                for bp in &mut st.breakpoints {
                    if parsed.full_proc == bp.trace_pattern
                        || parsed.full_proc.contains(&bp.trace_pattern)
                    {
                        bp.hits += 1;
                        if let Some(ref hc) = bp.hit_condition {
                            if !eval_hit_condition(hc, bp.hits) {
                                continue;
                            }
                        }
                        if let Some(ref cond) = bp.condition {
                            if !eval_bp_condition(cond, &frame_snapshot, bp.hits) {
                                continue;
                            }
                        }
                        if let Some(ref log_tpl) = bp.log_message {
                            log_outputs.push(format_logpoint(log_tpl, &frame_snapshot, bp.hits));
                            continue;
                        }
                        matched_ids.push(bp.id);
                    }
                }
                let matched_fn = st
                    .function_breakpoints
                    .iter()
                    .any(|p| parsed.full_proc.contains(p.as_str()));

                if (!matched_ids.is_empty() || matched_fn) && st.stopped_frames.is_none() {
                    st.stopped_frames = Some(st.live_stack.clone());
                    hit_event = Some(json!({
                        "reason": "breakpoint",
                        "threadId": 1,
                        "allThreadsStopped": true,
                        "hitBreakpointIds": matched_ids
                    }));
                }
                if !log_outputs.is_empty() {
                    drop(st);
                    let mut guard = out.lock().unwrap();
                    for msg in log_outputs {
                        let _ = guard.send_event(
                            "output",
                            Some(json!({
                                "category": "console",
                                "output": format!("[logpoint] {msg}\n")
                            })),
                        );
                    }
                    drop(guard);
                }
            }
            if let Some(body) = hit_event {
                let _ = out.lock().unwrap().send_event("stopped", Some(body));
            }
        }
        return;
    }

    if line.starts_with("Runtime in ") {
        let mut st = state.lock().unwrap();
        st.last_runtime_error = Some(line.to_owned());
    }
}

struct ParsedTraceEnter {
    full_proc: String,
    src_val: String,
    usr_val: String,
    raw_args: Vec<String>,
    depth: u32,
}

fn parse_trace_enter_line(rest: &str) -> Option<ParsedTraceEnter> {
    // Format from server/src/interp/call.rs:
    // `{full} src={src} usr={usr} args=[{args}] depth={depth}`
    let (full_proc, after_proc) = rest.split_once(" src=")?;
    let (src_val, after_src) = after_proc.split_once(" usr=")?;
    let (usr_val, after_usr) = after_src.split_once(" args=[")?;
    let (args_str, after_args) = after_usr.rsplit_once("] depth=")?;
    let depth = after_args.trim().parse::<u32>().unwrap_or(0);
    let raw_args = if args_str.trim().is_empty() {
        Vec::new()
    } else {
        args_str.split(", ").map(str::to_owned).collect()
    };
    Some(ParsedTraceEnter {
        full_proc: full_proc.trim().to_owned(),
        src_val: src_val.trim().to_owned(),
        usr_val: usr_val.trim().to_owned(),
        raw_args,
        depth,
    })
}

fn rewrite_world_eval(expr: &str) -> String {
    if expr == "world" {
        "#1".to_owned()
    } else if let Some(rest) = expr.strip_prefix("world.") {
        format!("#1.{rest}")
    } else {
        expr.to_owned()
    }
}

fn pick_free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(18390)
}

fn discover_dmrun_binary(explicit: Option<&Path>, dme_path: &Path) -> PathBuf {
    let bin_name = if cfg!(windows) { "dmrun.exe" } else { "dmrun" };
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    for var in ["DMRUN_BIN", "DMRUN"] {
        if let Ok(env_bin) = std::env::var(var) {
            let p = PathBuf::from(env_bin.trim());
            if p.is_file() {
                return p;
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for cand in [dir.join(bin_name), dir.join("bin").join(bin_name)] {
                if cand.is_file() {
                    return normalize_path(&cand);
                }
            }
        }
    }
    if let Ok(client_home) = std::env::var("DMRUN_CLIENT_HOME") {
        let base = PathBuf::from(client_home.trim());
        for cand in [base.join(bin_name), base.join("bin").join(bin_name)] {
            if cand.is_file() {
                return normalize_path(&cand);
            }
        }
    }
    let mut roots = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    if let Some(parent) = dme_path.parent() {
        roots.push(parent.to_path_buf());
        if let Some(gp) = parent.parent() {
            roots.push(gp.to_path_buf());
            if let Some(ggp) = gp.parent() {
                roots.push(ggp.to_path_buf());
            }
        }
    }
    for root in roots {
        for rel in [
            "target/release",
            "target/fast-release",
            "server/target/fast-release",
            "server/target/release",
            "../../target/release",
            "../../target/fast-release",
            "../../server/target/fast-release",
            "../../server/target/release",
        ] {
            let cand = root.join(rel).join(bin_name);
            if cand.is_file() {
                return normalize_path(&cand);
            }
        }
    }
    PathBuf::from(bin_name)
}

fn eval_hit_condition(spec: &str, hits: u64) -> bool {
    let s = spec.trim();
    if let Some(rest) = s.strip_prefix(">=") {
        return rest.trim().parse::<u64>().map_or(true, |n| hits >= n);
    }
    if let Some(rest) = s.strip_prefix('>') {
        return rest.trim().parse::<u64>().map_or(true, |n| hits > n);
    }
    if let Some(rest) = s.strip_prefix("==") {
        return rest.trim().parse::<u64>().map_or(true, |n| hits == n);
    }
    if let Some(rest) = s.strip_prefix('%') {
        return rest.trim().parse::<u64>().map_or(true, |n| n > 0 && hits % n == 0);
    }
    if let Ok(n) = s.parse::<u64>() {
        return hits == n;
    }
    true
}

fn resolve_frame_var(name: &str, frame: &TraceFrame, hits: u64) -> Option<String> {
    match name {
        "src" => Some(frame.src_val.clone()),
        "usr" => Some(frame.usr_val.clone()),
        "proc" => Some(frame.name.clone()),
        "depth" => Some(frame.depth.to_string()),
        "hits" => Some(hits.to_string()),
        other => frame
            .args
            .iter()
            .find(|(k, _)| k == other)
            .map(|(_, v)| v.clone()),
    }
}

fn eval_bp_condition(cond: &str, frame: &TraceFrame, hits: u64) -> bool {
    let c = cond.trim();
    if c.is_empty() {
        return true;
    }
    for op in ["==", "!=", ">=", "<=", ">", "<", "~="] {
        if let Some((lhs_raw, rhs_raw)) = c.split_once(op) {
            let lhs = lhs_raw.trim();
            let rhs = rhs_raw.trim().trim_matches('"').trim_matches('\'');
            let val = resolve_frame_var(lhs, frame, hits).unwrap_or_else(|| lhs.to_owned());
            let clean_val = val.trim().trim_matches('"').trim_matches('\'');
            return match op {
                "==" => clean_val == rhs,
                "!=" => clean_val != rhs,
                "~=" => clean_val.contains(rhs),
                ">=" | "<=" | ">" | "<" => {
                    if let (Ok(a), Ok(b)) = (clean_val.parse::<f64>(), rhs.parse::<f64>()) {
                        match op {
                            ">=" => a >= b,
                            "<=" => a <= b,
                            ">" => a > b,
                            "<" => a < b,
                            _ => true,
                        }
                    } else {
                        false
                    }
                }
                _ => true,
            };
        }
    }
    // Single variable truthiness or substring match against proc/src/args
    if let Some(val) = resolve_frame_var(c, frame, hits) {
        let low = val.trim().to_ascii_lowercase();
        return !low.is_empty() && low != "null" && low != "0" && low != "false";
    }
    frame.src_val.contains(c)
        || frame.usr_val.contains(c)
        || frame.args.iter().any(|(_, v)| v.contains(c))
}

fn format_logpoint(template: &str, frame: &TraceFrame, hits: u64) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '{' {
            let mut expr = String::new();
            let mut closed = false;
            for c in chars.by_ref() {
                if c == '}' {
                    closed = true;
                    break;
                }
                expr.push(c);
            }
            if closed {
                let key = expr.trim();
                if let Some(val) = resolve_frame_var(key, frame, hits) {
                    out.push_str(&val);
                } else {
                    out.push('{');
                    out.push_str(&expr);
                    out.push('}');
                }
            } else {
                out.push('{');
                out.push_str(&expr);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn expand_logpoint_macros(idx: &WorkspaceIndex, tpl: &str) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('}') {
            let expr = after[..close].trim();
            out.push('{');
            if expr == "hits" {
                out.push_str("hits");
            } else {
                out.push_str(&idx.expand_expression_macros(expr));
            }
            out.push('}');
            rest = &after[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

fn is_valid_hit_condition(spec: &str) -> bool {
    let s = spec.trim();
    if s.is_empty() {
        return false;
    }
    for prefix in [">=", "==", ">", "%"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return rest.trim().parse::<u64>().is_ok_and(|n| prefix != "%" || n > 0);
        }
    }
    s.parse::<u64>().is_ok_and(|n| n > 0)
}

fn function_breakpoint_exists(idx: &WorkspaceIndex, raw_name: &str) -> bool {
    let norm = raw_name
        .trim()
        .replace("/proc/", "/")
        .replace("/verb/", "/");
    let norm = norm.trim_end_matches('/');
    if norm.is_empty() {
        return false;
    }
    if norm.starts_with('/') {
        let Some((ty_part, proc_name)) = norm.rsplit_once('/') else {
            return false;
        };
        if ty_part.is_empty() {
            return idx.tree.root().get_proc(proc_name).is_some();
        }
        return idx
            .tree
            .find(ty_part)
            .is_some_and(|ty| ty.get_proc(proc_name).is_some());
    }
    // Bare proc name: match any global or member proc with that name.
    if idx.tree.root().get_proc(norm).is_some() {
        return true;
    }
    idx.tree
        .iter_types()
        .any(|ty| ty.procs.contains_key(norm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::net::{TcpListener, TcpStream};

    fn find_built_dmrun_binary() -> Option<PathBuf> {
        if let Ok(explicit) = std::env::var("DMRUN_BIN") {
            let p = PathBuf::from(explicit.trim());
            if p.is_file() {
                return Some(p);
            }
        }
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()?
            .parent()?
            .to_path_buf();
        let exe_name = if cfg!(windows) { "dmrun.exe" } else { "dmrun" };
        let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for profile in ["debug", "release"] {
            let candidate = workspace.join("target").join(profile).join(exe_name);
            if candidate.is_file() {
                let mtime = std::fs::metadata(&candidate)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                candidates.push((mtime, candidate));
            }
        }
        candidates.sort_by_key(|(mtime, _)| *mtime);
        candidates.pop().map(|(_, p)| p)
    }

    fn send_req(w: &mut TcpStream, seq: u64, command: &str, arguments: Value) {
        let payload = serde_json::to_string(&json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        }))
        .unwrap();
        write!(w, "Content-Length: {}\r\n\r\n{}", payload.len(), payload).unwrap();
        w.flush().unwrap();
    }

    fn wait_for_response(
        r: &mut BufReader<TcpStream>,
        req_seq: u64,
        events: &mut Vec<Value>,
    ) -> Value {
        loop {
            let msg = read_message(r).unwrap().expect("unexpected DAP EOF");
            if msg.get("type").and_then(Value::as_str) == Some("response")
                && msg.get("request_seq").and_then(Value::as_u64) == Some(req_seq)
            {
                return msg;
            }
            events.push(msg);
        }
    }

    fn wait_for_event(
        r: &mut BufReader<TcpStream>,
        event_name: &str,
        events: &mut Vec<Value>,
    ) -> Value {
        if let Some(pos) = events.iter().position(|e| {
            e.get("type").and_then(Value::as_str) == Some("event")
                && e.get("event").and_then(Value::as_str) == Some(event_name)
        }) {
            return events.remove(pos);
        }
        loop {
            let msg = read_message(r)
                .unwrap_or_else(|e| panic!("timeout/error waiting for event '{event_name}': {e}; seen events={events:#?}"))
                .unwrap_or_else(|| panic!("unexpected DAP EOF waiting for '{event_name}'; seen events={events:#?}"));
            if msg.get("type").and_then(Value::as_str) == Some("event")
                && msg.get("event").and_then(Value::as_str) == Some(event_name)
            {
                return msg;
            }
            events.push(msg);
        }
    }

    #[test]
    fn live_dap_pause_line_bp_multiframe_expandable_vars_eval_and_step() {
        let Some(dmrun_bin) = find_built_dmrun_binary() else {
            // Skip when `dmrun` binary has not been built yet.
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("live_dap_test.dme");
        let src = concat!(
            "#define DOUBLE_VAL(V) ((V) * 2)\n",          // line 1
            "var/global/GLOBAL_COUNTER = 10\n",            // line 2
            "/datum/reactor\n",                            // line 3
            "    var/power = 42\n",                        // line 4
            "    var/list/cells = list(\"alpha\" = 7)\n",  // line 5
            "/datum/reactor/proc/boost(amount)\n",         // line 6
            "    var/before = power\n",                    // line 7
            "    power += amount\n",                       // line 8  <-- line breakpoint!
            "    GLOBAL_COUNTER += amount\n",              // line 9  <-- next lands here!
            "    return before + power\n",                 // line 10
            "/datum/reactor/proc/finish()\n",              // line 11 <-- function breakpoint!
            "    return power\n",                          // line 12
            "/world/New()\n",                              // line 13
            "    var/datum/reactor/R = new()\n",           // line 14
            "    GLOBAL_COUNTER = 55\n",                   // line 15
            "    R.boost(8)\n",                            // line 16
            "    R.finish()\n",                            // line 17
        );
        std::fs::write(&dme, src).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_thread = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut srv = DapServer::new(sock);
            let _ = srv.run(&mut reader);
        });

        let mut client_w = TcpStream::connect(addr).unwrap();
        client_w.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut client_r = BufReader::new(client_w.try_clone().unwrap());
        let mut events = Vec::new();
        let mut seq = 1u64;

        // 1. initialize
        send_req(&mut client_w, seq, "initialize", json!({ "adapterID": "dmrun" }));
        let resp = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(resp["success"], json!(true));
        seq += 1;

        // 2. launch (real headless VM with DMRUN_DAP_ADDR)
        send_req(
            &mut client_w,
            seq,
            "launch",
            json!({
                "dme": dme.display().to_string(),
                "dmrunPath": dmrun_bin.display().to_string(),
                "headless": true,
                "ticks": 2,
                "lenient": false,
            }),
        );
        let resp = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(resp["success"], json!(true), "launch failed: {resp}");
        seq += 1;

        // 3. setBreakpoints on line 8 (mid-proc `power += amount`)
        send_req(
            &mut client_w,
            seq,
            "setBreakpoints",
            json!({
                "source": { "path": dme.display().to_string() },
                "breakpoints": [{ "line": 8 }]
            }),
        );
        let resp = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(resp["body"]["breakpoints"][0]["verified"], json!(true));
        seq += 1;

        // 4. setFunctionBreakpoints on `finish`
        send_req(
            &mut client_w,
            seq,
            "setFunctionBreakpoints",
            json!({ "breakpoints": [{ "name": "finish" }] }),
        );
        let resp = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(resp["success"], json!(true));
        seq += 1;

        // 5. configurationDone -> VM boots and pauses synchronously at line 8!
        send_req(&mut client_w, seq, "configurationDone", json!({}));
        let resp = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(resp["success"], json!(true));
        seq += 1;

        let stopped = wait_for_event(&mut client_r, "stopped", &mut events);
        assert_eq!(stopped["body"]["reason"], json!("breakpoint"), "stopped: {stopped}");

        // 6. stackTrace -> MUST show multi-frame stack (boost @ line 8, /world/New @ line 16)
        send_req(&mut client_w, seq, "stackTrace", json!({ "threadId": 1 }));
        let st_resp = wait_for_response(&mut client_r, seq, &mut events);
        let frames = st_resp["body"]["stackFrames"].as_array().unwrap();
        assert!(frames.len() >= 2, "expected multi-frame stack, got: {frames:#?}");
        assert!(frames[0]["name"].as_str().unwrap().contains("boost"));
        assert_eq!(frames[0]["line"], json!(8), "must pause at mid-proc line 8, not header: {frames:#?}");
        assert!(frames[1]["name"].as_str().unwrap().contains("New"));
        let top_frame_id = frames[0]["id"].as_u64().unwrap();
        seq += 1;

        // 7. scopes -> locals & World Globals
        send_req(&mut client_w, seq, "scopes", json!({ "frameId": top_frame_id }));
        let sc_resp = wait_for_response(&mut client_r, seq, &mut events);
        let scopes = sc_resp["body"]["scopes"].as_array().unwrap();
        let locals_ref = scopes[0]["variablesReference"].as_u64().unwrap();
        let globals_ref = scopes[1]["variablesReference"].as_u64().unwrap();
        seq += 1;

        // 8. variables (locals) -> check `amount == 8`, `before == 42`, and expandable `src`!
        send_req(&mut client_w, seq, "variables", json!({ "variablesReference": locals_ref }));
        let vars_resp = wait_for_response(&mut client_r, seq, &mut events);
        let vars = vars_resp["body"]["variables"].as_array().unwrap();
        assert!(vars.iter().any(|v| v["name"] == "amount" && v["value"] == "8"), "vars: {vars:#?}");
        assert!(vars.iter().any(|v| v["name"] == "before" && v["value"] == "42"), "vars: {vars:#?}");
        let src_ref = vars
            .iter()
            .find(|v| v["name"] == "src")
            .and_then(|v| v["variablesReference"].as_u64())
            .unwrap_or(0);
        assert!(src_ref > 0, "src must be expandable: {vars:#?}");
        seq += 1;

        // 9. expand `src` -> verify `power == 42` and expandable `cells` list!
        send_req(&mut client_w, seq, "variables", json!({ "variablesReference": src_ref }));
        let src_resp = wait_for_response(&mut client_r, seq, &mut events);
        let src_vars = src_resp["body"]["variables"].as_array().unwrap();
        assert!(
            src_vars.iter().any(|v| v["name"] == "power" && v["value"] == "42"),
            "src vars: {src_vars:#?}"
        );
        seq += 1;

        // 10. variables (World Globals) -> verify live mutated `GLOBAL_COUNTER == 55` (NOT initial 10)!
        send_req(&mut client_w, seq, "variables", json!({ "variablesReference": globals_ref }));
        let glob_resp = wait_for_response(&mut client_r, seq, &mut events);
        let globs = glob_resp["body"]["variables"].as_array().unwrap();
        assert!(
            globs.iter().any(|v| v["name"] == "GLOBAL_COUNTER" && v["value"] == "55"),
            "expected live mutated GLOBAL_COUNTER=55, got: {globs:#?}"
        );
        seq += 1;

        // 11. evaluate live expressions: `src.power`, `before + amount`, `GLOBAL_COUNTER`, and macro `DOUBLE_VAL(amount)`!
        for (expr, expected) in [
            ("src.power", "42"),
            ("before + amount", "50"),
            ("GLOBAL_COUNTER", "55"),
            ("DOUBLE_VAL(amount)", "16"),
        ] {
            send_req(
                &mut client_w,
                seq,
                "evaluate",
                json!({ "expression": expr, "frameId": top_frame_id }),
            );
            let ev_resp = wait_for_response(&mut client_r, seq, &mut events);
            assert_eq!(
                ev_resp["success"],
                json!(true),
                "evaluate `{expr}` failed: {ev_resp}"
            );
            assert_eq!(
                ev_resp["body"]["result"],
                json!(expected),
                "evaluate `{expr}` wrong value: {ev_resp}"
            );
            seq += 1;
        }

        // 12. `next` steps from line 8 -> line 9, and `src.power` is now 50!
        send_req(&mut client_w, seq, "next", json!({ "threadId": 1 }));
        let resp = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(resp["success"], json!(true));
        seq += 1;
        let step_stopped = wait_for_event(&mut client_r, "stopped", &mut events);
        assert_eq!(step_stopped["body"]["reason"], json!("step"));

        send_req(&mut client_w, seq, "stackTrace", json!({ "threadId": 1 }));
        let st2 = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(st2["body"]["stackFrames"][0]["line"], json!(9));
        let f2_id = st2["body"]["stackFrames"][0]["id"].as_u64().unwrap();
        seq += 1;

        send_req(
            &mut client_w,
            seq,
            "evaluate",
            json!({ "expression": "power", "frameId": f2_id }),
        );
        let ev2 = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(ev2["body"]["result"], json!("50"));
        seq += 1;

        // 13. `continue` hits function breakpoint `/datum/reactor/proc/finish`!
        send_req(&mut client_w, seq, "continue", json!({ "threadId": 1 }));
        let resp = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(resp["success"], json!(true));
        seq += 1;
        let fn_stopped = wait_for_event(&mut client_r, "stopped", &mut events);
        assert_eq!(fn_stopped["body"]["reason"], json!("function breakpoint"));

        // 14. disconnect cleanly
        send_req(&mut client_w, seq, "disconnect", json!({}));
        let _ = wait_for_response(&mut client_r, seq, &mut events);
        drop(client_r);
        drop(client_w);
        let _ = server_thread.join();
    }

    #[test]
    fn live_dap_round2_single_line_loop_macro_cond_eval_writeback_and_fn_validation() {
        let Some(dmrun_bin) = find_built_dmrun_binary() else {
            eprintln!("skipping Round 2 live DAP test: dmrun binary not built yet");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("loop_dap.dme");
        let src = concat!(
            "#define HALF_LIMIT 3\n",                           // line 1
            "/datum/loop_test/proc/run_loop()\n",                // line 2
            "\tvar/total = 0\n",                                 // line 3
            "\tfor(var/i = 1; i <= 5; i++) total += i\n",        // line 4
            "\treturn finish(total)\n",                          // line 5
            "/datum/loop_test/proc/finish(val)\n",               // line 6
            "\treturn val\n",                                    // line 7
            "/world/New()\n",                                    // line 8
            "\tvar/datum/loop_test/L = new\n",                   // line 9
            "\tvar/out = L.run_loop()\n",                        // line 10
            "\tworld.log << \"OUT=[out]\"\n",                    // line 11
            "\treturn ..()\n",                                   // line 12
        );
        std::fs::write(&dme, src).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_thread = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut srv = DapServer::new(sock);
            let _ = srv.run(&mut reader);
        });

        let mut client_w = TcpStream::connect(addr).unwrap();
        client_w.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut client_r = BufReader::new(client_w.try_clone().unwrap());
        let mut events = Vec::new();
        let mut seq = 1u64;

        send_req(&mut client_w, seq, "initialize", json!({ "adapterID": "dmrun" }));
        assert_eq!(wait_for_response(&mut client_r, seq, &mut events)["success"], json!(true));
        seq += 1;

        send_req(
            &mut client_w,
            seq,
            "launch",
            json!({
                "dme": dme.display().to_string(),
                "dmrunPath": dmrun_bin.display().to_string(),
                "headless": true,
                "ticks": 2,
                "stopOnEntry": false
            }),
        );
        assert_eq!(wait_for_response(&mut client_r, seq, &mut events)["success"], json!(true));
        seq += 1;

        // Conditional + hitCondition breakpoint on single-line loop body (line 4):
        // condition uses macro HALF_LIMIT (3) and hitCondition "2" -> must stop on 2nd matching iteration (i == 4)!
        send_req(
            &mut client_w,
            seq,
            "setBreakpoints",
            json!({
                "source": { "path": dme.display().to_string() },
                "breakpoints": [{
                    "line": 4,
                    "condition": "i >= HALF_LIMIT",
                    "hitCondition": "2",
                    "logMessage": "loop i={i} lim={HALF_LIMIT}"
                }]
            }),
        );
        let bp_resp = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(bp_resp["body"]["breakpoints"][0]["verified"], json!(true));

        // Now switch to non-logpoint conditional + hitCondition BP on line 4 so VM pauses on i==4.
        seq += 1;
        send_req(
            &mut client_w,
            seq,
            "setBreakpoints",
            json!({
                "source": { "path": dme.display().to_string() },
                "breakpoints": [{
                    "line": 4,
                    "condition": "i >= HALF_LIMIT",
                    "hitCondition": "2"
                }]
            }),
        );
        let bp_resp2 = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(bp_resp2["body"]["breakpoints"][0]["verified"], json!(true));
        seq += 1;

        // Function breakpoints: valid `/type/proc/name` verified=true, bogus verified=false!
        send_req(
            &mut client_w,
            seq,
            "setFunctionBreakpoints",
            json!({
                "breakpoints": [
                    { "name": "/datum/loop_test/proc/finish" },
                    { "name": "/datum/loop_test/proc/nonexistent_proc" }
                ]
            }),
        );
        let fbp_resp = wait_for_response(&mut client_r, seq, &mut events);
        let fbps = fbp_resp["body"]["breakpoints"].as_array().unwrap();
        assert_eq!(fbps[0]["verified"], json!(true), "valid /type/proc/name failed: {fbps:#?}");
        assert_eq!(fbps[1]["verified"], json!(false), "nonexistent proc must be unverified: {fbps:#?}");
        seq += 1;

        send_req(&mut client_w, seq, "configurationDone", json!({}));
        assert_eq!(wait_for_response(&mut client_r, seq, &mut events)["success"], json!(true));
        seq += 1;

        // Must stop on line 4 at i == 4 (1st matching hit is i==3, 2nd matching hit is i==4)!
        let stopped = wait_for_event(&mut client_r, "stopped", &mut events);
        assert_eq!(stopped["body"]["reason"], json!("breakpoint"), "stopped: {stopped}");

        send_req(&mut client_w, seq, "evaluate", json!({ "expression": "i", "frameId": 1 }));
        let ev_i = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(ev_i["body"]["result"], json!("4"), "expected i==4 on 2nd hit of i>=HALF_LIMIT: {ev_i}");
        seq += 1;

        // Mutate live local `total = 999` and verify persistence!
        send_req(&mut client_w, seq, "evaluate", json!({ "expression": "total = 999", "frameId": 1 }));
        let ev_set = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(ev_set["success"], json!(true), "set total failed: {ev_set}");
        seq += 1;

        send_req(&mut client_w, seq, "evaluate", json!({ "expression": "total", "frameId": 1 }));
        let ev_read = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(ev_read["body"]["result"], json!("999"), "evaluate local write did not persist: {ev_read}");
        seq += 1;

        // Continue -> hits `/datum/loop_test/proc/finish` with `val == 1008` (999 + 4 + 5)!
        send_req(&mut client_w, seq, "continue", json!({ "threadId": 1 }));
        assert_eq!(wait_for_response(&mut client_r, seq, &mut events)["success"], json!(true));
        seq += 1;
        let fn_stopped = wait_for_event(&mut client_r, "stopped", &mut events);
        assert_eq!(fn_stopped["body"]["reason"], json!("function breakpoint"));

        send_req(&mut client_w, seq, "evaluate", json!({ "expression": "val", "frameId": 1 }));
        let ev_val = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(ev_val["body"]["result"], json!("1008"), "mutated total should propagate to finish(val): {ev_val}");
        seq += 1;

        // Continue to exit, then verify `stackTrace` returns error (not fake /world/New)!
        send_req(&mut client_w, seq, "continue", json!({ "threadId": 1 }));
        assert_eq!(wait_for_response(&mut client_r, seq, &mut events)["success"], json!(true));
        seq += 1;
        let _ = wait_for_event(&mut client_r, "terminated", &mut events);

        send_req(&mut client_w, seq, "stackTrace", json!({ "threadId": 1 }));
        let post_st = wait_for_response(&mut client_r, seq, &mut events);
        assert_eq!(post_st["success"], json!(false), "exited session must error on stackTrace: {post_st}");
        seq += 1;

        send_req(&mut client_w, seq, "disconnect", json!({}));
        let _ = wait_for_response(&mut client_r, seq, &mut events);
        drop(client_r);
        drop(client_w);
        let _ = server_thread.join();
    }
}
