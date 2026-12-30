//! Static proc-body semantic analyzer and SpacemanDMM DreamChecker contract verifier.
//!
//! Runs directly over the parsed `ObjectTree` AST in `WorkspaceIndex` to catch:
//! 1. Undefined global / member proc calls (`undefined-proc`)
//! 2. Undefined `.` / `?.` method calls on statically typed receivers (`undefined-method`)
//! 3. Undefined `.` / `?.` field reads/writes on statically typed receivers (`undefined-var`)
//! 4. Undefined bare identifiers in expressions (`undefined-ident`)
//! 5. Invalid `/proc/foo` or `/type/proc/foo` references (`undefined-proc-ref`)
//! 6. Excess positional arguments to non-variadic user procs (`too-many-args`)
//! 7. SpacemanDMM contracts (`SIGNAL_HANDLER` / `SHOULD_NOT_SLEEP` calling `sleep()`,
//!    `SHOULD_CALL_PARENT(TRUE)` overrides omitting `..()`, `SHOULD_NOT_OVERRIDE` / `final/`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use dm::ast::{
    AssignOp, Case, Expression, Follow, PathOp, PropertyAccessKind, Spanned, Statement, Term,
    LOOP_KEY, LOOP_VALUE,
};
use dm::objtree::{ProcRef, ProcReturnType, ProcValue, TypeRef};
use dm::{FileId, Location};
use serde_json::{json, Value};

