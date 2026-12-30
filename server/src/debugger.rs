//! Live interactive VM debugger for `dmrun-dap` (Debug Adapter Protocol).
//!
//! Activated ONLY when `DMRUN_DAP_ADDR` is set in the environment. When unset,
//! `Vm::debugger` is `None` and normal execution incurs zero allocations and a
//! single untaken branch per statement.
//!
//! Wire protocol: newline-delimited JSON objects over localhost TCP between
//! `dmrun` (client) and `dmrun-dap` (server).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use dm::ast::Expression;
use dm::{FileId, Location};
use serde_json::{json, Value};

use crate::interp::{err, Frame, RtResult, Vm};
use crate::value::{ListRef, ObjId, Value as DmValue};

#[derive(Debug, Clone)]
struct SourceBreakpoint {
    id: u64,
    line: u32,
    condition: Option<String>,
    hit_condition: Option<String>,
    log_message: Option<String>,
    hits: u64,
}

#[derive(Debug, Clone)]
enum StepMode {
    None,
    StepIn {
        start_file: FileId,
        start_line: u32,
    },
    Next {
        target_depth: usize,
        start_file: FileId,
        start_line: u32,
    },
    StepOut {
        target_depth: usize,
    },
}

struct SharedControl {
    ready: bool,
    disconnected: bool,
    terminate: bool,
    stop_on_entry: bool,
    source_breakpoints: HashMap<PathBuf, Vec<SourceBreakpoint>>,
    function_breakpoints: Vec<String>,
    pending_cmds: VecDeque<Value>,
}

enum VarHandle {
    ScopeLocals { frame_idx: usize },
    ScopeGlobals,
    ObjectRef(ObjId),
    List(ListRef),
}

pub(crate) struct VmDebugger {
    control: Arc<Mutex<SharedControl>>,
    cv: Arc<Condvar>,
    pause_requested: Arc<AtomicBool>,
    writer: Arc<Mutex<TcpStream>>,
    file_path_cache: HashMap<FileId, PathBuf>,
    step_mode: StepMode,
    pending_fn_stop: Option<String>,
    stopped_on_entry: bool,
    last_stmt_loc: Option<(FileId, u32, usize)>,
    next_var_ref: u64,
    var_handles: HashMap<u64, VarHandle>,
}