use crate::workspace::{block_calls_parent, WorkspaceIndex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckSeverity {
    Error,
    Warning,
}

impl CheckSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }

    pub fn lsp_code(self) -> u64 {
        match self {
            Self::Error => 1,
            Self::Warning => 2,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckDiagnostic {
    pub file: PathBuf,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number.
    pub column: u32,
    pub severity: CheckSeverity,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Default, Clone, Copy)]
struct ProcContracts {
    should_not_sleep: bool,
    should_call_parent: bool,
    allow_no_parent: bool,
    should_not_override: bool,
    allow_override: bool,
}

impl WorkspaceIndex {
    /// Run static proc-body and SpacemanDMM DreamChecker checks across all user procs
    /// (optionally narrowed by a relative `file_filter` substring).
    pub fn semantic_diagnostics(&self, file_filter: Option<&str>) -> Vec<CheckDiagnostic> {
        let filter_lc = file_filter
            .map(|s| s.trim().replace('\\', "/").to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let contracts = self.collect_proc_contracts();
        // O(P) precomputation: for every `(type_path, proc_name)`, compute `Option<usize>`:
        // - `None` if ANY definition in its ancestor OR descendant chain is built-in or uses `args`
        // - `Some(max_params)` = maximum parameter count across all definitions in its family.
        // This makes every call-site argument check O(1) instead of scanning all 80k procs!
        let mut proc_family_max: HashMap<(String, String), Option<usize>> = HashMap::new();
        for ty in self.tree.iter_types() {
            for (pname, tp) in &ty.procs {
                let mut local_val: Option<usize> = Some(0);
                for pv in &tp.value {
                    if pv.location.is_builtins()
                        || pv.code.as_deref().is_some_and(block_uses_args_var)
                    {
                        local_val = None;
                        break;
                    }
                    if let Some(m) = local_val.as_mut() {
                        *m = (*m).max(pv.parameters.len());
                    }
                }
                let merge = |map: &mut HashMap<(String, String), Option<usize>>,
                             key: (String, String),
                             val: Option<usize>| {
                    match map.get_mut(&key) {
                        Some(existing) => match (*existing, val) {
                            (None, _) | (_, None) => *existing = None,
                            (Some(a), Some(b)) => *existing = Some(a.max(b)),
                        },
                        None => {
                            map.insert(key, val);
                        }
                    }
                };
                // Merge into self and propagate up to every ancestor that also mentions `pname`
                // (so a base-type call respects wider overrides AND child overrides respect parent params!).
                merge(&mut proc_family_max, (ty.path.clone(), pname.clone()), local_val);
                if !ty.is_root() {
                    let mut cur = ty.parent_type_without_root();
                    while let Some(anc) = cur {
                        if anc.procs.contains_key(pname) {
                            merge(&mut proc_family_max, (anc.path.clone(), pname.clone()), local_val);
                        }
                        cur = anc.parent_type_without_root();
                    }
                }
            }
        }
        // Second quick O(P) pass: propagate ancestor max/variadic info down to child overrides
        // (e.g. `early_process()` overriding `early_process(seconds_per_tick)` or `/atom/Click`).
        let snapshot = proc_family_max.clone();
        for ty in self.tree.iter_types() {
            if ty.is_root() {
                continue;
            }
            for pname in ty.procs.keys() {
                let mut cur = ty.parent_type_without_root();
                let mut merged = snapshot.get(&(ty.path.clone(), pname.clone())).copied().flatten();
                let mut variadic = snapshot.get(&(ty.path.clone(), pname.clone())).is_some_and(Option::is_none);
                while let Some(anc) = cur {
                    if let Some(anc_val) = snapshot.get(&(anc.path.clone(), pname.clone())) {
                        match anc_val {
                            None => {
                                variadic = true;
                                break;
                            }
                            Some(n) => {
                                merged = Some(merged.map_or(*n, |m| m.max(*n)));
                            }
                        }
                    }
                    cur = anc.parent_type_without_root();
                }
                proc_family_max.insert(
                    (ty.path.clone(), pname.clone()),
                    if variadic { None } else { merged },
                );
            }
        }

        // Propagate `SHOULD_CALL_PARENT(TRUE)` and `SHOULD_NOT_OVERRIDE(TRUE)` down inheritance chains.
        let mut out: Vec<CheckDiagnostic> = Vec::new();
        let mut seen: HashSet<(PathBuf, u32, &'static str, String)> = HashSet::new();

        let mut push_diag = |file: PathBuf,
                             loc: Location,
                             severity: CheckSeverity,
                             code: &'static str,
                             message: String| {
            let line = loc.line.max(1);
            let col = (loc.column as u32).max(1);
            if seen.insert((file.clone(), line, code, message.clone())) {
                out.push(CheckDiagnostic {
                    file,
                    line,
                    column: col,
                    severity,
                    code,
                    message,
                });
            }
        };

        for ty in self.tree.iter_types() {
            for (pname, tp) in &ty.procs {
                let decl_final = tp.declaration.as_ref().is_some_and(|d| d.flags.is_final());
                for (val_idx, pv) in tp.value.iter().enumerate() {
                    if pv.location.is_builtins() {
                        continue;
                    }
                    let Some(file_path) = self.location_path(pv.location) else {
                        continue;
                    };
                    if let Some(ref f) = filter_lc {
                        let rel = file_path
                            .strip_prefix(&self.env_dir)
                            .unwrap_or(file_path)
                            .to_string_lossy()
                            .replace('\\', "/")
                            .to_ascii_lowercase();
                        if !rel.contains(f) {
                            continue;
                        }
                    }

                    let own_contract = contracts
                        .get(&(pv.location.file, pv.location.line))
                        .copied()
                        .unwrap_or_default();

                    // Check ancestor contracts (`SHOULD_CALL_PARENT`, `SHOULD_NOT_OVERRIDE`, `final/`).
                    if !ty.is_root() {
                        let is_override = tp.declaration.is_none() || val_idx > 0;
                        if is_override {
                            if let Some((anc_path, anc_contract, anc_final)) =
                                self.find_ancestor_proc_contract(ty, pname, &contracts)
                            {
                                if (anc_final || anc_contract.should_not_override)
                                    && !own_contract.allow_override
                                {
                                    push_diag(
                                        file_path.clone(),
                                        pv.location,
                                        CheckSeverity::Warning,
                                        "should-not-override",
                                        format!(
                                            "proc '{}/{pname}' overrides '{anc_path}/{pname}' which is marked final / SHOULD_NOT_OVERRIDE",
                                            ty.path
                                        ),
                                    );
                                }
                                if anc_contract.should_call_parent && !own_contract.allow_no_parent {
                                    let calls_parent = pv
                                        .code
                                        .as_deref()
                                        .is_some_and(block_calls_parent);
                                    if !calls_parent {
                                        push_diag(
                                            file_path.clone(),
                                            pv.location,
                                            CheckSeverity::Warning,
                                            "missing-parent-call",
                                            format!(
                                                "override '{}/{pname}' omits ..() required by SHOULD_CALL_PARENT on '{anc_path}/{pname}'",
                                                ty.path
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    let _ = decl_final;

                    let Some(block) = pv.code.as_deref() else {
                        continue;
                    };

                    // Check `SIGNAL_HANDLER` / `SHOULD_NOT_SLEEP(TRUE)` contract.
                    if own_contract.should_not_sleep {
                        let mut sleep_locs = Vec::new();
                        collect_blocking_calls_in_block(block, &mut sleep_locs);
                        for (sloc, call_name) in sleep_locs {
                            let loc = if sloc.is_builtins() { pv.location } else { sloc };
                            push_diag(
                                file_path.clone(),
                                loc,
                                CheckSeverity::Warning,
                                "should-not-sleep",
                                format!(
                                    "proc '{}/{pname}' marked SIGNAL_HANDLER / SHOULD_NOT_SLEEP must not call {call_name}()",
                                    ty.path
                                ),
                            );
                        }
                    }

                    // Run AST body semantic checks.
                    let mut checker = ProcBodyChecker {
                        index: self,
                        owner: ty,
                        proc_val: pv,
                        file_path,
                        scopes: vec![HashMap::new()],
                        proc_family_max: &proc_family_max,
                        diags: Vec::new(),
                    };
                    for param in pv.parameters.iter() {
                        let pty = (!param.var_type.type_path.is_empty())
                            .then(|| format!("/{}", param.var_type.type_path.join("/")));
                        checker.scopes[0].insert(param.name.clone(), pty);
                    }
                    for param in pv.parameters.iter() {
                        if let Some(ref def_expr) = param.default {
                            checker.check_expr(def_expr, param.location, false);
                        }
                        if let Some(ref in_expr) = param.in_list {
                            checker.check_expr(in_expr, param.location, false);
                        }
                    }
                    checker.check_block(block);
                    for (loc, sev, code, msg) in checker.diags {
                        let actual_loc = if loc.is_builtins() { pv.location } else { loc };
                        let actual_file = self
                            .location_path(actual_loc)
                            .cloned()
                            .unwrap_or_else(|| file_path.clone());
                        push_diag(actual_file, actual_loc, sev, code, msg);
                    }
                }
            }
        }

        out.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.column.cmp(&b.column))
        });
        out
    }

    /// Return semantic diagnostics grouped by canonical path in LSP Diagnostic JSON format.
    pub fn semantic_diagnostics_lsp_map(&self) -> BTreeMap<PathBuf, Vec<Value>> {
        let mut map: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
        for d in self.semantic_diagnostics(None) {
            let line0 = d.line.saturating_sub(1);
            let col0 = d.column.saturating_sub(1);
            map.entry(d.file).or_default().push(json!({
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
        map
    }

    fn find_ancestor_proc_contract(
        &self,
        ty: TypeRef<'_>,
        proc_name: &str,
        contracts: &HashMap<(FileId, u32), ProcContracts>,
    ) -> Option<(String, ProcContracts, bool)> {
        let mut cur = ty.parent_type_without_root();
        while let Some(anc) = cur {
            if let Some(tp) = anc.procs.get(proc_name) {
                let is_final = tp.declaration.as_ref().is_some_and(|d| d.flags.is_final());
                let mut combined = ProcContracts::default();
                for pv in &tp.value {
                    if let Some(c) = contracts.get(&(pv.location.file, pv.location.line)) {
                        combined.should_not_sleep |= c.should_not_sleep;
                        combined.should_call_parent |= c.should_call_parent;
                        combined.should_not_override |= c.should_not_override;
                    }
                }
                if is_final || combined.should_call_parent || combined.should_not_override {
                    return Some((anc.path.clone(), combined, is_final));
                }
            }
            cur = anc.parent_type_without_root();
        }
        None
    }

    /// Scan files that mention SpacemanDMM contract annotations (`SIGNAL_HANDLER`,
    /// `SHOULD_CALL_PARENT`, `SHOULD_NOT_SLEEP`, `SHOULD_NOT_OVERRIDE`) and map them
    /// onto `(FileId, proc_start_line1)`.
    fn collect_proc_contracts(&self) -> HashMap<(FileId, u32), ProcContracts> {
        let mut map: HashMap<(FileId, u32), ProcContracts> = HashMap::new();

        // 1. Check AST `set SpacemanDMM_*` settings (active when SPACEMAN_DMM is defined).
        for ty in self.tree.iter_types() {
            for tp in ty.procs.values() {
                for pv in &tp.value {
                    if pv.location.is_builtins() {
                        continue;
                    }
                    let Some(block) = pv.code.as_deref() else {
                        continue;
                    };
                    let mut c = ProcContracts::default();
                    for stmt in block {
                        if let Statement::Setting { name, value, .. } = &stmt.elem {
                            let is_true = !matches!(
                                value.as_term(),
                                Some(Term::Int(0)) | Some(Term::Null)
                            );
                            match name.as_str() {
                                "SpacemanDMM_should_not_sleep" => c.should_not_sleep = is_true,
                                "SpacemanDMM_should_call_parent" => {
                                    if is_true {
                                        c.should_call_parent = true;
                                    } else {
                                        c.allow_no_parent = true;
                                    }
                                }
                                "SpacemanDMM_should_not_override" => {
                                    c.should_not_override = is_true
                                }
                                _ => {}
                            }
                        }
                    }
                    if c.should_not_sleep
                        || c.should_call_parent
                        || c.allow_no_parent
                        || c.should_not_override
                    {
                        map.insert((pv.location.file, pv.location.line), c);
                    }
                }
            }
        }

        // 2. Scan raw source for standard SS13 contract macros even when `SPACEMAN_DMM` is undefined.
        for (file_path, ranges) in &self.proc_ranges_by_file {
            let Some(&fid) = self.path_to_file_id.get(file_path) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(file_path) else {
                continue;
            };
            if !text.contains("SIGNAL_HANDLER")
                && !text.contains("SHOULD_CALL_PARENT")
                && !text.contains("SHOULD_NOT_SLEEP")
                && !text.contains("SHOULD_NOT_OVERRIDE")
            {
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            for pr in ranges {
                let start0 = (pr.start_line as usize).saturating_sub(1);
                let end0 = (pr.end_line as usize).min(lines.len());
                if start0 >= end0 {
                    continue;
                }
                // Contract macros appear in the proc prologue (first 12 lines of the proc).
                let scan_end = (start0 + 14).min(end0);
                let entry = map.entry((fid, pr.start_line)).or_default();
                for line in &lines[start0..scan_end] {
                    let code_part = line.split("//").next().unwrap_or("");
                    let tr = code_part.trim();
                    if tr.is_empty() || tr.starts_with("#define") {
                        continue;
                    }
                    if tr == "SIGNAL_HANDLER" || tr.starts_with("SIGNAL_HANDLER ") || tr.starts_with("SIGNAL_HANDLER/") {
                        entry.should_not_sleep = true;
                    }
                    if tr.contains("SHOULD_NOT_SLEEP(TRUE)") || tr.contains("SHOULD_NOT_SLEEP(1)") {
                        entry.should_not_sleep = true;
                    }
                    if tr.contains("SHOULD_CALL_PARENT(TRUE)") || tr.contains("SHOULD_CALL_PARENT(1)") {
                        entry.should_call_parent = true;
                    }
                    if tr.contains("SHOULD_CALL_PARENT(FALSE)") || tr.contains("SHOULD_CALL_PARENT(0)") {
                        entry.allow_no_parent = true;
                    }
                    if tr.contains("SHOULD_NOT_OVERRIDE(TRUE)") || tr.contains("SHOULD_NOT_OVERRIDE(1)") {
                        entry.should_not_override = true;
                    }
                    if tr.contains("SHOULD_NOT_OVERRIDE(FALSE)") || tr.contains("SHOULD_NOT_OVERRIDE(0)") {
                        entry.allow_override = true;
                    }
                }
            }
        }

        map
    }
}

struct ProcBodyChecker<'a> {
    index: &'a WorkspaceIndex,
    owner: TypeRef<'a>,
    proc_val: &'a ProcValue,
    file_path: &'a PathBuf,
    scopes: Vec<HashMap<String, Option<String>>>,
    proc_family_max: &'a HashMap<(String, String), Option<usize>>,
    diags: Vec<(Location, CheckSeverity, &'static str, String)>,
}

impl<'a> ProcBodyChecker<'a> {
    fn define_local(&mut self, name: &str, type_path: &[String]) {
        if matches!(name, LOOP_VALUE | LOOP_KEY) || name.is_empty() {
            return;
        }
        let ty = (!type_path.is_empty()).then(|| format!("/{}", type_path.join("/")));
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_owned(), ty);
        }
    }

    fn lookup_local(&self, name: &str) -> Option<&Option<String>> {
        for scope in self.scopes.iter().rev() {
            if let Some(v) = scope.get(name) {
                return Some(v);
            }
        }
        None
    }

    fn check_block(&mut self, block: &[Spanned<Statement>]) {
        self.scopes.push(HashMap::new());
        for stmt in block {
            self.check_stmt(&stmt.elem, stmt.location);
        }
        self.scopes.pop();
    }

    fn check_stmt(&mut self, stmt: &Statement, loc: Location) {
        match stmt {
            Statement::Expr(e) | Statement::Throw(e) | Statement::Del(e) => {
                self.check_expr(e, loc, false);
            }
            Statement::Return(e) | Statement::Crash(e) => {
                if let Some(expr) = e.as_deref() {
                    self.check_expr(expr, loc, false);
                }
            }
            Statement::Var(v) => {
                self.define_local(v.name.as_str(), &v.var_type.type_path);
                if let Some(ref init) = v.value {
                    self.check_expr(init, loc, false);
                }
            }
            Statement::Vars(vs) => {
                for v in vs.iter() {
                    self.define_local(v.name.as_str(), &v.var_type.type_path);
                    if let Some(ref init) = v.value {
                        self.check_expr(init, loc, false);
                    }
                }
            }
            Statement::While { condition, block } => {
                self.check_expr(condition, loc, false);
                self.check_block(block);
            }
            Statement::DoWhile { block, condition } => {
                self.check_block(block);
                self.check_expr(&condition.elem, condition.location, false);
            }
            Statement::If { arms, else_arm } => {
                for (cond, arm_block) in arms.iter() {
                    self.check_expr(&cond.elem, cond.location, false);
                    self.check_block(arm_block);
                }
                if let Some(else_block) = else_arm.as_deref() {
                    self.check_block(else_block);
                }
            }
            Statement::ForInfinite { block }
            | Statement::Label { block, .. }
            | Statement::Block(block) => {
                self.check_block(block);
            }
            Statement::Spawn { delay, block } => {
                if let Some(d) = delay.as_deref() {
                    self.check_expr(d, loc, false);
                }
                self.check_block(block);
            }
            Statement::ForLoop { init, test, inc, block } => {
                self.scopes.push(HashMap::new());
                if let Some(init_stmt) = init.as_deref() {
                    self.check_stmt(init_stmt, loc);
                }
                if let Some(test_expr) = test.as_deref() {
                    self.check_expr(test_expr, loc, false);
                }
                if let Some(inc_stmt) = inc.as_deref() {
                    self.check_stmt(inc_stmt, loc);
                }
                self.check_block(block);
                self.scopes.pop();
            }
            Statement::ForList(fl) => {
                if let Some(ref in_list) = fl.in_list {
                    self.check_expr(in_list, loc, false);
                }
                self.scopes.push(HashMap::new());
                if let Some(ref vt) = fl.var_type {
                    self.define_local(fl.name.as_str(), &vt.type_path);
                }
                for stmt in fl.block.iter() {
                    self.check_stmt(&stmt.elem, stmt.location);
                }
                self.scopes.pop();
            }
            Statement::ForKeyValue(fkv) => {
                if let Some(ref in_list) = fkv.in_list {
                    self.check_expr(in_list, loc, false);
                }
                self.scopes.push(HashMap::new());
                if let Some(ref vt) = fkv.var_type {
                    self.define_local(fkv.key.as_str(), &vt.type_path);
                    self.define_local(fkv.value.as_str(), &[]);
                }
                for stmt in fkv.block.iter() {
                    self.check_stmt(&stmt.elem, stmt.location);
                }
                self.scopes.pop();
            }
            Statement::ForRange(fr) => {
                self.check_expr(&fr.start, loc, false);
                self.check_expr(&fr.end, loc, false);
                if let Some(ref step) = fr.step {
                    self.check_expr(step, loc, false);
                }
                self.scopes.push(HashMap::new());
                if let Some(ref vt) = fr.var_type {
                    self.define_local(fr.name.as_str(), &vt.type_path);
                }
                for stmt in fr.block.iter() {
                    self.check_stmt(&stmt.elem, stmt.location);
                }
                self.scopes.pop();
            }
            Statement::Switch { input, cases, default } => {
                self.check_expr(input, loc, false);
                for (case_span, case_block) in cases.iter() {
                    for c in case_span.elem.iter() {
                        match c {
                            Case::Exact(e) => {
                                self.check_expr(e, case_span.location, false);
                            }
                            Case::Range(a, b) => {
                                self.check_expr(a, case_span.location, false);
                                self.check_expr(b, case_span.location, false);
                            }
                        }
                    }
                    self.check_block(case_block);
                }
                if let Some(def_block) = default.as_deref() {
                    self.check_block(def_block);
                }
            }
            Statement::TryCatch {
                try_block,
                catch_params,
                catch_block,
            } => {
                self.check_block(try_block);
                self.scopes.push(HashMap::new());
                for p in catch_params.iter() {
                    if let Some(name) = p.last() {
                        let start = usize::from(p.first().is_some_and(|s| s == "var"));
                        let tp = if p.len() > start + 1 {
                            &p[start..p.len() - 1]
                        } else {
                            &[]
                        };
                        self.define_local(name, tp);
                    }
                }
                for stmt in catch_block.iter() {
                    self.check_stmt(&stmt.elem, stmt.location);
                }
                self.scopes.pop();
            }
            Statement::Setting { .. }
            | Statement::Continue(_)
            | Statement::Break(_)
            | Statement::Goto(_) => {}
        }
    }

    /// Check `expr`, returning the statically inferred DM type path if known.
    fn check_expr(&mut self, expr: &Expression, fallback_loc: Location, in_nameof: bool) -> Option<TypeRef<'a>> {
        match expr {
            Expression::Base { term, follow } => {
                let loc = if term.location.is_builtins() {
                    fallback_loc
                } else {
                    term.location
                };
                let (mut cur_ty, mut is_global_scope) =
                    self.check_term(&term.elem, loc, in_nameof, !follow.is_empty());

                for f in follow.iter() {
                    let floc = if f.location.is_builtins() { loc } else { f.location };
                    match &f.elem {
                        Follow::Index(_, idx_expr) => {
                            self.check_expr(idx_expr, floc, false);
                            cur_ty = None;
                            is_global_scope = false;
                        }
                        Follow::Unary(_) => {}
                        Follow::Field(kind, field_name) => {
                            let fname = field_name.as_str();
                            if is_global_scope {
                                is_global_scope = false;
                                let root = self.index.tree.root();
                                if matches!(kind, PropertyAccessKind::Dot | PropertyAccessKind::SafeDot)
                                    && root.get_var_declaration(fname).is_none()
                                    && root.get_value(fname).is_none()
                                    && fname != "vars"
                                {
                                    self.diags.push((
                                        floc,
                                        CheckSeverity::Error,
                                        "undefined-var",
                                        format!("undefined global var '{fname}'"),
                                    ));
                                    cur_ty = None;
                                } else {
                                    cur_ty = root
                                        .get_var_declaration(fname)
                                        .filter(|d| !d.var_type.type_path.is_empty())
                                        .and_then(|d| {
                                            let p = format!("/{}", d.var_type.type_path.join("/"));
                                            self.index.tree.find(&p)
                                        });
                                }
                                continue;
                            }
                            if matches!(kind, PropertyAccessKind::Colon | PropertyAccessKind::SafeColon) {
                                // `:` is explicitly dynamic dispatch in DM.
                                cur_ty = None;
                                continue;
                            }
                            if let Some(ty) = cur_ty {
                                let has_var = ty.get_var_declaration(fname).is_some()
                                    || ty.get_value(fname).is_some()
                                    || matches!(fname, "vars" | "type" | "parent_type" | "tag")
                                    || (matches!(ty.path.as_str(), "/list" | "/alist") && fname == "len");
                                if !has_var && !in_nameof {
                                    self.diags.push((
                                        floc,
                                        CheckSeverity::Error,
                                        "undefined-var",
                                        format!("undefined var '{fname}' on type '{}'", ty.path),
                                    ));
                                    cur_ty = None;
                                } else {
                                    cur_ty = ty
                                        .get_var_declaration(fname)
                                        .filter(|d| !d.var_type.type_path.is_empty())
                                        .and_then(|d| {
                                            let p = format!("/{}", d.var_type.type_path.join("/"));
                                            self.index.tree.find(&p)
                                        });
                                }
                            }
                        }
                        Follow::StaticField(field_name) => {
                            let fname = field_name.as_str();
                            if let Some(ty) = cur_ty {
                                let has_var = ty.get_var_declaration(fname).is_some()
                                    || ty.get_value(fname).is_some();
                                if !has_var && !in_nameof {
                                    self.diags.push((
                                        floc,
                                        CheckSeverity::Error,
                                        "undefined-var",
                                        format!("undefined static var '{fname}' on type '{}'", ty.path),
                                    ));
                                }
                                cur_ty = ty
                                    .get_var_declaration(fname)
                                    .filter(|d| !d.var_type.type_path.is_empty())
                                    .and_then(|d| {
                                        let p = format!("/{}", d.var_type.type_path.join("/"));
                                        self.index.tree.find(&p)
                                    });
                            }
                            is_global_scope = false;
                        }
                        Follow::Call(kind, method_name, args) => {
                            self.check_call_args(args, floc);
                            let mname = method_name.as_str();
                            if is_global_scope {
                                is_global_scope = false;
                                if let Some(pr) = self.index.tree.root().get_proc(mname) {
                                    self.check_arg_count(pr, args, floc, &format!("/proc/{mname}"));
                                    cur_ty = self.proc_return_type(pr);
                                } else if !is_dm_special_call(mname) {
                                    self.diags.push((
                                        floc,
                                        CheckSeverity::Error,
                                        "undefined-proc",
                                        format!("undefined global proc '{mname}()'"),
                                    ));
                                    cur_ty = None;
                                }
                                continue;
                            }
                            if matches!(kind, PropertyAccessKind::Colon | PropertyAccessKind::SafeColon) {
                                cur_ty = None;
                                continue;
                            }
                            if let Some(ty) = cur_ty {
                                if let Some(pr) = ty.get_proc(mname) {
                                    self.check_arg_count(
                                        pr,
                                        args,
                                        floc,
                                        &format!("{}/{mname}", ty.path),
                                    );
                                    cur_ty = self.proc_return_type(pr);
                                } else {
                                    self.diags.push((
                                        floc,
                                        CheckSeverity::Error,
                                        "undefined-method",
                                        format!("undefined proc '{mname}()' on type '{}'", ty.path),
                                    ));
                                    cur_ty = None;
                                }
                            }
                        }
                        Follow::ProcReference(proc_name) => {
                            let pname = proc_name.as_str();
                            if let Some(ty) = cur_ty {
                                if ty.get_proc(pname).is_none() {
                                    self.diags.push((
                                        floc,
                                        CheckSeverity::Error,
                                        "undefined-proc-ref",
                                        format!("undefined proc reference '{}::{pname}'", ty.path),
                                    ));
                                }
                            }
                            cur_ty = None;
                            is_global_scope = false;
                        }
                    }
                }
                cur_ty
            }
            Expression::BinaryOp { lhs, rhs, .. } => {
                self.check_expr(lhs, fallback_loc, false);
                self.check_expr(rhs, fallback_loc, false);
                None
            }
            Expression::AssignOp { lhs, rhs, .. } => {
                self.check_expr(lhs, fallback_loc, false);
                self.check_expr(rhs, fallback_loc, false)
            }
            Expression::TernaryOp { cond, if_, else_ } => {
                self.check_expr(cond, fallback_loc, false);
                let a = self.check_expr(if_, fallback_loc, false);
                let b = self.check_expr(else_, fallback_loc, false);
                a.or(b)
            }
        }
    }

    fn check_call_args(&mut self, args: &[Expression], loc: Location) {
        for arg in args {
            // In DM, keyword arguments (`foo(bar = 1)`) and associative list items (`list(k = v)`)
            // parse as top-level `AssignOp(Assign, Ident(kw), val)`. Check only `rhs`!
            if let Expression::AssignOp {
                op: AssignOp::Assign,
                lhs,
                rhs,
            } = arg
            {
                if matches!(lhs.as_term(), Some(Term::Ident(_))) {
                    self.check_expr(rhs, loc, false);
                    continue;
                }
            }
            self.check_expr(arg, loc, false);
        }
    }

    fn check_term(
        &mut self,
        term: &Term,
        loc: Location,
        in_nameof: bool,
        has_follow: bool,
    ) -> (Option<TypeRef<'a>>, bool) {
        match term {
            Term::Null
            | Term::Int(_)
            | Term::Float(_)
            | Term::String(_)
            | Term::Resource(_)
            | Term::As(_)
            | Term::__PROC__
            | Term::__TYPE__
            | Term::__IMPLIED_TYPE__ => (None, false),

            Term::Ident(ident) => {
                let name = ident.as_str();
                match name {
                    "src" => return (Some(self.owner), false),
                    "world" => return (self.index.tree.find("/world"), false),
                    "usr" => return (self.index.tree.find("/mob"), false),
                    "args" => return (self.index.tree.find("/list"), false),
                    "global" => return (None, true),
                    "null" | "TRUE" | "FALSE" | "vars" | "type" | "parent_type" | "callee"
                    | "caller" | "." | ".." | LOOP_VALUE | LOOP_KEY => return (None, false),
                    _ => {}
                }
                // 1. Local variable / parameter
                if let Some(opt_ty) = self.lookup_local(name) {
                    let ty = opt_ty.as_deref().and_then(|p| self.index.tree.find(p));
                    return (ty, false);
                }
                // 2. Member var on enclosing type
                if !self.owner.is_root() {
                    if let Some(decl) = self.owner.get_var_declaration(name) {
                        let ty = (!decl.var_type.type_path.is_empty())
                            .then(|| format!("/{}", decl.var_type.type_path.join("/")))
                            .and_then(|p| self.index.tree.find(&p));
                        return (ty, false);
                    }
                    if self.owner.get_value(name).is_some() {
                        return (None, false);
                    }
                }
                // 3. Global var / constant on root
                let root = self.index.tree.root();
                if let Some(decl) = root.get_var_declaration(name) {
                    let ty = (!decl.var_type.type_path.is_empty())
                        .then(|| format!("/{}", decl.var_type.type_path.join("/")))
                        .and_then(|p| self.index.tree.find(&p));
                    return (ty, false);
                }
                if root.get_value(name).is_some() {
                    return (None, false);
                }
                // 4. Built-in / top-level type name (e.g. `mob`, `obj`, `client`)
                if let Some(ty) = self.index.tree.find(&format!("/{name}")) {
                    return (Some(ty), false);
                }
                // 5. Inside `nameof(proc_name)` allow proc identifiers too.
                if in_nameof
                    && (self.owner.get_proc(name).is_some() || root.get_proc(name).is_some())
                {
                    return (None, false);
                }
                // 6. Report undefined bare identifier!
                if !has_follow || !is_dm_special_call(name) {
                    self.diags.push((
                        loc,
                        CheckSeverity::Error,
                        "undefined-ident",
                        format!("undefined identifier '{name}'"),
                    ));
                }
                (None, false)
            }

            Term::GlobalIdent(ident) => {
                let name = ident.as_str();
                let root = self.index.tree.root();
                if root.get_var_declaration(name).is_none()
                    && root.get_value(name).is_none()
                    && !in_nameof
                {
                    self.diags.push((
                        loc,
                        CheckSeverity::Error,
                        "undefined-var",
                        format!("undefined global identifier '{name}'"),
                    ));
                }
                let ty = root
                    .get_var_declaration(name)
                    .filter(|d| !d.var_type.type_path.is_empty())
                    .and_then(|d| {
                        let p = format!("/{}", d.var_type.type_path.join("/"));
                        self.index.tree.find(&p)
                    });
                (ty, false)
            }

            Term::Expr(inner) => (self.check_expr(inner, loc, in_nameof), false),

            Term::InterpString(_, parts) => {
                for (expr_opt, _) in parts.iter() {
                    if let Some(e) = expr_opt {
                        self.check_expr(e, loc, false);
                    }
                }
                (None, false)
            }

            Term::Prefab(prefab) => {
                for (_, val) in prefab.vars.iter() {
                    self.check_expr(val, loc, false);
                }
                // Validate absolute `/proc/foo`, `/verb/foo`, `/type/proc/foo`, `/type/verb/foo`
                // references (such as `GLOBAL_PROC_REF(nonexistent)` -> `/proc/nonexistent`).
                let all_slash = prefab.path.iter().all(|(op, _)| *op == PathOp::Slash);
                if all_slash {
                    if let Some(marker_idx) = prefab
                        .path
                        .iter()
                        .position(|(_, seg)| seg == "proc" || seg == "verb")
                    {
                        if let Some((_, proc_name)) = prefab.path.get(marker_idx + 1) {
                            let owner_path = if marker_idx == 0 {
                                String::new()
                            } else {
                                format!(
                                    "/{}",
                                    prefab.path[..marker_idx]
                                        .iter()
                                        .map(|(_, s)| s.as_str())
                                        .collect::<Vec<_>>()
                                        .join("/")
                                )
                            };
                            let owner_ty = if owner_path.is_empty() {
                                Some(self.index.tree.root())
                            } else {
                                self.index.tree.find(&owner_path)
                            };
                            let exists = owner_ty.is_some_and(|t| t.get_proc(proc_name).is_some());
                            if !exists {
                                let rendered: String = prefab
                                    .path
                                    .iter()
                                    .map(|(_, s)| format!("/{s}"))
                                    .collect();
                                self.diags.push((
                                    loc,
                                    CheckSeverity::Error,
                                    "undefined-proc-ref",
                                    format!("undefined proc reference '{rendered}'"),
                                ));
                            }
                        }
                        return (None, false);
                    }
                    // Plain type path (e.g. `/obj/machinery/reactor`) -> return its TypeRef for `Type::foo` follow chains!
                    let full = format!(
                        "/{}",
                        prefab
                            .path
                            .iter()
                            .map(|(_, s)| s.as_str())
                            .collect::<Vec<_>>()
                            .join("/")
                    );
                    return (self.index.tree.find(&full), false);
                }
                (None, false)
            }

            Term::Call(name, args) => {
                let cname = name.as_str();
                if cname == "nameof" && args.len() == 1 {
                    self.check_expr(&args[0], loc, true);
                    return (None, false);
                }
                self.check_call_args(args, loc);
                if cname == "list" {
                    return (self.index.tree.find("/list"), false);
                }
                if cname == "alist" {
                    return (self.index.tree.find("/alist"), false);
                }
                if is_dm_special_call(cname) || cname.starts_with("dmrun_") {
                    return (None, false);
                }
                // Check enclosing type proc first, then global proc on root.
                if !self.owner.is_root() {
                    if let Some(pr) = self.owner.get_proc(cname) {
                        self.check_arg_count(
                            pr,
                            args,
                            loc,
                            &format!("{}/{cname}", self.owner.path),
                        );
                        return (self.proc_return_type(pr), false);
                    }
                }
                if let Some(pr) = self.index.tree.root().get_proc(cname) {
                    self.check_arg_count(pr, args, loc, &format!("/proc/{cname}"));
                    return (self.proc_return_type(pr), false);
                }
                self.diags.push((
                    loc,
                    CheckSeverity::Error,
                    "undefined-proc",
                    format!("undefined proc '{cname}()'"),
                ));
                (None, false)
            }

            Term::GlobalCall(name, args) => {
                let cname = name.as_str();
                self.check_call_args(args, loc);
                if is_dm_special_call(cname) || cname.starts_with("dmrun_") {
                    return (None, false);
                }
                if let Some(pr) = self.index.tree.root().get_proc(cname) {
                    self.check_arg_count(pr, args, loc, &format!("/proc/{cname}"));
                    return (self.proc_return_type(pr), false);
                }
                self.diags.push((
                    loc,
                    CheckSeverity::Error,
                    "undefined-proc",
                    format!("undefined global proc '{cname}()'"),
                ));
                (None, false)
            }

            Term::SelfCall(args) | Term::ParentCall(args) => {
                self.check_call_args(args, loc);
                (None, false)
            }

            Term::List(items) => {
                self.check_call_args(items, loc);
                (self.index.tree.find("/list"), false)
            }

            Term::NewImplicit { args } => {
                if let Some(a) = args.as_deref() {
                    self.check_call_args(a, loc);
                }
                (None, false)
            }

            Term::NewPrefab { prefab, args } => {
                for (_, val) in prefab.vars.iter() {
                    self.check_expr(val, loc, false);
                }
                if let Some(a) = args.as_deref() {
                    self.check_call_args(a, loc);
                }
                let ty = if prefab.path.iter().all(|(op, _)| *op == PathOp::Slash) {
                    let full = format!(
                        "/{}",
                        prefab
                            .path
                            .iter()
                            .map(|(_, s)| s.as_str())
                            .collect::<Vec<_>>()
                            .join("/")
                    );
                    self.index.tree.find(&full)
                } else {
                    None
                };
                (ty, false)
            }

            Term::NewMiniExpr { args, .. } => {
                if let Some(a) = args.as_deref() {
                    self.check_call_args(a, loc);
                }
                (None, false)
            }

            Term::Input { args, in_list, .. } | Term::Locate { args, in_list } => {
                self.check_call_args(args, loc);
                if let Some(e) = in_list.as_deref() {
                    self.check_expr(e, loc, false);
                }
                (None, false)
            }

            Term::Pick(items) => {
                for (w, e) in items.iter() {
                    if let Some(we) = w {
                        self.check_expr(we, loc, false);
                    }
                    self.check_expr(e, loc, false);
                }
                (None, false)
            }

            Term::DynamicCall(callee, args) => {
                self.check_call_args(callee, loc);
                self.check_call_args(args, loc);
                (None, false)
            }

            Term::ExternalCall {
                library,
                function,
                args,
            } => {
                if let Some(lib) = library.as_deref() {
                    self.check_expr(lib, loc, false);
                }
                self.check_expr(function, loc, false);
                self.check_call_args(args, loc);
                (None, false)
            }
        }
    }

    fn proc_return_type(&self, pr: ProcRef<'a>) -> Option<TypeRef<'a>> {
        let decl = pr.get_declaration()?;
        match &decl.return_type {
            ProcReturnType::TypePath(parts) if !parts.is_empty() => {
                let p = format!("/{}", parts.join("/"));
                self.index.tree.find(&p)
            }
            _ => None,
        }
    }

    fn check_arg_count(
        &mut self,
        pr: ProcRef<'a>,
        call_args: &[Expression],
        loc: Location,
        display_name: &str,
    ) {
        if pr.is_builtin() || call_args.is_empty() {
            return;
        }
        // Skip if call passes `arglist(...)`.
        if call_args.iter().any(expr_is_arglist) {
            return;
        }
        let key = (pr.ty().path.clone(), pr.name().to_owned());
        let Some(Some(max_params)) = self.proc_family_max.get(&key) else {
            return;
        };
        if call_args.len() > *max_params {
            let _ = (self.proc_val, self.file_path);
            self.diags.push((
                loc,
                CheckSeverity::Warning,
                "too-many-args",
                format!(
                    "too many arguments to '{display_name}': passed {}, expected at most {max_params}",
                    call_args.len()
                ),
            ));
        }
    }
}

fn is_dm_special_call(name: &str) -> bool {
    matches!(
        name,
        "list"
            | "alist"
            | "newlist"
            | "arglist"
            | "input"
            | "locate"
            | "pick"
            | "typesof"
            | "initial"
            | "issaved"
            | "nameof"
            | "ref"
            | "hascall"
            | "call"
            | "call_ext"
            | "CRASH"
            | "REGEX_QUOTE"
            | "REGEX_QUOTE_REPLACEMENT"
            | "SpacemanDMM_unlint"
            | "assert"
            | "icon"
            | "image"
            | "sound"
            | "matrix"
            | "regex"
            | "filter"
            | "file"
            | "vector"
            | "pixloc"
            | "generator"
            | "mutable_appearance"
            | "savefile"
            | "database"
            | "exception"
            | "text"
            | "sleep"
            | "spawn"
    )
}

fn expr_is_arglist(expr: &Expression) -> bool {
    matches!(expr.as_term(), Some(Term::Call(n, _)) if n.as_str() == "arglist")
}

/// Detect whether a proc body references `args` (making it effectively variadic in DM).
fn block_uses_args_var(block: &[Spanned<Statement>]) -> bool {
    block.iter().any(|s| stmt_uses_args_var(&s.elem))
}

fn stmt_uses_args_var(stmt: &Statement) -> bool {
    match stmt {
        Statement::Expr(e) | Statement::Throw(e) | Statement::Del(e) => expr_uses_args_var(e),
        Statement::Return(e) | Statement::Crash(e) => e.as_deref().is_some_and(expr_uses_args_var),
        Statement::Var(v) => v.value.as_ref().is_some_and(expr_uses_args_var),
        Statement::Vars(vs) => vs.iter().any(|v| v.value.as_ref().is_some_and(expr_uses_args_var)),
        Statement::While { condition, block } => {
            expr_uses_args_var(condition) || block_uses_args_var(block)
        }
        Statement::DoWhile { block, condition } => {
            block_uses_args_var(block) || expr_uses_args_var(&condition.elem)
        }
        Statement::If { arms, else_arm } => {
            arms.iter()
                .any(|(c, b)| expr_uses_args_var(&c.elem) || block_uses_args_var(b))
                || else_arm.as_deref().is_some_and(block_uses_args_var)
        }
        Statement::ForInfinite { block }
        | Statement::Label { block, .. }
        | Statement::Block(block) => block_uses_args_var(block),
        Statement::Spawn { delay, block } => {
            delay.as_deref().is_some_and(expr_uses_args_var) || block_uses_args_var(block)
        }
        Statement::ForLoop { init, test, inc, block } => {
            init.as_deref().is_some_and(stmt_uses_args_var)
                || test.as_deref().is_some_and(expr_uses_args_var)
                || inc.as_deref().is_some_and(stmt_uses_args_var)
                || block_uses_args_var(block)
        }
        Statement::ForList(fl) => {
            fl.in_list.as_ref().is_some_and(expr_uses_args_var) || block_uses_args_var(&fl.block)
        }
        Statement::ForKeyValue(fkv) => {
            fkv.in_list.as_ref().is_some_and(expr_uses_args_var) || block_uses_args_var(&fkv.block)
        }
        Statement::ForRange(fr) => {
            expr_uses_args_var(&fr.start)
                || expr_uses_args_var(&fr.end)
                || fr.step.as_deref().is_some_and(expr_uses_args_var)
                || block_uses_args_var(&fr.block)
        }
        Statement::Switch { input, cases, default } => {
            expr_uses_args_var(input)
                || cases.iter().any(|(_, b)| block_uses_args_var(b))
                || default.as_deref().is_some_and(block_uses_args_var)
        }
        Statement::TryCatch {
            try_block,
            catch_block,
            ..
        } => block_uses_args_var(try_block) || block_uses_args_var(catch_block),
        _ => false,
    }
}

fn expr_uses_args_var(expr: &Expression) -> bool {
    match expr {
        Expression::Base { term, follow } => {
            let t = match &term.elem {
                Term::Ident(id) => id.as_str() == "args",
                Term::Expr(e) => expr_uses_args_var(e),
                Term::Call(_, args)
                | Term::GlobalCall(_, args)
                | Term::SelfCall(args)
                | Term::ParentCall(args)
                | Term::List(args) => args.iter().any(expr_uses_args_var),
                Term::DynamicCall(a, b) => {
                    a.iter().any(expr_uses_args_var) || b.iter().any(expr_uses_args_var)
                }
                Term::NewImplicit { args }
                | Term::NewPrefab { args, .. }
                | Term::NewMiniExpr { args, .. } => {
                    args.as_deref().is_some_and(|a| a.iter().any(expr_uses_args_var))
                }
                _ => false,
            };
            t || follow.iter().any(|f| match &f.elem {
                Follow::Index(_, e) => expr_uses_args_var(e),
                Follow::Call(_, _, args) => args.iter().any(expr_uses_args_var),
                _ => false,
            })
        }
        Expression::BinaryOp { lhs, rhs, .. } | Expression::AssignOp { lhs, rhs, .. } => {
            expr_uses_args_var(lhs) || expr_uses_args_var(rhs)
        }
        Expression::TernaryOp { cond, if_, else_ } => {
            expr_uses_args_var(cond) || expr_uses_args_var(if_) || expr_uses_args_var(else_)
        }
    }
}

/// Find direct blocking calls (`sleep`, `input`, `alert`, `winget`) in a proc body,
/// intentionally skipping inside `Statement::Spawn` (`ASYNC`) blocks.
fn collect_blocking_calls_in_block(
    block: &[Spanned<Statement>],
    out: &mut Vec<(Location, &'static str)>,
) {
    for stmt in block {
        collect_blocking_calls_in_stmt(&stmt.elem, stmt.location, out);
    }
}

fn collect_blocking_calls_in_stmt(
    stmt: &Statement,
    loc: Location,
    out: &mut Vec<(Location, &'static str)>,
) {
    match stmt {
        // `spawn()` / `ASYNC` launches a separate task and is explicitly legal in SIGNAL_HANDLER.
        Statement::Spawn { .. } => {}
        Statement::Expr(e) | Statement::Throw(e) | Statement::Del(e) => {
            collect_blocking_calls_in_expr(e, loc, out);
        }
        Statement::Return(e) | Statement::Crash(e) => {
            if let Some(expr) = e.as_deref() {
                collect_blocking_calls_in_expr(expr, loc, out);
            }
        }
        Statement::Var(v) => {
            if let Some(ref e) = v.value {
                collect_blocking_calls_in_expr(e, loc, out);
            }
        }
        Statement::Vars(vs) => {
            for v in vs.iter() {
                if let Some(ref e) = v.value {
                    collect_blocking_calls_in_expr(e, loc, out);
                }
            }
        }
        Statement::While { condition, block } => {
            collect_blocking_calls_in_expr(condition, loc, out);
            collect_blocking_calls_in_block(block, out);
        }
        Statement::DoWhile { block, condition } => {
            collect_blocking_calls_in_block(block, out);
            collect_blocking_calls_in_expr(&condition.elem, condition.location, out);
        }
        Statement::If { arms, else_arm } => {
            for (c, b) in arms.iter() {
                collect_blocking_calls_in_expr(&c.elem, c.location, out);
                collect_blocking_calls_in_block(b, out);
            }
            if let Some(b) = else_arm.as_deref() {
                collect_blocking_calls_in_block(b, out);
            }
        }
        Statement::ForInfinite { block }
        | Statement::Label { block, .. }
        | Statement::Block(block) => collect_blocking_calls_in_block(block, out),
        Statement::ForLoop { init, test, inc, block } => {
            if let Some(i) = init.as_deref() {
                collect_blocking_calls_in_stmt(i, loc, out);
            }
            if let Some(t) = test.as_deref() {
                collect_blocking_calls_in_expr(t, loc, out);
            }
            if let Some(i) = inc.as_deref() {
                collect_blocking_calls_in_stmt(i, loc, out);
            }
            collect_blocking_calls_in_block(block, out);
        }
        Statement::ForList(fl) => collect_blocking_calls_in_block(&fl.block, out),
        Statement::ForKeyValue(fkv) => collect_blocking_calls_in_block(&fkv.block, out),
        Statement::ForRange(fr) => collect_blocking_calls_in_block(&fr.block, out),
        Statement::Switch { input, cases, default } => {
            collect_blocking_calls_in_expr(input, loc, out);
            for (_, b) in cases.iter() {
                collect_blocking_calls_in_block(b, out);
            }
            if let Some(b) = default.as_deref() {
                collect_blocking_calls_in_block(b, out);
            }
        }
        Statement::TryCatch {
            try_block,
            catch_block,
            ..
        } => {
            collect_blocking_calls_in_block(try_block, out);
            collect_blocking_calls_in_block(catch_block, out);
        }
        _ => {}
    }
}

fn collect_blocking_calls_in_expr(
    expr: &Expression,
    loc: Location,
    out: &mut Vec<(Location, &'static str)>,
) {
    match expr {
        Expression::Base { term, follow } => {
            let tloc = if term.location.is_builtins() {
                loc
            } else {
                term.location
            };
            match &term.elem {
                Term::Call(name, args) | Term::GlobalCall(name, args) => {
                    match name.as_str() {
                        "sleep" => out.push((tloc, "sleep")),
                        "input" => out.push((tloc, "input")),
                        "alert" => out.push((tloc, "alert")),
                        "winget" => out.push((tloc, "winget")),
                        _ => {}
                    }
                    for a in args.iter() {
                        collect_blocking_calls_in_expr(a, tloc, out);
                    }
                }
                Term::Input { args, in_list, .. } => {
                    out.push((tloc, "input"));
                    for a in args.iter() {
                        collect_blocking_calls_in_expr(a, tloc, out);
                    }
                    if let Some(il) = in_list.as_deref() {
                        collect_blocking_calls_in_expr(il, tloc, out);
                    }
                }
                Term::Expr(e) => collect_blocking_calls_in_expr(e, tloc, out),
                Term::SelfCall(args) | Term::ParentCall(args) | Term::List(args) => {
                    for a in args.iter() {
                        collect_blocking_calls_in_expr(a, tloc, out);
                    }
                }
                _ => {}
            }
            for f in follow.iter() {
                if let Follow::Call(_, _, args) = &f.elem {
                    for a in args.iter() {
                        collect_blocking_calls_in_expr(a, loc, out);
                    }
                }
            }
        }
        Expression::BinaryOp { lhs, rhs, .. } | Expression::AssignOp { lhs, rhs, .. } => {
            collect_blocking_calls_in_expr(lhs, loc, out);
            collect_blocking_calls_in_expr(rhs, loc, out);
        }
        Expression::TernaryOp { cond, if_, else_ } => {
            collect_blocking_calls_in_expr(cond, loc, out);
            collect_blocking_calls_in_expr(if_, loc, out);
            collect_blocking_calls_in_expr(else_, loc, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;

    fn check_dm_snippet(src: &str) -> Vec<CheckDiagnostic> {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("check_test.dme");
        fs::write(&dme, src).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        idx.semantic_diagnostics(None)
    }

    #[test]
    fn catches_all_ten_static_and_dreamchecker_bugs() {
        let src = concat!(
            "#define SIGNAL_HANDLER set waitfor = FALSE; set SpacemanDMM_should_not_sleep = TRUE\n",
            "#define SHOULD_NOT_SLEEP(X) set SpacemanDMM_should_not_sleep = X\n",
            "#define SHOULD_CALL_PARENT(X) set SpacemanDMM_should_call_parent = X\n",
            "#define SHOULD_NOT_OVERRIDE(X) set SpacemanDMM_should_not_override = X\n",
            "#define PROC_REF(X) (.proc/##X)\n",
            "#define GLOBAL_PROC_REF(X) (/proc/##X)\n",
            "/datum/base\n",
            "    var/hp = 10\n",
            "/datum/base/proc/take_hit(amount)\n",
            "    SHOULD_CALL_PARENT(TRUE)\n",
            "    hp -= amount\n",
            "/datum/base/proc/locked_hook()\n",
            "    SHOULD_NOT_OVERRIDE(TRUE)\n",
            "/datum/base/proc/helper(a, b)\n",
            "    return a + b\n",
            "/datum/sub\n",
            "    parent_type = /datum/base\n",
            "/datum/sub/take_hit(amount)\n",
            "    hp -= amount * 2\n",
            "/datum/sub/locked_hook()\n",
            "    return 1\n",
            "/datum/sub/proc/on_signal()\n",
            "    SIGNAL_HANDLER\n",
            "    sleep(5)\n",
            "/datum/sub/proc/bad_body()\n",
            "    var/datum/base/B = new\n",
            "    totally_missing_proc()\n",
            "    B.no_such_method()\n",
            "    var/x = B.no_such_field\n",
            "    var/y = totally_missing_ident + 1\n",
            "    var/p1 = PROC_REF(no_such_proc_ref)\n",
            "    var/p2 = GLOBAL_PROC_REF(no_such_global_proc)\n",
            "    helper(1, 2, 3)\n",
            "    return x + y + p1 + p2\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("check_test.dme");
        fs::write(&dme, src).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        // Relative `.proc/no_such_proc_ref` is caught by `dmrun-lang` compiler diagnostics!
        assert!(
            idx.diagnostics
                .values()
                .flatten()
                .any(|d| d.message.contains("no_such_proc_ref")),
            "expected dmrun-lang diagnostic for PROC_REF(no_such_proc_ref), got: {:#?}",
            idx.diagnostics
        );
        let diags = idx.semantic_diagnostics(None);
        let codes: Vec<&str> = diags.iter().map(|d| d.code).collect();
        for expected in [
            "missing-parent-call",
            "should-not-override",
            "should-not-sleep",
            "undefined-proc",
            "undefined-method",
            "undefined-var",
            "undefined-ident",
            "undefined-proc-ref",
            "too-many-args",
        ] {
            assert!(
                codes.contains(&expected),
                "expected diagnostic `{expected}`, got: {diags:#?}"
            );
        }
    }

    #[test]
    fn clean_ss13_patterns_have_zero_false_positives() {
        let src = concat!(
            "#define SIGNAL_HANDLER set waitfor = FALSE; set SpacemanDMM_should_not_sleep = TRUE\n",
            "#define SHOULD_CALL_PARENT(X) set SpacemanDMM_should_call_parent = X\n",
            "/datum/base\n",
            "    var/hp = 10\n",
            "/datum/base/proc/on_tick(dt, mode = 1)\n",
            "    SHOULD_CALL_PARENT(TRUE)\n",
            "    return dt + mode\n",
            "/datum/sub\n",
            "    parent_type = /datum/base\n",
            "/datum/sub/on_tick()\n",
            "    . = ..()\n",
            "    var/list/L = list(alpha = 1, beta = 2)\n",
            "    var/c = caller\n",
            "    return L[\"alpha\"] + (c ? 1 : 0)\n",
            "/datum/sub/proc/on_sig()\n",
            "    SIGNAL_HANDLER\n",
            "    spawn(0)\n",
            "        sleep(1)\n",
            "/proc/driver(datum/sub/S, datum/any_obj)\n",
            "    S.on_tick(dt = 2, mode = 3)\n",
            "    any_obj:dynamic_call(1, 2, 3)\n",
        );
        let diags = check_dm_snippet(src);
        assert!(
            diags.is_empty(),
            "expected 0 diagnostics for clean SS13 patterns, got: {diags:#?}"
        );
    }
}