impl VmDebugger {
    /// Connect to `dmrun-dap` if `DMRUN_DAP_ADDR` is configured.
    pub(crate) fn connect_from_env() -> Option<Box<Self>> {
        let addr = crate::settings::env_var("DMRUN_DAP_ADDR").ok()?;
        let addr = addr.trim();
        if addr.is_empty() {
            return None;
        }
        let stream = match TcpStream::connect(addr) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[dmrun-debug] failed to connect to DAP controller at {addr}: {e}");
                return None;
            }
        };
        let _ = stream.set_nodelay(true);
        let reader_stream = stream.try_clone().ok()?;
        let writer = Arc::new(Mutex::new(stream));

        let control = Arc::new(Mutex::new(SharedControl {
            ready: false,
            disconnected: false,
            terminate: false,
            stop_on_entry: false,
            source_breakpoints: HashMap::new(),
            function_breakpoints: Vec::new(),
            pending_cmds: VecDeque::new(),
        }));
        let cv = Arc::new(Condvar::new());
        let pause_requested = Arc::new(AtomicBool::new(false));

        let r_ctrl = Arc::clone(&control);
        let r_cv = Arc::clone(&cv);
        let r_pause = Arc::clone(&pause_requested);
        let r_writer = Arc::clone(&writer);

        thread::spawn(move || {
            let mut br = BufReader::new(reader_stream);
            let mut line = String::new();
            loop {
                line.clear();
                match br.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let mut c = r_ctrl.lock().unwrap_or_else(|e| e.into_inner());
                        c.disconnected = true;
                        c.ready = true;
                        r_cv.notify_all();
                        break;
                    }
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        let cmd = msg.get("cmd").and_then(Value::as_str).unwrap_or("");
                        let seq = msg.get("seq").and_then(Value::as_u64).unwrap_or(0);
                        match cmd {
                            "set_breakpoints" => {
                                if let Some(raw_file) = msg.get("file").and_then(Value::as_str) {
                                    let canon = normalize_debug_path(Path::new(raw_file));
                                    let bps: Vec<SourceBreakpoint> = msg
                                        .get("breakpoints")
                                        .and_then(Value::as_array)
                                        .map(|arr| {
                                            arr.iter()
                                                .filter_map(|bp| {
                                                    let line = bp.get("line").and_then(Value::as_u64)? as u32;
                                                    let id = bp.get("id").and_then(Value::as_u64).unwrap_or(line as u64);
                                                    let opt_s = |k: &str| {
                                                        bp.get(k)
                                                            .and_then(Value::as_str)
                                                            .map(str::trim)
                                                            .filter(|s| !s.is_empty())
                                                            .map(str::to_owned)
                                                    };
                                                    Some(SourceBreakpoint {
                                                        id,
                                                        line,
                                                        condition: opt_s("condition"),
                                                        hit_condition: opt_s("hitCondition")
                                                            .or_else(|| opt_s("hit_condition")),
                                                        log_message: opt_s("logMessage")
                                                            .or_else(|| opt_s("log_message")),
                                                        hits: 0,
                                                    })
                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let mut c = r_ctrl.lock().unwrap_or_else(|e| e.into_inner());
                                    if bps.is_empty() {
                                        c.source_breakpoints.remove(&canon);
                                    } else {
                                        c.source_breakpoints.insert(canon, bps);
                                    }
                                }
                                send_json(&r_writer, &json!({ "resp": "set_breakpoints", "seq": seq, "ok": true }));
                            }
                            "set_function_breakpoints" => {
                                let names: Vec<String> = msg
                                    .get("names")
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|v| v.as_str().map(str::to_owned))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                {
                                    let mut c = r_ctrl.lock().unwrap_or_else(|e| e.into_inner());
                                    c.function_breakpoints = names;
                                }
                                send_json(&r_writer, &json!({ "resp": "set_function_breakpoints", "seq": seq, "ok": true }));
                            }
                            "start" => {
                                let stop_on_entry = msg
                                    .get("stop_on_entry")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                {
                                    let mut c = r_ctrl.lock().unwrap_or_else(|e| e.into_inner());
                                    c.stop_on_entry = stop_on_entry;
                                    c.ready = true;
                                }
                                r_cv.notify_all();
                                send_json(&r_writer, &json!({ "resp": "start", "seq": seq, "ok": true }));
                            }
                            "pause" => {
                                r_pause.store(true, Ordering::Release);
                                send_json(&r_writer, &json!({ "resp": "pause", "seq": seq, "ok": true }));
                            }
                            "terminate" => {
                                {
                                    let mut c = r_ctrl.lock().unwrap_or_else(|e| e.into_inner());
                                    c.terminate = true;
                                    c.ready = true;
                                    c.pending_cmds.push_back(msg);
                                }
                                r_pause.store(true, Ordering::Release);
                                r_cv.notify_all();
                            }
                            _ => {
                                let mut c = r_ctrl.lock().unwrap_or_else(|e| e.into_inner());
                                c.pending_cmds.push_back(msg);
                                r_cv.notify_all();
                            }
                        }
                    }
                }
            }
        });

        send_json(&writer, &json!({ "event": "attached", "pid": std::process::id() }));

        let dbg = Box::new(Self {
            control,
            cv,
            pause_requested,
            writer,
            file_path_cache: HashMap::new(),
            step_mode: StepMode::None,
            pending_fn_stop: None,
            stopped_on_entry: false,
            last_stmt_loc: None,
            next_var_ref: 100,
            var_handles: HashMap::new(),
        });
        dbg.wait_for_start();
        Some(dbg)
    }

    fn wait_for_start(&self) {
        let mut c = self.control.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !c.ready && !c.disconnected {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            let (guard, _) = self.cv.wait_timeout(c, rem).unwrap_or_else(|e| e.into_inner());
            c = guard;
        }
    }

    fn resolve_file(&mut self, vm: &Vm, file_id: FileId) -> Option<PathBuf> {
        if !file_id.is_valid_source() {
            return None;
        }
        if let Some(cached) = self.file_path_cache.get(&file_id) {
            return Some(cached.clone());
        }
        let raw = vm.ctx.file_path(file_id).to_path_buf();
        let full = if raw.is_absolute() {
            normalize_debug_path(&raw)
        } else {
            normalize_debug_path(&vm.rsc_root.join(&raw))
        };
        self.file_path_cache.insert(file_id, full.clone());
        Some(full)
    }

    pub(crate) fn clear_last_stmt_loc(&mut self) {
        self.last_stmt_loc = None;
    }

    pub(crate) fn on_proc_enter(&mut self, vm: &Vm, ty: dm::objtree::NodeIndex, pname: &str) {
        let c = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if c.function_breakpoints.is_empty() {
            return;
        }
        let full_proc = {
            let tp = vm.type_path(ty).trim_end_matches('/');
            if tp.is_empty() {
                format!("/{pname}")
            } else {
                format!("{tp}/{pname}")
            }
        };
        for raw_pat in &c.function_breakpoints {
            let pat = raw_pat
                .trim()
                .replace("/proc/", "/")
                .replace("/verb/", "/");
            let pat = pat.as_str();
            if pat == pname
                || full_proc == pat
                || full_proc.ends_with(&format!("/{pat}"))
                || full_proc.contains(pat)
            {
                self.pending_fn_stop = Some(full_proc);
                break;
            }
        }
    }

    pub(crate) fn on_before_stmt(&mut self, vm: &mut Vm, f: &mut Frame, loc: Location) -> RtResult<()> {
        f.cold_mut().current_loc = Some(loc);

        if loc.is_builtins() || loc.line == 0 {
            return Ok(());
        }

        let depth = vm.frame_stack.len();
        let same_line_repeat = self.last_stmt_loc == Some((loc.file, loc.line, depth));
        self.last_stmt_loc = Some((loc.file, loc.line, depth));

        // 1. Check terminate
        {
            let c = self.control.lock().unwrap_or_else(|e| e.into_inner());
            if c.terminate {
                return err("debug session terminated");
            }
        }

        let mut stop_reason: Option<&'static str> = None;
        let mut hit_bp_ids: Vec<u64> = Vec::new();

        // 2. Check stop_on_entry (once on first user statement)
        if !self.stopped_on_entry {
            let want = {
                let c = self.control.lock().unwrap_or_else(|e| e.into_inner());
                c.stop_on_entry
            };
            self.stopped_on_entry = true;
            if want {
                stop_reason = Some("entry");
            }
        }

        // 3. Check async pause request
        if stop_reason.is_none() && self.pause_requested.swap(false, Ordering::AcqRel) {
            stop_reason = Some("pause");
        }

        // 4. Check pending function breakpoint (pauses on first statement of matched proc)
        if stop_reason.is_none() && self.pending_fn_stop.take().is_some() {
            stop_reason = Some("function breakpoint");
        }

        // 5. Check active stepping mode (`next`, `stepIn`, `stepOut`)
        if stop_reason.is_none() {
            let stepped = match self.step_mode {
                StepMode::None => false,
                StepMode::StepIn { start_file, start_line } => {
                    loc.file != start_file || loc.line != start_line
                }
                StepMode::Next { target_depth, start_file, start_line } => {
                    depth < target_depth
                        || (depth == target_depth && (loc.file != start_file || loc.line != start_line))
                }
                StepMode::StepOut { target_depth } => depth < target_depth,
            };
            if stepped {
                self.step_mode = StepMode::None;
                stop_reason = Some("step");
            }
        }

        // 6. Check source line breakpoints (skipping back-to-back sub-statements on the exact same line)
        if !same_line_repeat {
            if let Some(canon_file) = self.resolve_file(vm, loc.file) {
                let candidates: Vec<SourceBreakpoint> = {
                    let c = self.control.lock().unwrap_or_else(|e| e.into_inner());
                    c.source_breakpoints
                        .get(&canon_file)
                        .map(|bps| bps.iter().filter(|bp| bp.line == loc.line).cloned().collect())
                        .unwrap_or_default()
                };

                for bp in candidates {
                    // Evaluate condition FIRST (standard DAP/GDB semantics: hit count only increments
                    // on condition-matching hits!).
                    if let Some(ref cond) = bp.condition {
                        match eval_expr_in_frame(vm, &mut f.clone(), cond) {
                            Ok(val) if val.truthy() => {}
                            Ok(_) => continue,
                            Err(e) => {
                                send_json(
                                    &self.writer,
                                    &json!({
                                        "event": "logpoint",
                                        "message": format!("[condition error on line {}] `{cond}`: {e}", bp.line)
                                    }),
                                );
                                continue;
                            }
                        }
                    }
                    // Increment hit count after condition matches.
                    let cur_hits = {
                        let mut c = self.control.lock().unwrap_or_else(|e| e.into_inner());
                        let mut h = bp.hits + 1;
                        if let Some(bps) = c.source_breakpoints.get_mut(&canon_file) {
                            if let Some(slot) = bps.iter_mut().find(|x| x.id == bp.id) {
                                slot.hits += 1;
                                h = slot.hits;
                            }
                        }
                        h
                    };
                    if let Some(ref hc) = bp.hit_condition {
                        if !eval_hit_condition(hc, cur_hits) {
                            continue;
                        }
                    }
                    if let Some(ref log_tpl) = bp.log_message {
                        let rendered = interpolate_logpoint(vm, f, log_tpl, cur_hits);
                        send_json(
                            &self.writer,
                            &json!({ "event": "logpoint", "message": rendered }),
                        );
                        continue;
                    }
                    hit_bp_ids.push(bp.id);
                    if stop_reason.is_none() {
                        stop_reason = Some("breakpoint");
                    }
                }
            }
        }

        let Some(reason) = stop_reason else {
            return Ok(());
        };

        self.enter_pause_loop(vm, f, loc, reason, hit_bp_ids)
    }

    fn enter_pause_loop(
        &mut self,
        vm: &mut Vm,
        active_frame: &mut Frame,
        loc: Location,
        reason: &str,
        hit_bp_ids: Vec<u64>,
    ) -> RtResult<()> {
        self.step_mode = StepMode::None;
        self.var_handles.clear();
        self.next_var_ref = 100;

        let file_str = self
            .resolve_file(vm, loc.file)
            .map(|p| p.display().to_string());
        let proc_name = active_frame
            .proc
            .map(|(ty, _, name)| format!("{}/{name}", vm.type_path(ty)))
            .unwrap_or_else(|| "/world".to_owned());

        send_json(
            &self.writer,
            &json!({
                "event": "stopped",
                "reason": reason,
                "hit_breakpoint_ids": hit_bp_ids,
                "file": file_str,
                "line": loc.line,
                "column": loc.column.max(1),
                "proc": proc_name,
            }),
        );

        let cur_depth = vm.frame_stack.len();

        loop {
            let next_cmd = {
                let mut c = self.control.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(cmd) = c.pending_cmds.pop_front() {
                        break Some(cmd);
                    }
                    if c.terminate || c.disconnected {
                        break None;
                    }
                    c = self.cv.wait(c).unwrap_or_else(|e| e.into_inner());
                }
            };

            let Some(msg) = next_cmd else {
                let term = self.control.lock().unwrap_or_else(|e| e.into_inner()).terminate;
                if term {
                    return err("debug session terminated");
                }
                return Ok(());
            };

            let cmd = msg.get("cmd").and_then(Value::as_str).unwrap_or("");
            let seq = msg.get("seq").and_then(Value::as_u64).unwrap_or(0);

            match cmd {
                "continue" => {
                    self.var_handles.clear();
                    send_json(&self.writer, &json!({ "resp": "continue", "seq": seq, "ok": true }));
                    return Ok(());
                }
                "next" => {
                    self.var_handles.clear();
                    self.step_mode = StepMode::Next {
                        target_depth: cur_depth,
                        start_file: loc.file,
                        start_line: loc.line,
                    };
                    send_json(&self.writer, &json!({ "resp": "next", "seq": seq, "ok": true }));
                    return Ok(());
                }
                "step_in" => {
                    self.var_handles.clear();
                    self.step_mode = StepMode::StepIn {
                        start_file: loc.file,
                        start_line: loc.line,
                    };
                    send_json(&self.writer, &json!({ "resp": "step_in", "seq": seq, "ok": true }));
                    return Ok(());
                }
                "step_out" => {
                    self.var_handles.clear();
                    self.step_mode = StepMode::StepOut {
                        target_depth: cur_depth,
                    };
                    send_json(&self.writer, &json!({ "resp": "step_out", "seq": seq, "ok": true }));
                    return Ok(());
                }
                "terminate" => {
                    self.var_handles.clear();
                    send_json(&self.writer, &json!({ "resp": "terminate", "seq": seq, "ok": true }));
                    return err("debug session terminated");
                }
                "stack_trace" => {
                    let frames = self.build_stack_frames(vm, active_frame, loc);
                    send_json(
                        &self.writer,
                        &json!({ "resp": "stack_trace", "seq": seq, "ok": true, "frames": frames }),
                    );
                }
                "scopes" => {
                    let frame_id = msg.get("frame_id").and_then(Value::as_u64).unwrap_or(1) as usize;
                    let frame_idx = frame_id.saturating_sub(1);
                    let max_frames = vm.frame_stack.len().max(1);
                    if frame_id == 0 || frame_idx >= max_frames {
                        send_json(
                            &self.writer,
                            &json!({
                                "resp": "scopes",
                                "seq": seq,
                                "ok": false,
                                "error": format!("frame_id {frame_id} out of range (stack depth {max_frames})")
                            }),
                        );
                        continue;
                    }
                    let locals_ref = self.alloc_handle(VarHandle::ScopeLocals { frame_idx });
                    let globals_ref = self.alloc_handle(VarHandle::ScopeGlobals);
                    send_json(
                        &self.writer,
                        &json!({
                            "resp": "scopes",
                            "seq": seq,
                            "ok": true,
                            "scopes": [
                                { "name": "Locals & Arguments", "variablesReference": locals_ref, "expensive": false },
                                { "name": "World Globals", "variablesReference": globals_ref, "expensive": false }
                            ]
                        }),
                    );
                }
                "variables" => {
                    let vref = msg
                        .get("variables_reference")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let vars = self.expand_variables(vm, active_frame, vref);
                    send_json(
                        &self.writer,
                        &json!({ "resp": "variables", "seq": seq, "ok": true, "variables": vars }),
                    );
                }
                "evaluate" => {
                    let expr_str = msg
                        .get("expression")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let frame_id = msg.get("frame_id").and_then(Value::as_u64).unwrap_or(1) as usize;
                    let frame_idx = frame_id.saturating_sub(1);
                    let max_frames = vm.frame_stack.len().max(1);
                    if frame_id == 0 || frame_idx >= max_frames {
                        send_json(
                            &self.writer,
                            &json!({
                                "resp": "evaluate",
                                "seq": seq,
                                "ok": false,
                                "error": format!("frame_id {frame_id} out of range (stack depth {max_frames})"),
                            }),
                        );
                        continue;
                    }
                    let mut target_frame = self.snapshot_frame_at(vm, active_frame, frame_idx);
                    match eval_expr_in_frame(vm, &mut target_frame, expr_str) {
                        Ok(val) => {
                            // Persist any local-variable or `.` mutations back to the live paused frame!
                            self.commit_frame_writes(vm, active_frame, frame_idx, &target_frame);
                            let (rendered, ty_str, vref) = self.format_var_value(vm, &val);
                            send_json(
                                &self.writer,
                                &json!({
                                    "resp": "evaluate",
                                    "seq": seq,
                                    "ok": true,
                                    "result": rendered,
                                    "type": ty_str,
                                    "variablesReference": vref,
                                }),
                            );
                        }
                        Err(e) => {
                            send_json(
                                &self.writer,
                                &json!({
                                    "resp": "evaluate",
                                    "seq": seq,
                                    "ok": false,
                                    "error": e,
                                }),
                            );
                        }
                    }
                }
                _ => {
                    send_json(
                        &self.writer,
                        &json!({ "resp": cmd, "seq": seq, "ok": false, "error": format!("unknown debug cmd '{cmd}'") }),
                    );
                }
            }
        }
    }

    fn alloc_handle(&mut self, handle: VarHandle) -> u64 {
        let id = self.next_var_ref;
        self.next_var_ref += 1;
        self.var_handles.insert(id, handle);
        id
    }

    fn build_stack_frames(&mut self, vm: &Vm, active_frame: &Frame, active_loc: Location) -> Vec<Value> {
        let mut out = Vec::new();
        let live_ptrs: Vec<*mut Frame> = vm.frame_stack.iter().map(|lf| lf.ptr).collect();

        // Walk top-down (newest frame = id 1).
        for (rev_idx, ptr) in live_ptrs.into_iter().rev().enumerate() {
            // SAFETY: every `LiveFrame` on `vm.frame_stack` is currently live on the active
            // call stack while the VM is paused at a statement boundary.
            let frame: &Frame = if rev_idx == 0 {
                active_frame
            } else {
                unsafe { &*ptr }
            };
            let loc = if rev_idx == 0 {
                active_loc
            } else {
                frame
                    .cold()
                    .and_then(|c| c.current_loc)
                    .or_else(|| frame.cold().and_then(|c| c.proc_version).map(|pv| pv.location))
                    .unwrap_or_else(Location::builtins)
            };
            let name = match frame.proc {
                Some((ty, _, pname)) => {
                    let tp = vm.type_path(ty);
                    if tp.is_empty() || tp == "/" {
                        format!("/proc/{pname}")
                    } else {
                        format!("{tp}/{pname}")
                    }
                }
                None => "(spawn)".to_owned(),
            };
            let source_path = self.resolve_file(vm, loc.file);
            let mut obj = json!({
                "id": rev_idx + 1,
                "name": name,
                "line": loc.line.max(1),
                "column": (loc.column as u32).max(1),
            });
            if let Some(sp) = source_path {
                obj["source"] = json!({
                    "name": sp.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                    "path": sp.display().to_string(),
                });
            }
            out.push(obj);
        }

        if out.is_empty() {
            let source_path = self.resolve_file(vm, active_loc.file);
            let mut obj = json!({
                "id": 1,
                "name": "/world/New",
                "line": active_loc.line.max(1),
                "column": (active_loc.column as u32).max(1),
            });
            if let Some(sp) = source_path {
                obj["source"] = json!({
                    "name": sp.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                    "path": sp.display().to_string(),
                });
            }
            out.push(obj);
        }
        out
    }

    fn snapshot_frame_at(&self, vm: &Vm, active_frame: &Frame, rev_idx: usize) -> Frame {
        if rev_idx == 0 {
            return active_frame.clone();
        }
        let len = vm.frame_stack.len();
        if rev_idx < len {
            let ptr = vm.frame_stack[len - 1 - rev_idx].ptr;
            // SAFETY: paused on the VM thread; all stacked frames are alive.
            return unsafe { (*ptr).clone() };
        }
        active_frame.clone()
    }

    fn commit_frame_writes(
        &self,
        vm: &mut Vm,
        active_frame: &mut Frame,
        rev_idx: usize,
        updated: &Frame,
    ) {
        let dest: &mut Frame = if rev_idx == 0 {
            active_frame
        } else {
            let len = vm.frame_stack.len();
            if rev_idx < len {
                // SAFETY: paused on the VM thread; all stacked frames are alive and exclusively accessed.
                unsafe { &mut *vm.frame_stack[len - 1 - rev_idx].ptr }
            } else {
                return;
            }
        };
        dest.dot = updated.dot.clone();
        dest.slot_locals = updated.slot_locals.clone();
        if let Some(ucold) = updated.cold() {
            let dcold = dest.cold_mut();
            dcold.locals = ucold.locals.clone();
        }
    }

    fn format_var_value(&mut self, vm: &Vm, val: &DmValue) -> (String, &'static str, u64) {
        match val {
            DmValue::Null => ("null".to_owned(), "null", 0),
            DmValue::Num(n) => {
                let s = if n.fract() == 0.0 && n.abs() < 1e7 {
                    format!("{}", *n as i64)
                } else {
                    format!("{n}")
                };
                (s, "num", 0)
            }
            DmValue::Text(t) => (format!("{:?}", t.flat()), "text", 0),
            DmValue::Path(ty) => (vm.type_path(*ty).to_owned(), "path", 0),
            DmValue::Resource(r) => (format!("'{}'", &**r), "resource", 0),
            DmValue::ProcRef(p) => (format!("{p:?}"), "proc", 0),
            DmValue::Ref(id) => match vm.obj(*id) {
                Some(o) => {
                    let tp = vm.type_path(o.ty);
                    let name = o
                        .vars
                        .get_sym(crate::interp::sym::NAME)
                        .map(|n| vm.flat(n).to_string())
                        .filter(|s| !s.is_empty());
                    let label = match name {
                        Some(n) => format!("#{} {tp} \"{n}\"", id.0),
                        None => format!("#{} {tp}", id.0),
                    };
                    let vref = self.alloc_handle(VarHandle::ObjectRef(*id));
                    (label, "datum", vref)
                }
                None => (format!("#{} (deleted)", id.0), "datum", 0),
            },
            DmValue::List(l) => {
                let len = vm.list_len(l);
                let is_alist = l.borrow().alist;
                let vref = if len > 0 {
                    self.alloc_handle(VarHandle::List(l.clone()))
                } else {
                    0
                };
                if is_alist {
                    (format!("alist({len})"), "alist", vref)
                } else {
                    (format!("list({len})"), "list", vref)
                }
            }
            DmValue::Icon(ic) => (format!("icon({ic:?})"), "icon", 0),
            other => (format!("{other:?}"), "value", 0),
        }
    }

    fn expand_variables(&mut self, vm: &Vm, active_frame: &Frame, vref: u64) -> Vec<Value> {
        let Some(handle) = self.var_handles.get(&vref) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        match handle {
            VarHandle::ScopeLocals { frame_idx } => {
                let frame = self.snapshot_frame_at(vm, active_frame, *frame_idx);
                let (sv, st, sr) = self.format_var_value(vm, &frame.src);
                out.push(json!({ "name": "src", "value": sv, "type": st, "variablesReference": sr }));
                let (uv, ut, ur) = self.format_var_value(vm, &frame.usr);
                out.push(json!({ "name": "usr", "value": uv, "type": ut, "variablesReference": ur }));
                let (dv, dt, dr) = self.format_var_value(vm, &frame.dot);
                out.push(json!({ "name": ". (return)", "value": dv, "type": dt, "variablesReference": dr }));

                if let Some(cold) = frame.cold() {
                    let mut locals: Vec<(String, DmValue)> = cold
                        .locals
                        .iter()
                        .map(|(&sym, v)| (vm.sym_str(sym).to_owned(), v.clone()))
                        .collect();
                    locals.sort_by(|a, b| a.0.cmp(&b.0));
                    for (name, val) in locals {
                        let (vv, vt, vr) = self.format_var_value(vm, &val);
                        out.push(json!({
                            "name": name,
                            "value": vv,
                            "type": vt,
                            "variablesReference": vr
                        }));
                    }
                }
            }
            VarHandle::ScopeGlobals => {
                // Live world properties
                if let Some(world_obj) = vm.obj(vm.world) {
                    if let Some(name_val) = world_obj.vars.get_sym(crate::interp::sym::NAME) {
                        let (vv, vt, vr) = self.format_var_value(vm, name_val);
                        out.push(json!({
                            "name": "world.name",
                            "value": vv,
                            "type": vt,
                            "variablesReference": vr
                        }));
                    }
                }
                out.push(json!({
                    "name": "world.time",
                    "value": format!("{}", vm.time),
                    "type": "num",
                    "variablesReference": 0
                }));
                out.push(json!({
                    "name": "world.maxx / maxy / maxz",
                    "value": format!("{} × {} × {}", vm.maxx, vm.maxy, vm.maxz),
                    "type": "world",
                    "variablesReference": 0
                }));
                let mut globals: Vec<(String, DmValue)> = vm
                    .globals
                    .iter()
                    .map(|(&sym, v)| (vm.sym_str(sym).to_owned(), v.clone()))
                    .collect();
                globals.sort_by(|a, b| a.0.cmp(&b.0));
                for (name, val) in globals.into_iter().take(200) {
                    let (vv, vt, vr) = self.format_var_value(vm, &val);
                    out.push(json!({
                        "name": name,
                        "value": vv,
                        "type": vt,
                        "variablesReference": vr
                    }));
                }
            }
            VarHandle::ObjectRef(oid) => {
                let oid = *oid;
                let Some(obj) = vm.obj(oid) else {
                    return out;
                };
                out.push(json!({
                    "name": "type",
                    "value": vm.type_path(obj.ty),
                    "type": "path",
                    "variablesReference": 0
                }));
                let mut vars: BTreeMap<String, DmValue> = BTreeMap::new();
                for (slot, &s) in obj.vars.defaults.syms.iter().enumerate() {
                    let val = obj.vars.defaults.at(slot);
                    if !matches!(val, DmValue::Null) {
                        vars.insert(vm.sym_str(s).to_owned(), val.clone());
                    }
                }
                for (&s, val) in obj.vars.own.iter() {
                    vars.insert(vm.sym_str(s).to_owned(), val.clone());
                }
                if obj.kind.is_atom() {
                    if let Some(loc_id) = obj.loc {
                        vars.insert("loc".to_owned(), DmValue::Ref(loc_id));
                    }
                }
                for (name, val) in vars.into_iter().take(200) {
                    let (vv, vt, vr) = self.format_var_value(vm, &val);
                    out.push(json!({
                        "name": name,
                        "value": vv,
                        "type": vt,
                        "variablesReference": vr
                    }));
                }
            }
            VarHandle::List(list_ref) => {
                let list_ref = list_ref.clone();
                let items = vm.list_items_vec(&list_ref);
                let assoc_snapshot: Vec<(DmValue, Option<DmValue>)> = {
                    let borrowed = list_ref.borrow();
                    items
                        .iter()
                        .take(150)
                        .map(|k| (k.clone(), borrowed.assoc.get(&k.key()).cloned()))
                        .collect()
                };
                for (idx, (k, assoc_val)) in assoc_snapshot.into_iter().enumerate() {
                    match assoc_val {
                        Some(v) => {
                            let (kv, _, _) = self.format_var_value(vm, &k);
                            let (vv, vt, vr) = self.format_var_value(vm, &v);
                            out.push(json!({
                                "name": format!("[{}] {}", idx + 1, kv),
                                "value": vv,
                                "type": vt,
                                "variablesReference": vr
                            }));
                        }
                        None => {
                            let (vv, vt, vr) = self.format_var_value(vm, &k);
                            out.push(json!({
                                "name": format!("[{}]", idx + 1),
                                "value": vv,
                                "type": vt,
                                "variablesReference": vr
                            }));
                        }
                    }
                }
                if items.len() > 150 {
                    out.push(json!({
                        "name": format!("... ({} more items)", items.len() - 150),
                        "value": format!("total {}", items.len()),
                        "type": "truncated",
                        "variablesReference": 0
                    }));
                }
            }
        }
        out
    }
}

fn send_json(writer: &Arc<Mutex<TcpStream>>, value: &Value) {
    if let Ok(mut stream) = writer.lock() {
        if let Ok(line) = serde_json::to_string(value) {
            let _ = stream.write_all(line.as_bytes());
            let _ = stream.write_all(b"\n");
            let _ = stream.flush();
        }
    }
}

fn normalize_debug_path(path: &Path) -> PathBuf {
    let base = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Some(s) = base.to_str() {
        let stripped = s
            .strip_prefix(r"\\?\UNC\")
            .map(|r| format!(r"\\{r}"))
            .or_else(|| s.strip_prefix(r"\\?\").map(str::to_owned));
        if let Some(clean) = stripped {
            return PathBuf::from(clean);
        }
    }
    base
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

/// Evaluate an arbitrary DM expression string directly inside a paused frame!
fn eval_expr_in_frame(vm: &mut Vm, eval_frame: &mut Frame, expr_str: &str) -> Result<DmValue, String> {
    let trimmed = expr_str.trim();
    if trimmed.is_empty() {
        return Err("empty expression".to_owned());
    }
    let ctx = dm::Context::default();
    let fid = ctx.register_file(Path::new("<debug-eval>"));
    let lexer = dm::lexer::Lexer::new(&ctx, fid, trimmed.as_bytes());
    let indents = dm::indents::IndentProcessor::new(&ctx, lexer);
    let parsed: Expression = dm::parser::parse_expression(&ctx, Location::builtins(), indents)
        .map_err(|e| format!("parse error: {}", e.description()))?;

    // Leak only the tiny debug AST expression for `&'static Expression` compatibility
    // (debug eval calls are interactive and few in number).
    let static_expr: &'static Expression = Box::leak(Box::new(parsed));
    let roots = crate::gc::TemporaryRoots::new(vm);
    let res = vm.eval(eval_frame, static_expr);
    drop(roots);
    res.map_err(|e| e.msg)
}

fn interpolate_logpoint(vm: &mut Vm, frame: &Frame, tpl: &str, hits: u64) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('}') {
            let expr = after[..close].trim();
            if expr == "hits" {
                out.push_str(&hits.to_string());
            } else {
                let mut eval_f = frame.clone();
                match eval_expr_in_frame(vm, &mut eval_f, expr) {
                    Ok(v) => out.push_str(&vm.flat(&v)),
                    Err(_) => {
                        out.push('{');
                        out.push_str(expr);
                        out.push('}');
                    }
                }
            }
            rest = &after[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}
