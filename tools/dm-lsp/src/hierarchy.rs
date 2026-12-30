//! LSP 3.16 Call Hierarchy, Visual Call & Signal Graph, Unit Test Discovery,
//! and DMM Map Placement Index backed by `WorkspaceIndex` and `dmrun-atelier`.
//!
//! Features:
//! 1. Standard LSP 3.16 Call Hierarchy:
//!    - `WorkspaceIndex::prepare_call_hierarchy` (`textDocument/prepareCallHierarchy`)
//!    - `WorkspaceIndex::call_hierarchy_incoming` (`callHierarchy/incomingCalls`)
//!    - `WorkspaceIndex::call_hierarchy_outgoing` (`callHierarchy/outgoingCalls`)
//! 2. Interactive Visual Call & Signal Graph RPC:
//!    - `WorkspaceIndex::call_graph_json` (`dmrun/callGraph`)
//! 3. Unit Test Discovery RPC (indexed `ObjectTree` + `#ifdef UNIT_TESTS` file fallback):
//!    - `WorkspaceIndex::discover_unit_tests` (`dmrun/unitTests`)
//! 4. DMM Map Placement Finder RPC (fast pre-filtered workspace scan):
//!    - `WorkspaceIndex::find_dmm_placements` (`dmrun/dmm/findPlacements`)

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use dm::ast::{
    AssignOp, Case, Expression, Follow, PathOp, ProcDeclKind, Spanned, Statement, Term, LOOP_KEY,
    LOOP_VALUE,
};
use dm::constants::Constant;
use dm::objtree::{ProcRef, ProcReturnType, ProcValue, TypeRef};
use dm::Location;
use serde_json::{json, Value};

use crate::features::{scan_code_spans_stateful, CodeScanState};
use crate::workspace::{
    analyze_cursor, block_calls_parent, char_col_to_byte, cursor_ident_followed_by_open_paren,
    cursor_on_parent_call, detects_ss13_cbt, extract_proc_ref_target, is_ident_byte, is_path_byte,
    normalize_dm_path, normalize_path, path_to_uri, split_member_path, uri_to_path, CursorTarget,
    ProcRange, SymbolKind, WorkspaceIndex,
};

const MAX_INCOMING_CALLERS: usize = 100;
const MAX_OUTGOING_TARGETS: usize = 100;
const CALL_GRAPH_MAX_NODES: usize = 90;
const CALL_GRAPH_BRANCH_LIMIT: usize = 25;
const MAX_DMM_PREFILTER_BYTES: u64 = 64 << 20;

// ---------------------------------------------------------------------------
// Internal Resolved Proc Target & Edge Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ProcTarget {
    /// Owner DM type path (`""` for global procs on `/`).
    type_path: String,
    /// Proc or verb identifier name.
    proc_name: String,
    /// Proc vs verb declaration kind.
    kind: ProcDeclKind,
    /// Canonical file path of this specific definition.
    file: PathBuf,
    /// 1-based start line of this definition.
    start_line1: u32,
    /// 1-based start column of this definition.
    start_col1: u32,
    /// 1-based end line of this definition body.
    end_line1: u32,
}

impl ProcTarget {
    fn qualified_label(&self) -> String {
        let kind_str = match self.kind {
            ProcDeclKind::Proc => "proc",
            ProcDeclKind::Verb => "verb",
        };
        if self.type_path.is_empty() {
            format!("/{kind_str}/{}", self.proc_name)
        } else {
            format!("{}/{kind_str}/{}", self.type_path, self.proc_name)
        }
    }

    fn key(&self) -> (PathBuf, u32, String, String) {
        (
            self.file.clone(),
            self.start_line1,
            self.type_path.clone(),
            self.proc_name.clone(),
        )
    }

    fn graph_id(&self) -> String {
        format!("proc:{}", self.qualified_label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EdgeKind {
    Call,
    Override,
    ProcRef,
    Signal,
    Component,
}

impl EdgeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Override => "override",
            Self::ProcRef => "proc_ref",
            Self::Signal => "signal",
            Self::Component => "component",
        }
    }

    fn default_label(self) -> &'static str {
        match self {
            Self::Call => "calls",
            Self::Override => "..()",
            Self::ProcRef => "PROC_REF",
            Self::Signal => "signal",
            Self::Component => "AddComponent",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct LspRange {
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
}

impl LspRange {
    fn single_line(line0: u32, start_char: u32, len_utf16: u32) -> Self {
        Self {
            start_line: line0,
            start_char,
            end_line: line0,
            end_char: start_char + len_utf16.max(1),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "start": { "line": self.start_line, "character": self.start_char },
            "end": { "line": self.end_line, "character": self.end_char }
        })
    }
}

#[derive(Debug, Clone)]
struct IncomingEdgeGroup {
    caller: ProcTarget,
    ranges: Vec<LspRange>,
    edge_kind: EdgeKind,
    signals: Vec<String>,
    is_component_attach: bool,
}

#[derive(Debug, Clone)]
struct OutgoingEdgeGroup {
    target: ProcTarget,
    ranges: Vec<LspRange>,
    edge_kind: EdgeKind,
    edge_label: String,
    signals: Vec<String>,
}

// ---------------------------------------------------------------------------
// Public API on `WorkspaceIndex`
// ---------------------------------------------------------------------------

impl WorkspaceIndex {
    /// LSP `textDocument/prepareCallHierarchy` -> `Value::Array([CallHierarchyItem])` or `Value::Null`.
    /// Works when cursor is on a proc/verb declaration, call site, `PROC_REF(...)`,
    /// `TYPE_PROC_REF(...)`, `GLOBAL_PROC_REF(...)`, or `..()`.
    pub fn prepare_call_hierarchy(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(target) = self.resolve_proc_target_at(path, line0, col0, overlays) else {
            return Value::Null;
        };
        let Some(item) = self.build_call_hierarchy_item(&target, None) else {
            return Value::Null;
        };
        Value::Array(vec![item])
    }

    /// LSP `callHierarchy/incomingCalls` -> `Value::Array([CallHierarchyIncomingCall])`.
    /// Finds ALL callers across the workspace:
    /// 1. Direct proc/method calls (`foo()`, `obj.foo()`, `..()` from child overrides)
    /// 2. `PROC_REF(foo)` / `TYPE_PROC_REF(T, foo)` / `GLOBAL_PROC_REF(foo)` registrations
    /// 3. DCS signal edges: if this proc is registered via `RegisterSignal(..., COMSIG_*, PROC_REF(this_proc))`,
    ///    also include callers that `SEND_SIGNAL(..., COMSIG_*)` (marked in item detail with `[signal COMSIG_*]`)!
    ///
    /// Groups multiple call ranges from the same caller proc into one `CallHierarchyIncomingCall { from, fromRanges }`.
    /// Caps gracefully at 100 incoming callers for fast performance on 11,800-file SS13 repos.
    pub fn call_hierarchy_incoming(
        &self,
        item: &Value,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(target) = self.proc_target_from_item(item) else {
            return json!([]);
        };
        let groups = self.collect_incoming_call_groups(&target, overlays, MAX_INCOMING_CALLERS);
        let mut out = Vec::with_capacity(groups.len());
        for group in groups {
            let extra_detail = if !group.signals.is_empty() {
                let sig_tags: Vec<String> = group
                    .signals
                    .iter()
                    .map(|s| format!("[signal {s}]"))
                    .collect();
                Some(sig_tags.join(" "))
            } else if group.is_component_attach {
                Some("[component]".to_owned())
            } else {
                None
            };
            let Some(from_item) =
                self.build_call_hierarchy_item(&group.caller, extra_detail.as_deref())
            else {
                continue;
            };
            let ranges: Vec<Value> = group.ranges.iter().map(LspRange::to_json).collect();
            out.push(json!({
                "from": from_item,
                "fromRanges": ranges
            }));
        }
        Value::Array(out)
    }

    /// LSP `callHierarchy/outgoingCalls` -> `Value::Array([CallHierarchyOutgoingCall])`.
    /// Walks the parsed AST `Block` of the proc (and resolves typed receivers from params/locals/vars!)
    /// to collect every outgoing user proc/method call, parent `..()` call, and `AddComponent`/`AddElement`
    /// target (`Initialize`/`Attach`), plus `SEND_SIGNAL` listeners!
    /// Groups call ranges per target into `CallHierarchyOutgoingCall { to, fromRanges }`.
    pub fn call_hierarchy_outgoing(
        &self,
        item: &Value,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(source) = self.proc_target_from_item(item) else {
            return json!([]);
        };
        let groups = self.collect_outgoing_call_groups(&source, overlays, MAX_OUTGOING_TARGETS);
        let mut out = Vec::with_capacity(groups.len());
        for group in groups {
            let extra_detail = if !group.signals.is_empty() {
                let sig_tags: Vec<String> = group
                    .signals
                    .iter()
                    .map(|s| format!("[signal {s}]"))
                    .collect();
                Some(sig_tags.join(" "))
            } else if group.edge_kind == EdgeKind::Component {
                Some(format!("[{}]", group.edge_label))
            } else {
                None
            };
            let Some(to_item) =
                self.build_call_hierarchy_item(&group.target, extra_detail.as_deref())
            else {
                continue;
            };
            let ranges: Vec<Value> = group.ranges.iter().map(LspRange::to_json).collect();
            out.push(json!({
                "to": to_item,
                "fromRanges": ranges
            }));
        }
        Value::Array(out)
    }

    /// Rich graph payload for `dmrun/callGraph` (VS Code interactive Call & Signal Graph Webview + MCP):
    /// `depth`: 1..=3 (clamped), `max_nodes`: capped at 90.
    /// Returns:
    /// ```json
    /// {
    ///   "root": "<node_id>",
    ///   "root_label": "/type/proc/name",
    ///   "nodes": [{ "id", "label", "kind": "proc"|"signal"|"component"|"type", "type_path", "proc_name", "file", "line", "column", "direction": "root"|"incoming"|"outgoing" }],
    ///   "edges": [{ "from", "to", "kind": "call"|"override"|"proc_ref"|"signal"|"component", "label" }],
    ///   "truncated": bool
    /// }
    /// ```
    pub fn call_graph_json(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        depth: usize,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        self.call_graph_json_with_options(
            path,
            line0,
            col0,
            depth,
            CALL_GRAPH_MAX_NODES,
            None,
            overlays,
        )
    }

    /// Resolve a proc directly by DM `type_path` (e.g. `"/obj/machinery/door/airlock"` or `""`)
    /// and `proc_name` (e.g. `"close"`), then build its call & signal graph.
    pub fn call_graph_for_proc_name(
        &self,
        type_path: &str,
        proc_name: &str,
        depth: usize,
        max_nodes: usize,
        file_prefix: Option<&str>,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let norm_tp = type_path.trim().trim_end_matches('/');
        let ty = if norm_tp.is_empty() || norm_tp == "/" {
            Some(self.tree.root())
        } else if norm_tp.starts_with('/') {
            self.tree.find(norm_tp)
        } else {
            self.tree.find(&format!("/{norm_tp}"))
        };
        let root_target = ty
            .and_then(|t| t.get_proc(proc_name.trim()))
            .and_then(|pr| self.proc_target_from_ref(pr, None));
        let Some(root) = root_target else {
            return json!({
                "root": "",
                "root_label": "",
                "nodes": [],
                "edges": [],
                "truncated": false
            });
        };
        self.build_call_graph_from_root(root, depth, max_nodes, file_prefix, overlays)
    }

    /// Configurable version of [`Self::call_graph_json`] honoring `max_nodes` and optional `file_prefix`.
    #[allow(clippy::too_many_arguments)]
    pub fn call_graph_json_with_options(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        depth: usize,
        max_nodes: usize,
        file_prefix: Option<&str>,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let root_target = self
            .resolve_proc_target_at(path, line0, col0, overlays)
            .or_else(|| self.enclosing_proc_target(path, line0 + 1));

        let Some(root) = root_target else {
            return json!({
                "root": "",
                "root_label": "",
                "nodes": [],
                "edges": [],
                "truncated": false
            });
        };
        self.build_call_graph_from_root(root, depth, max_nodes, file_prefix, overlays)
    }

    fn build_call_graph_from_root(
        &self,
        root: ProcTarget,
        depth: usize,
        max_nodes: usize,
        file_prefix: Option<&str>,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let max_depth = depth.clamp(1, 3);
        let max_nodes = max_nodes.clamp(1, 200);
        let prefix_lc = file_prefix
            .map(|p| p.trim().replace('\\', "/").to_ascii_lowercase())
            .filter(|p| !p.is_empty());

        let rel_path = |p: &Path| -> String {
            p.strip_prefix(&self.env_dir)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/")
        };

        // Disambiguate modular same-type proc overrides (`tp.value.len() > 1`) so an override
        // calling `..()` into its base definition on the same type gets two distinct nodes
        // instead of collapsing into a self-loop!
        let node_id_for = |target: &ProcTarget| -> String {
            let owner = if target.type_path.is_empty() {
                Some(self.tree.root())
            } else {
                self.tree.find(&target.type_path)
            };
            let multi = owner.is_some_and(|t| {
                t.procs
                    .get(&target.proc_name)
                    .is_some_and(|tp| tp.value.len() > 1)
            });
            if multi {
                let fname = target
                    .file
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("dm");
                format!("{}@{}:{}", target.graph_id(), fname, target.start_line1)
            } else {
                target.graph_id()
            }
        };

        let root_id = node_id_for(&root);
        let root_label = root.qualified_label();

        let mut nodes_by_id: HashMap<String, Value> = HashMap::new();
        let mut node_order: Vec<String> = Vec::new();
        let mut edges_seen: HashSet<(String, String, String, String)> = HashSet::new();
        let mut edges: Vec<Value> = Vec::new();
        let mut truncated = false;

        let matches_prefix = |rel: &str| -> bool {
            match &prefix_lc {
                None => true,
                Some(pf) => rel.to_ascii_lowercase().contains(pf),
            }
        };

        let insert_proc_node = |target: &ProcTarget,
                                kind: &str,
                                direction: &str,
                                budget_cap: usize,
                                nodes_by_id: &mut HashMap<String, Value>,
                                node_order: &mut Vec<String>,
                                truncated: &mut bool|
         -> Option<String> {
            let id = node_id_for(target);
            if nodes_by_id.contains_key(&id) {
                return Some(id);
            }
            let rel = rel_path(&target.file);
            if direction != "root" && !matches_prefix(&rel) {
                return None;
            }
            if nodes_by_id.len() >= budget_cap {
                *truncated = true;
                return None;
            }
            nodes_by_id.insert(
                id.clone(),
                json!({
                    "id": id,
                    "label": target.qualified_label(),
                    "kind": kind,
                    "type_path": target.type_path,
                    "proc_name": target.proc_name,
                    "file": rel,
                    "abs_path": target.file.display().to_string(),
                    "line": target.start_line1,
                    "column": target.start_col1,
                    "direction": direction
                }),
            );
            node_order.push(id.clone());
            Some(id)
        };

        let insert_signal_node = |sig_name: &str,
                                  direction: &str,
                                  budget_cap: usize,
                                  nodes_by_id: &mut HashMap<String, Value>,
                                  node_order: &mut Vec<String>,
                                  truncated: &mut bool|
         -> Option<String> {
            let id = format!("signal:{sig_name}");
            if nodes_by_id.contains_key(&id) {
                return Some(id);
            }
            if nodes_by_id.len() >= budget_cap {
                *truncated = true;
                return None;
            }
            let (file, abs_path, line, col) = self
                .macros
                .get(sig_name)
                .and_then(|m| {
                    let p = self.location_path(m.location)?;
                    Some((
                        rel_path(p),
                        p.display().to_string(),
                        m.location.line,
                        m.location.column as u32,
                    ))
                })
                .unwrap_or_else(|| (String::new(), String::new(), 0, 0));
            nodes_by_id.insert(
                id.clone(),
                json!({
                    "id": id,
                    "label": sig_name,
                    "kind": "signal",
                    "type_path": "",
                    "proc_name": "",
                    "file": file,
                    "abs_path": abs_path,
                    "line": line,
                    "column": col,
                    "direction": direction
                }),
            );
            node_order.push(id.clone());
            Some(id)
        };

        let mut push_edge = |from: &str, to: &str, kind: &str, label: &str| {
            let key = (
                from.to_owned(),
                to.to_owned(),
                kind.to_owned(),
                label.to_owned(),
            );
            if edges_seen.insert(key) {
                edges.push(json!({
                    "from": from,
                    "to": to,
                    "kind": kind,
                    "label": label
                }));
            }
        };

        let root_node_kind = if is_component_entry(&root.type_path, &root.proc_name) {
            "component"
        } else {
            "proc"
        };
        insert_proc_node(
            &root,
            root_node_kind,
            "root",
            max_nodes,
            &mut nodes_by_id,
            &mut node_order,
            &mut truncated,
        );

        // Interleave BFS depth-by-depth (`d = 0..max_depth`) so depth=2 is ALWAYS a strict
        // superset of depth=1 and incoming fan-in NEVER starves outgoing callees or signals!
        let mut inc_visited: HashSet<String> = HashSet::new();
        inc_visited.insert(root_id.clone());
        let mut inc_frontier: Vec<ProcTarget> = vec![root.clone()];

        let mut out_visited: HashSet<String> = HashSet::new();
        out_visited.insert(root_id.clone());
        let mut out_frontier: Vec<ProcTarget> = vec![root];

        for d in 0..max_depth {
            if nodes_by_id.len() >= max_nodes {
                if !inc_frontier.is_empty() || !out_frontier.is_empty() {
                    truncated = true;
                }
                break;
            }
            // Reserve half the remaining node budget at each depth layer for outgoing when both frontiers are active.
            let rem = max_nodes.saturating_sub(nodes_by_id.len());
            let inc_cap = if !out_frontier.is_empty() && rem >= 4 {
                nodes_by_id.len() + rem.div_ceil(2)
            } else {
                max_nodes
            };

            let mut next_inc: Vec<ProcTarget> = Vec::new();
            for cur in inc_frontier {
                if nodes_by_id.len() >= inc_cap {
                    truncated = true;
                    break;
                }
                let cur_id = node_id_for(&cur);
                let callers =
                    self.collect_incoming_call_groups(&cur, overlays, CALL_GRAPH_BRANCH_LIMIT);
                if callers.len() >= CALL_GRAPH_BRANCH_LIMIT {
                    truncated = true;
                }
                for group in callers {
                    let caller_kind =
                        if is_component_entry(&group.caller.type_path, &group.caller.proc_name) {
                            "component"
                        } else {
                            "proc"
                        };
                    let Some(caller_id) = insert_proc_node(
                        &group.caller,
                        caller_kind,
                        "incoming",
                        inc_cap,
                        &mut nodes_by_id,
                        &mut node_order,
                        &mut truncated,
                    ) else {
                        if nodes_by_id.len() >= inc_cap {
                            break;
                        }
                        continue;
                    };
                    if !group.signals.is_empty() {
                        for sig in &group.signals {
                            if let Some(sig_id) = insert_signal_node(
                                sig,
                                "incoming",
                                inc_cap,
                                &mut nodes_by_id,
                                &mut node_order,
                                &mut truncated,
                            ) {
                                push_edge(&caller_id, &sig_id, "signal", "SEND_SIGNAL");
                                push_edge(&sig_id, &cur_id, "signal", "RegisterSignal");
                            } else {
                                push_edge(&caller_id, &cur_id, "signal", sig);
                            }
                        }
                        if group.edge_kind != EdgeKind::Signal {
                            push_edge(
                                &caller_id,
                                &cur_id,
                                group.edge_kind.as_str(),
                                group.edge_kind.default_label(),
                            );
                        }
                    } else if group.is_component_attach {
                        let lbl = if cur.type_path.starts_with("/datum/element") {
                            "AddElement"
                        } else {
                            "AddComponent"
                        };
                        push_edge(&caller_id, &cur_id, "component", lbl);
                    } else {
                        push_edge(
                            &caller_id,
                            &cur_id,
                            group.edge_kind.as_str(),
                            group.edge_kind.default_label(),
                        );
                    }

                    if d + 1 < max_depth && inc_visited.insert(caller_id) {
                        next_inc.push(group.caller);
                    }
                }
            }
            inc_frontier = next_inc;

            let mut next_out: Vec<ProcTarget> = Vec::new();
            for cur in out_frontier {
                if nodes_by_id.len() >= max_nodes {
                    truncated = true;
                    break;
                }
                let cur_id = node_id_for(&cur);
                let callees =
                    self.collect_outgoing_call_groups(&cur, overlays, CALL_GRAPH_BRANCH_LIMIT);
                if callees.len() >= CALL_GRAPH_BRANCH_LIMIT {
                    truncated = true;
                }
                for group in callees {
                    let target_kind = if group.edge_kind == EdgeKind::Component
                        || is_component_entry(&group.target.type_path, &group.target.proc_name)
                    {
                        "component"
                    } else {
                        "proc"
                    };
                    let Some(target_id) = insert_proc_node(
                        &group.target,
                        target_kind,
                        "outgoing",
                        max_nodes,
                        &mut nodes_by_id,
                        &mut node_order,
                        &mut truncated,
                    ) else {
                        if nodes_by_id.len() >= max_nodes {
                            break;
                        }
                        continue;
                    };
                    if !group.signals.is_empty() {
                        for sig in &group.signals {
                            if let Some(sig_id) = insert_signal_node(
                                sig,
                                "outgoing",
                                max_nodes,
                                &mut nodes_by_id,
                                &mut node_order,
                                &mut truncated,
                            ) {
                                push_edge(&cur_id, &sig_id, "signal", "SEND_SIGNAL");
                                push_edge(&sig_id, &target_id, "signal", "RegisterSignal");
                            } else {
                                push_edge(&cur_id, &target_id, "signal", sig);
                            }
                        }
                        if group.edge_kind != EdgeKind::Signal {
                            push_edge(
                                &cur_id,
                                &target_id,
                                group.edge_kind.as_str(),
                                &group.edge_label,
                            );
                        }
                    } else {
                        push_edge(
                            &cur_id,
                            &target_id,
                            group.edge_kind.as_str(),
                            &group.edge_label,
                        );
                    }

                    if d + 1 < max_depth && out_visited.insert(target_id) {
                        next_out.push(group.target);
                    }
                }
            }
            out_frontier = next_out;
        }

        let nodes: Vec<Value> = node_order
            .into_iter()
            .filter_map(|id| nodes_by_id.remove(&id))
            .collect();

        json!({
            "root": root_id,
            "root_label": root_label,
            "nodes": nodes,
            "edges": edges,
            "truncated": truncated
        })
    }

    /// Discover DM unit tests for `dmrun/unitTests` (VS Code Test Explorer):
    /// 1. Scans `self.tree` for all concrete subtypes of `/datum/unit_test` (skipping `/datum/unit_test`
    ///    itself and any type whose `abstract_type == ty.path`, plus standalone `/proc/test_*` procs in
    ///    small non-SS13 projects).
    /// 2. When `self.tree` finds 0 `/datum/unit_test` subtypes, also performs a fast file-based scan of
    ///    `**/unit_tests/**/*.dm` (looking for `/datum/unit_test/<name>` declarations and their `/Run(`
    ///    line) so Test Explorer works out-of-the-box without requiring `-D UNIT_TESTS` globally.
    pub fn discover_unit_tests(&self) -> Value {
        let mut tests: Vec<DiscoveredUnitTest> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut indexed_unit_test_count = 0usize;

        // 1. Scan indexed `ObjectTree` for concrete `/datum/unit_test` subtypes.
        for ty in self.tree.iter_types() {
            if ty.is_root() || ty.path == "/datum/unit_test" {
                continue;
            }
            let is_unit_test = ty.path.starts_with("/datum/unit_test/")
                || ty
                    .iter_parent_types()
                    .any(|anc| !anc.is_root() && anc.path == "/datum/unit_test");
            if !is_unit_test {
                continue;
            }
            if Self::is_abstract_type(ty) {
                continue;
            }

            let type_loc = self.canonical_type_location(ty);
            let direct_run_loc = ty
                .procs
                .get("Run")
                .and_then(|tp| tp.value.last())
                .map(|pv| pv.location)
                .filter(|l| !l.is_builtins());

            let effective_loc = if !type_loc.is_builtins() {
                type_loc
            } else if let Some(rl) = direct_run_loc {
                rl
            } else {
                continue;
            };
            let Some(abs_path) = self.location_path(effective_loc) else {
                continue;
            };
            let rel = abs_path
                .strip_prefix(&self.env_dir)
                .unwrap_or(abs_path)
                .to_string_lossy()
                .replace('\\', "/");
            let name = ty
                .path
                .strip_prefix("/datum/unit_test/")
                .unwrap_or_else(|| ty.name())
                .to_owned();
            let group = derive_unit_test_group(&rel);

            if seen_ids.insert(ty.path.clone()) {
                indexed_unit_test_count += 1;
                tests.push(DiscoveredUnitTest {
                    id: ty.path.clone(),
                    name,
                    type_path: ty.path.clone(),
                    file: rel,
                    abs_path: abs_path.display().to_string(),
                    line: effective_loc.line.max(1),
                    run_line: direct_run_loc.map(|l| l.line.max(1)),
                    group,
                });
            }
        }

        // 1b. Standalone `/proc/test_*` procs in small non-SS13 projects.
        let is_small_non_ss13 =
            self.stats.files <= 500 && !detects_ss13_cbt(&self.dme_path);
        if is_small_non_ss13 {
            let root = self.tree.root();
            for (pname, tp) in &root.procs {
                if !pname.starts_with("test_") && !pname.starts_with("TEST_") {
                    continue;
                }
                let Some(pv) = tp.value.last() else {
                    continue;
                };
                if pv.location.is_builtins() {
                    continue;
                }
                let Some(abs_path) = self.location_path(pv.location) else {
                    continue;
                };
                let rel = abs_path
                    .strip_prefix(&self.env_dir)
                    .unwrap_or(abs_path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let id = format!("/proc/{pname}");
                if seen_ids.insert(id.clone()) {
                    tests.push(DiscoveredUnitTest {
                        id: id.clone(),
                        name: pname.clone(),
                        type_path: id,
                        file: rel.clone(),
                        abs_path: abs_path.display().to_string(),
                        line: pv.location.line.max(1),
                        run_line: Some(pv.location.line.max(1)),
                        group: derive_unit_test_group(&rel),
                    });
                }
            }
        }

        // 2. Fallback file-based scan of `**/unit_tests/**/*.dm` when `UNIT_TESTS` is not defined.
        let mut requires_unit_tests_define = false;
        if indexed_unit_test_count == 0 {
            let scanned = self.scan_unindexed_unit_test_files();
            if !scanned.is_empty() {
                requires_unit_tests_define = true;
                for item in scanned {
                    if seen_ids.insert(item.id.clone()) {
                        tests.push(item);
                    }
                }
            }
        }

        tests.sort_by(|a, b| {
            a.group
                .cmp(&b.group)
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.type_path.cmp(&b.type_path))
        });

        let total = tests.len();
        let test_values: Vec<Value> = tests.into_iter().map(DiscoveredUnitTest::into_json).collect();

        json!({
            "dme_path": self.dme_path.display().to_string(),
            "requires_unit_tests_define": requires_unit_tests_define,
            "total": total,
            "tests": test_values
        })
    }

    /// Find all `.dmm` map placements of a DM type path (and optional subtypes when
    /// `include_subtypes = true`) for `dmrun/dmm/findPlacements`.
    /// Uses `dmrun_atelier::list_dmm_files` + fast substring pre-filter on raw `.dmm` text
    /// before calling `dmrun_atelier::parse_dmm_file` + `dmrun_atelier::dmm_inspector::search_parsed_dmm`.
    pub fn find_dmm_placements(
        &self,
        type_path: &str,
        include_subtypes: bool,
        limit: usize,
    ) -> Value {
        let trimmed = type_path.trim().trim_end_matches('/');
        let norm = if trimmed.is_empty() {
            String::new()
        } else if trimmed.starts_with('/') {
            trimmed.to_owned()
        } else {
            format!("/{trimmed}")
        };
        if norm.is_empty() || norm == "/" {
            return json!({
                "type_path": norm,
                "total_maps_matched": 0,
                "total_placements": 0,
                "truncated": false,
                "placements": []
            });
        }

        let effective_limit = if limit == 0 { 200 } else { limit.min(5000) };
        let dmm_files = dmrun_atelier::list_dmm_files(&self.env_dir, None);

        let path_matches = |candidate: &str| -> bool {
            if candidate == norm {
                true
            } else if include_subtypes {
                candidate
                    .strip_prefix(norm.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            } else {
                false
            }
        };

        let mut total_maps_matched = 0usize;
        let mut total_placements = 0usize;
        let mut placements: Vec<Value> = Vec::new();

        for entry in dmm_files {
            let abs_path = normalize_path(&self.env_dir.join(&entry.path));
            let Ok(meta) = fs::metadata(&abs_path) else {
                continue;
            };
            if meta.len() > MAX_DMM_PREFILTER_BYTES {
                continue;
            }
            // Fast raw-text pre-filter BEFORE parsing DMM structure.
            let Ok(raw) = fs::read_to_string(&abs_path) else {
                continue;
            };
            if !raw_dmm_might_contain_type(&raw, &norm, include_subtypes) {
                continue;
            }

            let Ok(parsed) = dmrun_atelier::parse_dmm_str(&raw) else {
                continue;
            };
            let Ok(search_res) =
                dmrun_atelier::dmm_inspector::search_parsed_dmm(&parsed, &entry.path, &norm, 5000)
            else {
                continue;
            };

            // Filter matches by exact type / subtype boundary (preventing `/obj/door` matching `/obj/door_control`).
            let exact_matches: Vec<(i32, i32, i32, String)> = if !search_res.truncated {
                search_res
                    .matches
                    .into_iter()
                    .filter(|m| path_matches(&m.path))
                    .map(|m| (m.x, m.y, m.z, m.path))
                    .collect()
            } else {
                collect_exact_dmm_matches(&parsed, &path_matches)
            };

            if exact_matches.is_empty() {
                continue;
            }

            let count_in_map = exact_matches.len();
            total_maps_matched += 1;
            total_placements += count_in_map;

            if placements.len() < effective_limit {
                let abs_str = abs_path.display().to_string();
                for (x, y, z, exact_path) in exact_matches {
                    if placements.len() >= effective_limit {
                        break;
                    }
                    placements.push(json!({
                        "map_path": entry.path,
                        "abs_path": abs_str,
                        "x": x,
                        "y": y,
                        "z": z,
                        "exact_path": exact_path,
                        "count_in_map": count_in_map
                    }));
                }
            }
        }

        let truncated = total_placements > placements.len();

        json!({
            "type_path": norm,
            "total_maps_matched": total_maps_matched,
            "total_placements": total_placements,
            "truncated": truncated,
            "placements": placements
        })
    }
}

// ---------------------------------------------------------------------------
// Proc Resolution & CallHierarchyItem Construction
// ---------------------------------------------------------------------------

impl WorkspaceIndex {
    fn proc_target_from_ref(
        &self,
        proc_ref: ProcRef<'_>,
        prefer_file_line: Option<(&Path, u32)>,
    ) -> Option<ProcTarget> {
        let owner = proc_ref.ty();
        let pname = proc_ref.name();
        let decl = proc_ref.get_declaration();
        let kind = decl.map(|d| d.kind).unwrap_or(ProcDeclKind::Proc);

        let pv = if let Some((pref_path, pref_line1)) = prefer_file_line {
            let norm_pref = normalize_path(pref_path);
            owner
                .procs
                .get(pname)
                .and_then(|tp| {
                    tp.value.iter().find(|v| {
                        v.location.line == pref_line1
                            && self
                                .location_path(v.location)
                                .is_some_and(|p| *p == norm_pref)
                    })
                })
                .unwrap_or_else(|| proc_ref.get())
        } else {
            proc_ref.get()
        };

        self.proc_target_from_value(owner, pname, kind, pv)
    }

    fn proc_target_from_value(
        &self,
        owner: TypeRef<'_>,
        proc_name: &str,
        kind: ProcDeclKind,
        pv: &ProcValue,
    ) -> Option<ProcTarget> {
        if pv.location.is_builtins() {
            return None;
        }
        let file = self.location_path(pv.location)?.clone();
        let start_line1 = pv.location.line.max(1);
        let start_col1 = (pv.location.column as u32).max(1);
        let end_line1 = self
            .proc_ranges_by_file
            .get(&file)
            .and_then(|ranges| {
                ranges
                    .iter()
                    .find(|r| {
                        r.start_line == start_line1
                            && r.proc_name == proc_name
                            && r.type_path == owner.path
                    })
                    .map(|r| r.end_line)
            })
            .unwrap_or(start_line1)
            .max(start_line1);

        Some(ProcTarget {
            type_path: if owner.is_root() {
                String::new()
            } else {
                owner.path.clone()
            },
            proc_name: proc_name.to_owned(),
            kind,
            file,
            start_line1,
            start_col1,
            end_line1,
        })
    }

    fn proc_target_from_range(&self, file: &Path, pr: &ProcRange) -> ProcTarget {
        ProcTarget {
            type_path: pr.type_path.clone(),
            proc_name: pr.proc_name.clone(),
            kind: pr.kind,
            file: normalize_path(file),
            start_line1: pr.start_line.max(1),
            start_col1: (pr.start_col as u32).max(1),
            end_line1: pr.end_line.max(pr.start_line).max(1),
        }
    }

    fn enclosing_proc_target(&self, path: &Path, line_1based: u32) -> Option<ProcTarget> {
        let pr = self.proc_at(path, line_1based)?;
        Some(self.proc_target_from_range(path, pr))
    }

    fn declaring_root_for_proc(&self, type_path: &str, proc_name: &str) -> String {
        if type_path.is_empty() {
            return String::new();
        }
        let Some(ty) = self.tree.find(type_path) else {
            return type_path.to_owned();
        };
        let mut root_path = ty.path.clone();
        for anc in ty.iter_parent_types() {
            if anc.is_root() {
                break;
            }
            if let Some(tp) = anc.procs.get(proc_name) {
                root_path = anc.path.clone();
                if tp.declaration.is_some() {
                    break;
                }
            }
        }
        root_path
    }

    fn build_call_hierarchy_item(
        &self,
        target: &ProcTarget,
        extra_detail: Option<&str>,
    ) -> Option<Value> {
        let uri = path_to_uri(&target.file)?;
        let start_line0 = target.start_line1.saturating_sub(1);
        let end_line0 = target.end_line1.saturating_sub(1).max(start_line0);
        let mut sel_start_col = target.start_col1.saturating_sub(1);
        let mut range_end_col: u32 = 0;

        if let Ok(src) = fs::read_to_string(&target.file) {
            if let Some(header_line) = src.lines().nth(start_line0 as usize) {
                let code_part = strip_line_comment(header_line);
                let before_paren = code_part.find('(').map_or(code_part, |i| &code_part[..i]);
                if let Some(pos) = before_paren.rfind(&target.proc_name) {
                    sel_start_col = header_line[..pos].encode_utf16().count() as u32;
                }
            }
            if let Some(end_line) = src.lines().nth(end_line0 as usize) {
                range_end_col = end_line.trim_end_matches('\r').encode_utf16().count() as u32;
            }
        }

        let sel_end_col = sel_start_col + target.proc_name.encode_utf16().count() as u32;
        if end_line0 == start_line0 && range_end_col < sel_end_col {
            range_end_col = sel_end_col;
        }
        let kind = if target.type_path.is_empty() {
            SymbolKind::Function as u32
        } else {
            SymbolKind::Method as u32
        };
        let base_detail = if target.type_path.is_empty() {
            "(global)".to_owned()
        } else {
            target.type_path.clone()
        };
        let detail = match extra_detail {
            Some(extra) if !extra.is_empty() => format!("{base_detail} {extra}"),
            _ => base_detail,
        };
        let declaring_root = self.declaring_root_for_proc(&target.type_path, &target.proc_name);

        Some(json!({
            "name": target.proc_name,
            "kind": kind,
            "detail": detail,
            "uri": uri,
            "range": {
                "start": { "line": start_line0, "character": 0 },
                "end": { "line": end_line0, "character": range_end_col }
            },
            "selectionRange": {
                "start": { "line": start_line0, "character": sel_start_col },
                "end": { "line": start_line0, "character": sel_end_col }
            },
            "data": {
                "type_path": target.type_path,
                "proc_name": target.proc_name,
                "declaring_root": declaring_root,
                "file": target.file.display().to_string(),
                "def_line": target.start_line1
            }
        }))
    }

    fn proc_target_from_item(&self, item: &Value) -> Option<ProcTarget> {
        let data = item.get("data");
        let type_path_opt = data
            .and_then(|d| d.get("type_path"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let proc_name_opt = data
            .and_then(|d| d.get("proc_name"))
            .and_then(Value::as_str)
            .or_else(|| item.get("name").and_then(Value::as_str))
            .map(str::to_owned);
        let file_opt = data
            .and_then(|d| d.get("file"))
            .and_then(Value::as_str)
            .map(|s| normalize_path(Path::new(s)))
            .or_else(|| item.get("uri").and_then(Value::as_str).and_then(uri_to_path));
        let def_line1_opt = data
            .and_then(|d| d.get("def_line"))
            .and_then(Value::as_u64)
            .map(|n| n as u32)
            .or_else(|| {
                item.pointer("/selectionRange/start/line")
                    .and_then(Value::as_u64)
                    .map(|l| l as u32 + 1)
            });

        let proc_name = proc_name_opt?;
        let type_path = if let Some(tp) = type_path_opt {
            tp
        } else if let (Some(ref f), Some(l1)) = (&file_opt, def_line1_opt) {
            if let Some(pr) = self.proc_at(f, l1) {
                pr.type_path.clone()
            } else {
                String::new()
            }
        } else {
            item.get("detail")
                .and_then(Value::as_str)
                .and_then(|d| d.split_whitespace().next())
                .filter(|s| s.starts_with('/'))
                .unwrap_or("")
                .to_owned()
        };

        let ty = if type_path.is_empty() {
            Some(self.tree.root())
        } else {
            self.tree.find(&type_path)
        }?;
        let proc_ref = ty.get_proc(&proc_name)?;
        let prefer = file_opt
            .as_deref()
            .zip(def_line1_opt);
        self.proc_target_from_ref(proc_ref, prefer)
    }

    /// Resolve the callable DM proc at cursor `(path, line0, col0)`.
    fn resolve_proc_target_at(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<ProcTarget> {
        let text = self.read_text(path, overlays)?;
        let line_str = text.lines().nth(line0 as usize)?;
        let line1 = line0 + 1;
        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line1, &text);
        let byte_col = char_col_to_byte(line_str, col0 as usize);

        // 1. `..()` parent proc call
        if cursor_on_parent_call(line_str, byte_col) {
            if let Some(pr) = enclosing_proc {
                if let Some((parent_owner, _sig, parent_loc)) = self.resolve_parent_proc_info(pr) {
                    if !parent_loc.is_builtins() {
                        let ty = if parent_owner.is_empty() {
                            Some(self.tree.root())
                        } else {
                            self.tree.find(&parent_owner)
                        }?;
                        let pref_path = self.location_path(parent_loc).map(PathBuf::as_path);
                        let proc_ref = ty.get_proc(&pr.proc_name)?;
                        return self.proc_target_from_ref(
                            proc_ref,
                            pref_path.map(|p| (p, parent_loc.line)),
                        );
                    }
                }
            }
            return None;
        }

        // 2. `PROC_REF(foo)` / `TYPE_PROC_REF(/T, foo)` / `GLOBAL_PROC_REF(foo)` / `VERB_REF(...)`
        if let Some((owner_type, proc_name)) =
            extract_proc_ref_target(line_str, byte_col, &current_type)
        {
            let owner_ty = if owner_type.is_empty() {
                Some(self.tree.root())
            } else {
                self.tree.find(&owner_type)
            }?;
            let proc_ref = owner_ty.get_proc(&proc_name)?;
            return self.proc_target_from_ref(proc_ref, None);
        }

        // 3. Static `Type::proc_name` or unary global `::proc_name`
        if let Some((scope_type, ident)) = extract_scope_access_at(line_str, byte_col) {
            let ty = if scope_type.is_empty() {
                Some(self.tree.root())
            } else {
                self.tree.find(&scope_type)
            }?;
            if let Some(proc_ref) = ty.get_proc(&ident) {
                return self.proc_target_from_ref(proc_ref, None);
            }
            return None;
        }

        let ctx = analyze_cursor(line_str, col0 as usize)?;
        let followed_by_paren = cursor_ident_followed_by_open_paren(line_str, col0 as usize);
        let prefer_here = Some((path, line1));

        match ctx {
            CursorTarget::Path { prefix, full } => {
                for candidate in [&prefix, &full] {
                    let norm = normalize_dm_path(candidate, &current_type);
                    if let Some((owner, marker, name)) = split_member_path(&norm) {
                        if marker == "proc" || marker == "verb" {
                            let ty = if owner.is_empty() {
                                Some(self.tree.root())
                            } else {
                                self.tree.find(owner)
                            }?;
                            if let Some(proc_ref) = ty.get_proc(name) {
                                return self.proc_target_from_ref(proc_ref, prefer_here);
                            }
                        }
                        return None;
                    }
                    // Shorthand proc override header or path `/type/proc_name(...)`
                    if self.tree.find(&norm).is_none() {
                        if let Some((owner, name)) = norm.rsplit_once('/') {
                            let ty = if owner.is_empty() {
                                Some(self.tree.root())
                            } else {
                                self.tree.find(owner)
                            };
                            if let Some(t) = ty {
                                let on_decl_header = enclosing_proc.is_some_and(|pr| {
                                    pr.start_line == line1 && pr.proc_name == name
                                });
                                if followed_by_paren || on_decl_header {
                                    if let Some(proc_ref) = t.get_proc(name) {
                                        return self.proc_target_from_ref(proc_ref, prefer_here);
                                    }
                                }
                            }
                        }
                    }
                }
                None
            }
            CursorTarget::Member { receiver, member } => {
                if receiver == "global" {
                    if followed_by_paren {
                        let proc_ref = self.tree.root().get_proc(&member)?;
                        return self.proc_target_from_ref(proc_ref, None);
                    }
                    return None;
                }
                let recv_ty = self
                    .resolve_receiver_type(&receiver, &current_type, enclosing_proc)
                    .or_else(|| self.resolve_overlay_local_type(&text, line0 as usize, &receiver));
                if let Some(ty) = recv_ty {
                    // Disambiguate `cell.charge` (var) vs `cell.charge(5)` (proc).
                    if !followed_by_paren
                        && (ty.get_var_declaration(&member).is_some()
                            || ty.get_value(&member).is_some())
                    {
                        return None;
                    }
                    if let Some(proc_ref) = ty.get_proc(&member) {
                        return self.proc_target_from_ref(proc_ref, None);
                    }
                    return None;
                }
                // Untyped receiver `x.foo(...)` -> resolve unique user proc family if possible.
                if followed_by_paren {
                    if let Some(proc_ref) = self.find_unique_user_proc_by_name(&member) {
                        return self.proc_target_from_ref(proc_ref, None);
                    }
                }
                None
            }
            CursorTarget::Ident(ident) => {
                // Direct indented proc declaration header inside a type block:
                if let Some(pr) = enclosing_proc {
                    if pr.start_line == line1 && pr.proc_name == ident {
                        let ty = if pr.type_path.is_empty() {
                            Some(self.tree.root())
                        } else {
                            self.tree.find(&pr.type_path)
                        }?;
                        if let Some(proc_ref) = ty.get_proc(&ident) {
                            return self.proc_target_from_ref(proc_ref, prefer_here);
                        }
                    }
                }
                if !followed_by_paren {
                    return None;
                }
                if !current_type.is_empty() {
                    if let Some(ty) = self.tree.find(&current_type) {
                        if let Some(proc_ref) = ty.get_proc(&ident) {
                            return self.proc_target_from_ref(proc_ref, None);
                        }
                    }
                }
                if let Some(proc_ref) = self.tree.root().get_proc(&ident) {
                    return self.proc_target_from_ref(proc_ref, None);
                }
                None
            }
        }
    }

    fn find_unique_user_proc_by_name<'a>(&'a self, proc_name: &str) -> Option<ProcRef<'a>> {
        let mut found: Option<ProcRef<'a>> = None;
        let mut found_root: Option<String> = None;
        for ty in self.tree.iter_types() {
            if ty.is_root() {
                continue;
            }
            if let Some(tp) = ty.procs.get(proc_name) {
                if tp.value.iter().all(|v| v.location.is_builtins()) {
                    continue;
                }
                let root = self.declaring_root_for_proc(&ty.path, proc_name);
                match &found_root {
                    None => {
                        found_root = Some(root);
                        found = ty.get_proc(proc_name);
                    }
                    Some(existing) if *existing == root => {
                        // Prefer the base declaring root inside the same family.
                        if ty.path == root {
                            found = ty.get_proc(proc_name);
                        }
                    }
                    Some(_) => return None, // Ambiguous across multiple unrelated type families.
                }
            }
        }
        found
    }

    fn source_files_for_scan(&self, overlays: &HashMap<PathBuf, String>) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for p in &self.included_files {
            if seen.insert(p.clone()) {
                out.push(p.clone());
            }
        }
        for p in self.file_paths.values() {
            if seen.insert(p.clone()) {
                out.push(p.clone());
            }
        }
        for p in overlays.keys() {
            let norm = normalize_path(p);
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Incoming Call Resolution (Direct Calls, PROC_REF, ..() Overrides, Signals, Components)
// ---------------------------------------------------------------------------

impl WorkspaceIndex {
    fn collect_incoming_call_groups(
        &self,
        target: &ProcTarget,
        overlays: &HashMap<PathBuf, String>,
        cap: usize,
    ) -> Vec<IncomingEdgeGroup> {
        let mut by_caller: HashMap<(PathBuf, u32, String, String), IncomingEdgeGroup> =
            HashMap::new();
        let mut registered_signals: Vec<String> = Vec::new();
        let mut registered_signals_set: HashSet<String> = HashSet::new();

        let declaring_root = self.declaring_root_for_proc(&target.type_path, &target.proc_name);
        let is_global = target.type_path.is_empty();

        // Phase 1: Child overrides & same-type override chains calling `..()`
        self.collect_parent_call_incoming(target, overlays, &mut |caller, range| {
            insert_incoming_hit(&mut by_caller, caller, range, EdgeKind::Override, None, false, cap);
        });

        // Phase 2: Direct calls & `PROC_REF` / `TYPE_PROC_REF` / `GLOBAL_PROC_REF` across workspace
        let files = self.source_files_for_scan(overlays);
        for file in &files {
            if by_caller.len() >= cap {
                break;
            }
            let Some(text) = self.read_text(file, overlays) else {
                continue;
            };
            if !text.contains(target.proc_name.as_str()) {
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            let mut scan_state = CodeScanState::default();

            for (line_idx, line) in lines.iter().enumerate() {
                let line0 = line_idx as u32;
                let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                if !line.contains(target.proc_name.as_str()) {
                    continue;
                }

                let mut enc_cache: Option<(String, Option<&ProcRange>)> = None;

                for (span_start, span_end) in code_spans {
                    for rel_col in find_ident_in_slice(&line[span_start..span_end], &target.proc_name)
                    {
                        let abs_byte = span_start + rel_col;
                        let (cur_ty, enc_proc) = enc_cache
                            .get_or_insert_with(|| self.enclosing_type_at(file, line0 + 1, &text));

                        // Skip declaration header of the proc itself (still allow default-arg calls & recursive body calls).
                        if let Some(pr) = *enc_proc {
                            if is_proc_header_name(line, abs_byte, line0 + 1, pr) {
                                continue;
                            }
                        } else {
                            // Still check top-level/var-level signal registrations (`var/list/sigs = list(COMSIG_* = PROC_REF(target))`).
                            if let Some((ref_owner, ref_proc)) =
                                extract_proc_ref_target(line, abs_byte, cur_ty)
                            {
                                if ref_proc == target.proc_name
                                    && type_paths_compatible(&ref_owner, &target.type_path)
                                {
                                    for sig in self.extract_registered_signals_at(
                                        &lines, line_idx, abs_byte,
                                    ) {
                                        if registered_signals_set.insert(sig.clone()) {
                                            registered_signals.push(sig);
                                        }
                                    }
                                }
                            }
                            continue;
                        }

                        let pr = enc_proc.unwrap();
                        let Some(edge_kind) = self.classify_incoming_occurrence(
                            line,
                            abs_byte,
                            target,
                            &declaring_root,
                            is_global,
                            cur_ty,
                            pr,
                            &text,
                            line0 as usize,
                        ) else {
                            continue;
                        };

                        // If this occurrence is a PROC_REF / .proc/ reference, check for signal registrations!
                        if edge_kind == EdgeKind::ProcRef {
                            for sig in
                                self.extract_registered_signals_at(&lines, line_idx, abs_byte)
                            {
                                if registered_signals_set.insert(sig.clone()) {
                                    registered_signals.push(sig);
                                }
                            }
                        }

                        let caller = self.proc_target_from_range(file, pr);
                        let col_utf16 = byte_to_utf16_col(line, abs_byte);
                        let range = LspRange::single_line(
                            line0,
                            col_utf16,
                            target.proc_name.encode_utf16().count() as u32,
                        );
                        insert_incoming_hit(&mut by_caller, caller, range, edge_kind, None, false, cap);
                    }
                }
            }
        }

        // Phase 3: DCS Signal Edges (`SEND_SIGNAL(..., COMSIG_*)` -> registered handler proc!)
        if by_caller.len() < cap {
            for sig in registered_signals.iter().take(10) {
                if by_caller.len() >= cap {
                    break;
                }
                let emitters = self.find_signal_emitters(sig, &files, overlays, cap);
                for (caller, range) in emitters {
                    insert_incoming_hit(
                        &mut by_caller,
                        caller,
                        range,
                        EdgeKind::Signal,
                        Some(sig),
                        false,
                        cap,
                    );
                }
            }
        }

        // Phase 4: Component/Element `AddComponent`/`LoadComponent`/`AddElement` callers
        // when target is `/datum/component/*/Initialize` or `/datum/element/*/Attach`.
        if is_component_entry(&target.type_path, &target.proc_name) && by_caller.len() < cap {
            let attachers =
                self.find_component_attachers(&target.type_path, &files, overlays, cap);
            for (caller, range) in attachers {
                insert_incoming_hit(
                    &mut by_caller,
                    caller,
                    range,
                    EdgeKind::Component,
                    None,
                    true,
                    cap,
                );
            }
        }

        let mut groups: Vec<IncomingEdgeGroup> = by_caller.into_values().collect();
        for g in &mut groups {
            g.ranges.sort();
            g.signals.sort();
        }
        groups.sort_by(|a, b| {
            let rank = |k: EdgeKind| match k {
                EdgeKind::Call => 0u8,
                EdgeKind::Override => 1,
                EdgeKind::Component => 2,
                EdgeKind::ProcRef => 3,
                EdgeKind::Signal => 4,
            };
            rank(a.edge_kind)
                .cmp(&rank(b.edge_kind))
                .then_with(|| a.caller.file.cmp(&b.caller.file))
                .then_with(|| a.caller.start_line1.cmp(&b.caller.start_line1))
                .then_with(|| a.caller.proc_name.cmp(&b.caller.proc_name))
        });
        groups.truncate(cap);
        groups
    }

    fn collect_parent_call_incoming<F>(
        &self,
        target: &ProcTarget,
        overlays: &HashMap<PathBuf, String>,
        on_hit: &mut F,
    ) where
        F: FnMut(ProcTarget, LspRange),
    {
        if target.type_path.is_empty() {
            return;
        }
        let sub_prefix = format!("{}/", target.type_path);
        for ty in self.tree.iter_types() {
            if ty.is_root() {
                continue;
            }
            let is_same = ty.path == target.type_path;
            let is_sub = ty.path.starts_with(&sub_prefix);
            if !is_same && !is_sub {
                continue;
            }
            let Some(tp) = ty.procs.get(&target.proc_name) else {
                continue;
            };
            let kind = tp
                .declaration
                .as_ref()
                .map(|d| d.kind)
                .or_else(|| {
                    ty.get_proc_declaration(&target.proc_name)
                        .map(|d| d.kind)
                })
                .unwrap_or(ProcDeclKind::Proc);

            for (idx, pv) in tp.value.iter().enumerate() {
                if pv.location.is_builtins() {
                    continue;
                }
                let chains_to_target = if is_same {
                    // Same-type override chain: `tp.value[idx]` calls `tp.value[idx - 1]` via `..()`.
                    idx > 0
                        && tp.value[idx - 1].location.line == target.start_line1
                        && self
                            .location_path(tp.value[idx - 1].location)
                            .is_some_and(|p| *p == target.file)
                } else if idx == 0 {
                    // First def on subtype: check if nearest ancestor defining `proc_name` is `target.type_path`.
                    let mut cur = ty.parent_type_without_root();
                    let mut immediate_parent_path = None;
                    while let Some(anc) = cur {
                        if anc.procs.contains_key(&target.proc_name) {
                            immediate_parent_path = Some(anc.path.clone());
                            break;
                        }
                        cur = anc.parent_type_without_root();
                    }
                    immediate_parent_path.as_deref() == Some(target.type_path.as_str())
                } else {
                    false
                };

                if !chains_to_target {
                    continue;
                }
                if !pv.code.as_deref().is_some_and(block_calls_parent) {
                    continue;
                }
                let Some(caller) =
                    self.proc_target_from_value(ty, &target.proc_name, kind, pv)
                else {
                    continue;
                };
                let ranges = self.find_parent_call_ranges_in_proc(&caller, overlays);
                if ranges.is_empty() {
                    on_hit(
                        caller.clone(),
                        LspRange::single_line(
                            caller.start_line1.saturating_sub(1),
                            caller.start_col1.saturating_sub(1),
                            2,
                        ),
                    );
                } else {
                    for r in ranges {
                        on_hit(caller.clone(), r);
                    }
                }
            }
        }
    }

    fn find_parent_call_ranges_in_proc(
        &self,
        proc_target: &ProcTarget,
        overlays: &HashMap<PathBuf, String>,
    ) -> Vec<LspRange> {
        let Some(text) = self.read_text(&proc_target.file, overlays) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut scan_state = CodeScanState::default();
        let start0 = proc_target.start_line1.saturating_sub(1);
        let end0 = proc_target.end_line1.saturating_sub(1);

        for (line_idx, line) in text.lines().enumerate() {
            let line0 = line_idx as u32;
            let code_spans = scan_code_spans_stateful(line, &mut scan_state);
            if line0 < start0 {
                continue;
            }
            if line0 > end0 {
                break;
            }
            for (s, e) in code_spans {
                let slice = &line[s..e];
                let bytes = slice.as_bytes();
                let mut i = 0usize;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'.' && bytes[i + 1] == b'.' {
                        let prev_dot = i > 0 && bytes[i - 1] == b'.';
                        let mut j = i + 2;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if !prev_dot && j < bytes.len() && bytes[j] == b'(' {
                            let col = byte_to_utf16_col(line, s + i);
                            out.push(LspRange::single_line(line0, col, 2));
                            i += 2;
                            continue;
                        }
                    }
                    i += 1;
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn classify_incoming_occurrence(
        &self,
        line: &str,
        abs_byte: usize,
        target: &ProcTarget,
        declaring_root: &str,
        is_global: bool,
        current_type: &str,
        enclosing_proc: &ProcRange,
        file_text: &str,
        line0: usize,
    ) -> Option<EdgeKind> {
        let bytes = line.as_bytes();
        let after_idx = abs_byte + target.proc_name.len();
        let prev_byte = abs_byte.checked_sub(1).map(|i| bytes[i]);
        let next_byte = bytes.get(after_idx).copied();
        let next_non_ws = line[after_idx..].trim_start().as_bytes().first().copied();
        let is_call_syntax = next_non_ws == Some(b'(');

        // 1. `PROC_REF(foo)` / `TYPE_PROC_REF(T, foo)` / `GLOBAL_PROC_REF(foo)`
        if let Some((ref_owner, ref_proc)) =
            extract_proc_ref_target(line, abs_byte, current_type)
        {
            if ref_proc == target.proc_name
                && self.receiver_matches_target(&ref_owner, target, declaring_root)
            {
                return Some(EdgeKind::ProcRef);
            }
            return None;
        }

        // 2. Path-delimited: `.proc/foo`, `/type/proc/foo`, `/proc/foo`
        if prev_byte == Some(b'/') || next_byte == Some(b'/') {
            if next_byte == Some(b'/') {
                return None;
            }
            let mut p_start = abs_byte;
            while p_start > 0 && is_path_byte(bytes[p_start - 1]) {
                p_start -= 1;
            }
            let raw_path = &line[p_start..after_idx];
            if raw_path.starts_with("var/") || raw_path.contains("/var/") {
                return None;
            }
            // `.proc/foo` or `.verb/foo`
            if p_start >= 1
                && bytes[p_start - 1] == b'.'
                && (raw_path.starts_with("proc/") || raw_path.starts_with("verb/"))
            {
                // Check for `/type.proc/foo` vs bare `.proc/foo`
                let mut t_end = p_start - 1;
                while t_end > 0 && bytes[t_end - 1].is_ascii_whitespace() {
                    t_end -= 1;
                }
                let mut t_start = t_end;
                while t_start > 0 && is_path_byte(bytes[t_start - 1]) {
                    t_start -= 1;
                }
                let explicit_owner = &line[t_start..t_end];
                let owner = if explicit_owner.starts_with('/') {
                    explicit_owner
                } else {
                    current_type
                };
                if self.receiver_matches_target(owner, target, declaring_root) {
                    return Some(EdgeKind::ProcRef);
                }
                return None;
            }
            let norm = normalize_dm_path(raw_path, current_type);
            if let Some((owner, marker, _)) = split_member_path(&norm) {
                if marker != "proc" && marker != "verb" {
                    return None;
                }
                if is_proc_header_name(line, abs_byte, line0 as u32 + 1, enclosing_proc) {
                    return None;
                }
                if self.receiver_matches_target(owner, target, declaring_root) {
                    return Some(if is_call_syntax {
                        EdgeKind::Call
                    } else {
                        EdgeKind::ProcRef
                    });
                }
            }
            return None;
        }

        // 3. Member call or scope call: `recv.foo(...)`, `recv?.foo(...)`, `recv:foo(...)`, `Type::foo(...)`, `::foo(...)`
        if matches!(prev_byte, Some(b'.' | b':')) {
            if prev_byte == Some(b':') && abs_byte >= 2 && bytes[abs_byte - 2] == b':' {
                let mut t_end = abs_byte - 2;
                while t_end > 0 && bytes[t_end - 1].is_ascii_whitespace() {
                    t_end -= 1;
                }
                let mut t_start = t_end;
                while t_start > 0 && is_path_byte(bytes[t_start - 1]) {
                    t_start -= 1;
                }
                let scope_ty = line[t_start..t_end].trim();
                if scope_ty.is_empty() {
                    // Unary global `::foo(...)`
                    return (is_global && is_call_syntax).then_some(EdgeKind::Call);
                }
                if scope_ty.starts_with('/')
                    && self.receiver_matches_target(scope_ty, target, declaring_root)
                {
                    return Some(if is_call_syntax {
                        EdgeKind::Call
                    } else {
                        EdgeKind::ProcRef
                    });
                }
                return None;
            }

            if !is_call_syntax {
                return None;
            }
            let mut recv_end = abs_byte - 1;
            if recv_end > 0 && bytes[recv_end - 1] == b'?' {
                recv_end -= 1;
            }
            let mut recv_start = recv_end;
            while recv_start > 0
                && (is_ident_byte(bytes[recv_start - 1]) || bytes[recv_start - 1] == b'.')
            {
                recv_start -= 1;
            }
            let receiver = line[recv_start..recv_end].trim();
            if receiver == "global" {
                return is_global.then_some(EdgeKind::Call);
            }
            if is_global {
                return None;
            }
            let recv_ty = self
                .resolve_receiver_type(receiver, current_type, Some(enclosing_proc))
                .or_else(|| self.resolve_overlay_local_type(file_text, line0, receiver));
            if let Some(rty) = recv_ty {
                if self.receiver_matches_target(&rty.path, target, declaring_root) {
                    return Some(EdgeKind::Call);
                }
                return None;
            }
            // Untyped receiver `x.foo(...)` on non-global proc: accept conservatively.
            return Some(EdgeKind::Call);
        }

        // 4. Bare call: `foo(...)`
        if !is_call_syntax {
            return None;
        }
        if is_proc_header_name(line, abs_byte, line0 as u32 + 1, enclosing_proc) {
            return None;
        }

        if is_global {
            // Bare call in a type that shadows the global proc with a member proc calls the member, not global.
            if !current_type.is_empty() {
                if let Some(ty) = self.tree.find(current_type) {
                    if ty.get_proc(&target.proc_name).is_some() {
                        return None;
                    }
                }
            }
            return Some(EdgeKind::Call);
        }

        // Member bare call inside `current_type`: resolves on `src` (`current_type`).
        if current_type.is_empty() {
            return None;
        }
        if self.receiver_matches_target(current_type, target, declaring_root) {
            return Some(EdgeKind::Call);
        }
        None
    }

    /// Returns `true` if a call on static receiver type `recv_path` can dispatch to `target`.
    fn receiver_matches_target(
        &self,
        recv_path: &str,
        target: &ProcTarget,
        _declaring_root: &str,
    ) -> bool {
        if target.type_path.is_empty() {
            return recv_path.is_empty();
        }
        if recv_path.is_empty() {
            return false;
        }
        if recv_path == target.type_path {
            return true;
        }
        // Polymorphic dispatch: `recv_path` is an ancestor of `target.type_path` (e.g. `atom.foo()` can hit `/obj/bar/foo`).
        if target
            .type_path
            .strip_prefix(recv_path)
            .is_some_and(|rest| rest.starts_with('/'))
        {
            return self
                .tree
                .find(recv_path)
                .is_some_and(|t| t.get_proc(&target.proc_name).is_some());
        }
        // Inherited dispatch: `recv_path` is a subtype of `target.type_path` that does NOT override `proc_name` itself.
        if recv_path
            .strip_prefix(target.type_path.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
        {
            return self
                .tree
                .find(recv_path)
                .and_then(|t| t.get_proc(&target.proc_name))
                .is_some_and(|pr| pr.ty().path == target.type_path);
        }
        false
    }

    /// Extract signal names (`COMSIG_*` or known macro constants) registered at `(line_idx, abs_byte)`
    /// via `RegisterSignal(...)`, `RegisterSignals(...)`, or `COMSIG_* = PROC_REF(...)`.
    fn extract_registered_signals_at(
        &self,
        lines: &[&str],
        line_idx: usize,
        abs_byte: usize,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let line = strip_line_comment(lines[line_idx]);

        // Pattern 1: Associative list entry `COMSIG_FOO = PROC_REF(handler)` on this line.
        if let Some((lhs, _rhs)) = line.split_once('=') {
            for sig in self.extract_signal_idents_from_expr(lhs) {
                if !out.contains(&sig) {
                    out.push(sig);
                }
            }
        }

        // Pattern 2: Enclosing `RegisterSignal(...)` / `RegisterSignals(...)` call (single- or multi-line).
        if let Some((call_kind, start_line)) = find_enclosing_call_in_lines(
            lines,
            line_idx,
            abs_byte,
            &["RegisterSignal", "RegisterSignals"],
        ) {
            if let Some(call_text) = extract_call_starting_at(lines, start_line, &call_kind) {
                if let Some(open) = call_text.find('(') {
                    let inner = call_text[open + 1..].trim_end_matches(')');
                    let args = split_top_level_commas(inner);
                    if let Some(sig_arg) = args.get(1) {
                        for sig in self.extract_signal_idents_from_expr(sig_arg) {
                            if !out.contains(&sig) {
                                out.push(sig);
                            }
                        }
                    }
                }
            }
        }

        out
    }

    fn extract_signal_idents_from_expr(&self, expr: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut scan_state = CodeScanState::default();
        let spans = scan_code_spans_stateful(expr, &mut scan_state);
        let bytes = expr.as_bytes();
        for (s, e) in spans {
            let mut i = s;
            while i < e {
                if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                    let start = i;
                    i += 1;
                    while i < e && is_ident_byte(bytes[i]) {
                        i += 1;
                    }
                    let ident = &expr[start..i];
                    let is_signal = ident.starts_with("COMSIG_")
                        || (ident.len() >= 4
                            && ident
                                .bytes()
                                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                            && !matches!(
                                ident,
                                "TRUE" | "FALSE" | "PROC_REF" | "TYPE_PROC_REF" | "GLOBAL_PROC_REF"
                            )
                            && self.macros.contains_key(ident));
                    if is_signal && !out.iter().any(|x| x == ident) {
                        out.push(ident.to_owned());
                    }
                } else {
                    i += 1;
                }
            }
        }
        out
    }

    fn find_signal_emitters(
        &self,
        signal: &str,
        files: &[PathBuf],
        overlays: &HashMap<PathBuf, String>,
        limit: usize,
    ) -> Vec<(ProcTarget, LspRange)> {
        let mut out = Vec::new();
        for file in files {
            if out.len() >= limit {
                break;
            }
            let Some(text) = self.read_text(file, overlays) else {
                continue;
            };
            if !text.contains(signal) {
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            let mut scan_state = CodeScanState::default();
            for (line_idx, line) in lines.iter().enumerate() {
                let line0 = line_idx as u32;
                let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                if !line.contains(signal) {
                    continue;
                }
                let trimmed = line.trim();
                if trimmed.starts_with("#define") {
                    continue;
                }
                let mut hit_byte = None;
                for (s, e) in &code_spans {
                    if let Some(rel) = find_ident_in_slice(&line[*s..*e], signal).into_iter().next()
                    {
                        hit_byte = Some(*s + rel);
                        break;
                    }
                }
                let Some(abs_byte) = hit_byte else {
                    continue;
                };
                let is_emitter = line.contains("SEND_SIGNAL")
                    || line.contains("SEND_GLOBAL_SIGNAL")
                    || line.contains("_SendSignal")
                    || find_enclosing_call_in_lines(
                        &lines,
                        line_idx,
                        abs_byte,
                        &["SEND_SIGNAL", "SEND_GLOBAL_SIGNAL", "_SendSignal"],
                    )
                    .is_some();
                if !is_emitter {
                    continue;
                }
                let (_, enc_proc) = self.enclosing_type_at(file, line0 + 1, &text);
                let Some(pr) = enc_proc else {
                    continue;
                };
                let caller = self.proc_target_from_range(file, pr);
                let col = byte_to_utf16_col(line, abs_byte);
                let range = LspRange::single_line(line0, col, signal.encode_utf16().count() as u32);
                out.push((caller, range));
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    fn find_signal_listeners(
        &self,
        signal: &str,
        files: &[PathBuf],
        overlays: &HashMap<PathBuf, String>,
        limit: usize,
    ) -> Vec<ProcTarget> {
        let mut out = Vec::new();
        let mut seen: HashSet<(PathBuf, u32, String, String)> = HashSet::new();
        for file in files {
            if out.len() >= limit {
                break;
            }
            let Some(text) = self.read_text(file, overlays) else {
                continue;
            };
            if !text.contains(signal) {
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            let mut scan_state = CodeScanState::default();
            for (line_idx, line) in lines.iter().enumerate() {
                let line0 = line_idx as u32;
                let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                if !line.contains(signal) {
                    continue;
                }
                let trimmed = line.trim();
                if trimmed.starts_with("#define") {
                    continue;
                }
                let hit_byte = code_spans.iter().find_map(|&(s, e)| {
                    find_ident_in_slice(&line[s..e], signal)
                        .into_iter()
                        .next()
                        .map(|rel| s + rel)
                });
                let Some(abs_byte) = hit_byte else {
                    continue;
                };
                if line.contains("SEND_SIGNAL")
                    || line.contains("SEND_GLOBAL_SIGNAL")
                    || line.contains("UnregisterSignal")
                {
                    continue;
                }
                let enclosing_reg = find_enclosing_call_in_lines(
                    &lines,
                    line_idx,
                    abs_byte,
                    &["RegisterSignal", "RegisterSignals"],
                );
                let is_listener_site = enclosing_reg.is_some()
                    || line.contains("RegisterSignal")
                    || line.contains("RegisterSignals")
                    || line.contains("PROC_REF(")
                    || line.contains("TYPE_PROC_REF(")
                    || line.contains("GLOBAL_PROC_REF(")
                    || line.contains(".proc/");
                if !is_listener_site {
                    continue;
                }
                let (enc_ty, _) = self.enclosing_type_at(file, line0 + 1, &text);
                let target_opt = if let Some((ref call_kind, start_l)) = enclosing_reg {
                    extract_call_starting_at(&lines, start_l, call_kind).and_then(|call_snip| {
                        let open = call_snip.find('(')?;
                        let inner = call_snip[open + 1..].trim_end_matches(')');
                        let args = split_top_level_commas(inner);
                        let handler_arg = args.get(2)?;
                        self.extract_listener_target_from_str(handler_arg, &enc_ty)
                    })
                } else {
                    self.extract_listener_target_from_str(strip_line_comment(line), &enc_ty)
                        .or_else(|| {
                            let next_l = lines.get(line_idx + 1).copied().unwrap_or("");
                            self.extract_listener_target_from_str(
                                strip_line_comment(next_l),
                                &enc_ty,
                            )
                        })
                };
                if let Some(target) = target_opt {
                    if seen.insert(target.key()) {
                        out.push(target);
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    fn extract_listener_target_from_str(
        &self,
        expr: &str,
        enclosing_type: &str,
    ) -> Option<ProcTarget> {
        for needle in [
            "TYPE_PROC_REF(",
            "TYPE_VERB_REF(",
            "PROC_REF(",
            "VERB_REF(",
            "GLOBAL_PROC_REF(",
            ".proc/",
            ".verb/",
        ] {
            if let Some(pos) = expr.find(needle) {
                let after = &expr[pos + needle.len()..];
                let (owner_ty, proc_name) = match needle {
                    "TYPE_PROC_REF(" | "TYPE_VERB_REF(" => {
                        let inner = after.split(')').next().unwrap_or("");
                        let Some((ty_raw, p_raw)) = inner.split_once(',') else {
                            continue;
                        };
                        let ty_clean = ty_raw.trim().trim_end_matches('/');
                        let owner = if ty_clean.starts_with('/') {
                            ty_clean.to_owned()
                        } else {
                            format!("/{ty_clean}")
                        };
                        (owner, p_raw.trim().to_owned())
                    }
                    "GLOBAL_PROC_REF(" => {
                        let p = after.split(')').next().unwrap_or("").trim().to_owned();
                        (String::new(), p)
                    }
                    "PROC_REF(" | "VERB_REF(" => {
                        let p = after.split(')').next().unwrap_or("").trim().to_owned();
                        (enclosing_type.to_owned(), p)
                    }
                    _ => {
                        let end = after
                            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .unwrap_or(after.len());
                        (enclosing_type.to_owned(), after[..end].to_owned())
                    }
                };
                if proc_name.is_empty() {
                    continue;
                }
                let ty = if owner_ty.is_empty() {
                    Some(self.tree.root())
                } else {
                    self.tree.find(&owner_ty)
                };
                if let Some(proc_ref) = ty.and_then(|t| t.get_proc(&proc_name)) {
                    if let Some(target) = self.proc_target_from_ref(proc_ref, None) {
                        return Some(target);
                    }
                }
            }
        }
        None
    }

    fn find_component_attachers(
        &self,
        comp_type_path: &str,
        files: &[PathBuf],
        overlays: &HashMap<PathBuf, String>,
        limit: usize,
    ) -> Vec<(ProcTarget, LspRange)> {
        let mut out = Vec::new();
        for file in files {
            if out.len() >= limit {
                break;
            }
            let Some(text) = self.read_text(file, overlays) else {
                continue;
            };
            if !text.contains(comp_type_path) {
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            let mut scan_state = CodeScanState::default();
            for (line_idx, line) in lines.iter().enumerate() {
                let line0 = line_idx as u32;
                let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                if !line.contains(comp_type_path) {
                    continue;
                }
                let hit_byte = code_spans.iter().find_map(|&(s, e)| {
                    find_exact_typepath_in_slice(&line[s..e], comp_type_path).map(|rel| s + rel)
                });
                let Some(abs_byte) = hit_byte else {
                    continue;
                };
                let is_attach = find_attach_call_on_line(line, &code_spans).is_some()
                    || find_enclosing_call_in_lines(
                        &lines,
                        line_idx,
                        abs_byte,
                        &[
                            "AddComponent",
                            "_AddComponent",
                            "LoadComponent",
                            "_LoadComponent",
                            "AddElement",
                            "_AddElement",
                        ],
                    )
                    .is_some();
                if !is_attach {
                    continue;
                }
                let (_, enc_proc) = self.enclosing_type_at(file, line0 + 1, &text);
                let Some(pr) = enc_proc else {
                    continue;
                };
                let caller = self.proc_target_from_range(file, pr);
                let col = byte_to_utf16_col(line, abs_byte);
                let range = LspRange::single_line(
                    line0,
                    col,
                    comp_type_path.encode_utf16().count() as u32,
                );
                out.push((caller, range));
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Outgoing Call Resolution (AST Block Walker + Component/Element + Signal Listeners)
// ---------------------------------------------------------------------------

impl WorkspaceIndex {
    fn collect_outgoing_call_groups(
        &self,
        source: &ProcTarget,
        overlays: &HashMap<PathBuf, String>,
        cap: usize,
    ) -> Vec<OutgoingEdgeGroup> {
        let owner = if source.type_path.is_empty() {
            Some(self.tree.root())
        } else {
            self.tree.find(&source.type_path)
        };
        let Some(owner_ty) = owner else {
            return Vec::new();
        };
        let Some(tp) = owner_ty.procs.get(&source.proc_name) else {
            return Vec::new();
        };
        let (val_idx, pv) = tp
            .value
            .iter()
            .enumerate()
            .find(|(_, v)| {
                v.location.line == source.start_line1
                    && self
                        .location_path(v.location)
                        .is_some_and(|p| *p == source.file)
            })
            .or_else(|| tp.value.iter().enumerate().next_back())
            .unzip();
        let (Some(val_idx), Some(pv)) = (val_idx, pv) else {
            return Vec::new();
        };

        let mut by_target: HashMap<(PathBuf, u32, String, String), OutgoingEdgeGroup> =
            HashMap::new();
        let source_text = self.read_text(&source.file, overlays);
        let source_lines: Vec<&str> = source_text
            .as_deref()
            .map(|t| t.lines().collect())
            .unwrap_or_default();

        // 1. Walk parsed AST `Block` of `pv`.
        if let Some(block) = pv.code.as_deref() {
            let mut walker = OutgoingAstWalker {
                index: self,
                owner: owner_ty,
                proc_name: &source.proc_name,
                val_idx,
                proc_val: pv,
                source_file: &source.file,
                source_lines: &source_lines,
                scopes: vec![HashMap::new()],
                hits: Vec::new(),
            };
            for param in pv.parameters.iter() {
                let pty = (!param.var_type.type_path.is_empty())
                    .then(|| format!("/{}", param.var_type.type_path.join("/")));
                walker.scopes[0].insert(param.name.clone(), pty);
            }
            for param in pv.parameters.iter() {
                if let Some(ref def_expr) = param.default {
                    walker.walk_expr(def_expr, param.location);
                }
            }
            walker.walk_block(block);

            for (target, range, edge_kind, edge_label) in walker.hits {
                insert_outgoing_group(
                    &mut by_target,
                    target,
                    range,
                    edge_kind,
                    edge_label,
                    None,
                    cap,
                );
            }
        }

        // 2. Scan raw source slice of this proc for `SEND_SIGNAL` / `SEND_GLOBAL_SIGNAL`
        //    (and backup `AddComponent`/`AddElement` macro calls that expanded opaquely).
        if !source_lines.is_empty() {
            let start0 = source.start_line1.saturating_sub(1) as usize;
            let end0 = (source.end_line1 as usize).min(source_lines.len());
            if start0 < end0 {
                let mut emitted_signals: Vec<(String, LspRange)> = Vec::new();
                let mut comp_sites: Vec<(String, &'static str, LspRange)> = Vec::new();
                let mut scan_state = CodeScanState::default();

                for (idx, line) in source_lines.iter().enumerate().take(end0) {
                    let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                    if idx < start0 {
                        continue;
                    }
                    let line0 = idx as u32;

                    // Detect `SEND_SIGNAL(...)` / `SEND_GLOBAL_SIGNAL(...)`
                    for kw in ["SEND_SIGNAL", "SEND_GLOBAL_SIGNAL"] {
                        if code_spans
                            .iter()
                            .any(|&(s, e)| has_call_ident_in_slice(&line[s..e], kw))
                        {
                            if let Some(call_snip) = extract_call_starting_at(&source_lines, idx, kw)
                            {
                                if let Some(open) = call_snip.find('(') {
                                    let inner = call_snip[open + 1..].trim_end_matches(')');
                                    let args = split_top_level_commas(inner);
                                    let sig_arg_idx = if kw == "SEND_GLOBAL_SIGNAL" { 0 } else { 1 };
                                    if let Some(sig_arg) = args.get(sig_arg_idx) {
                                        for sig in self.extract_signal_idents_from_expr(sig_arg) {
                                            let col = line
                                                .find(&sig)
                                                .or_else(|| line.find(kw))
                                                .map(|b| byte_to_utf16_col(line, b))
                                                .unwrap_or(0);
                                            let range = LspRange::single_line(
                                                line0,
                                                col,
                                                sig.encode_utf16().count() as u32,
                                            );
                                            emitted_signals.push((sig, range));
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Backup `AddComponent` / `LoadComponent` / `AddElement` scan in raw source
                    if let Some(kw) = find_attach_call_on_line(line, &code_spans) {
                        if let Some(call_snip) = extract_call_starting_at(&source_lines, idx, kw) {
                            if let Some(comp_ty) = extract_first_typepath_arg(&call_snip) {
                                let col = line
                                    .find(&comp_ty)
                                    .or_else(|| line.find(kw))
                                    .map(|b| byte_to_utf16_col(line, b))
                                    .unwrap_or(0);
                                let range = LspRange::single_line(
                                    line0,
                                    col,
                                    comp_ty.encode_utf16().count() as u32,
                                );
                                comp_sites.push((comp_ty, kw, range));
                            }
                        }
                    }
                }

                // Resolve component/element targets discovered in raw source (deduplicated with AST).
                for (comp_ty, kw, range) in comp_sites {
                    let init_name = if kw.contains("Element") || comp_ty.starts_with("/datum/element")
                    {
                        "Attach"
                    } else {
                        "Initialize"
                    };
                    if let Some(proc_ref) = self
                        .tree
                        .find(&comp_ty)
                        .and_then(|t| t.get_proc(init_name))
                    {
                        if let Some(target) = self.proc_target_from_ref(proc_ref, None) {
                            let lbl = if kw.contains("Element") {
                                "AddElement"
                            } else {
                                "AddComponent"
                            };
                            insert_outgoing_group(
                                &mut by_target,
                                target,
                                range,
                                EdgeKind::Component,
                                lbl.to_owned(),
                                None,
                                cap,
                            );
                        }
                    }
                }

                // Resolve listeners for every emitted signal.
                if !emitted_signals.is_empty() {
                    let files = self.source_files_for_scan(overlays);
                    let mut seen_sigs: HashSet<String> = HashSet::new();
                    for (sig, range) in emitted_signals {
                        if !seen_sigs.insert(sig.clone()) {
                            // Still attach the range if listeners already exist for this signal.
                            for grp in by_target.values_mut() {
                                if grp.signals.contains(&sig) && !grp.ranges.contains(&range) {
                                    grp.ranges.push(range.clone());
                                }
                            }
                            continue;
                        }
                        let listeners = self.find_signal_listeners(&sig, &files, overlays, cap);
                        for listener in listeners {
                            insert_outgoing_group(
                                &mut by_target,
                                listener,
                                range.clone(),
                                EdgeKind::Signal,
                                format!("signal {sig}"),
                                Some(&sig),
                                cap,
                            );
                        }
                    }
                }
            }
        }

        let mut groups: Vec<OutgoingEdgeGroup> = by_target.into_values().collect();
        for g in &mut groups {
            g.ranges.sort();
            g.signals.sort();
        }
        groups.sort_by(|a, b| {
            let first_a = a.ranges.first();
            let first_b = b.ranges.first();
            first_a
                .cmp(&first_b)
                .then_with(|| a.target.type_path.cmp(&b.target.type_path))
                .then_with(|| a.target.proc_name.cmp(&b.target.proc_name))
        });
        groups.truncate(cap);
        groups
    }
}

fn insert_incoming_hit(
    by_caller: &mut HashMap<(PathBuf, u32, String, String), IncomingEdgeGroup>,
    caller: ProcTarget,
    range: LspRange,
    edge_kind: EdgeKind,
    signal: Option<&str>,
    is_comp: bool,
    cap: usize,
) {
    let key = caller.key();
    if !by_caller.contains_key(&key) && by_caller.len() >= cap {
        return;
    }
    let entry = by_caller.entry(key).or_insert_with(|| IncomingEdgeGroup {
        caller,
        ranges: Vec::new(),
        edge_kind,
        signals: Vec::new(),
        is_component_attach: is_comp,
    });
    if !entry.ranges.contains(&range) {
        entry.ranges.push(range);
    }
    if entry.edge_kind == EdgeKind::Signal && edge_kind != EdgeKind::Signal {
        entry.edge_kind = edge_kind;
    }
    if is_comp {
        entry.is_component_attach = true;
    }
    if let Some(sig) = signal {
        if !entry.signals.iter().any(|s| s == sig) {
            entry.signals.push(sig.to_owned());
        }
    }
}

fn insert_outgoing_group(
    by_target: &mut HashMap<(PathBuf, u32, String, String), OutgoingEdgeGroup>,
    target: ProcTarget,
    range: LspRange,
    edge_kind: EdgeKind,
    edge_label: String,
    signal: Option<&str>,
    cap: usize,
) {
    let key = target.key();
    if !by_target.contains_key(&key) && by_target.len() >= cap {
        return;
    }
    let entry = by_target.entry(key).or_insert_with(|| OutgoingEdgeGroup {
        target,
        ranges: Vec::new(),
        edge_kind,
        edge_label: edge_label.clone(),
        signals: Vec::new(),
    });
    if !entry.ranges.contains(&range) {
        entry.ranges.push(range);
    }
    // Prefer direct call / override / component over proc_ref or pure signal.
    let rank = |k: EdgeKind| match k {
        EdgeKind::Call => 0u8,
        EdgeKind::Override => 1,
        EdgeKind::Component => 2,
        EdgeKind::ProcRef => 3,
        EdgeKind::Signal => 4,
    };
    if rank(edge_kind) < rank(entry.edge_kind) {
        entry.edge_kind = edge_kind;
        entry.edge_label = edge_label;
    }
    if let Some(sig) = signal {
        if !entry.signals.iter().any(|s| s == sig) {
            entry.signals.push(sig.to_owned());
        }
    }
}

struct OutgoingAstWalker<'a> {
    index: &'a WorkspaceIndex,
    owner: TypeRef<'a>,
    proc_name: &'a str,
    val_idx: usize,
    proc_val: &'a ProcValue,
    source_file: &'a Path,
    source_lines: &'a [&'a str],
    scopes: Vec<HashMap<String, Option<String>>>,
    hits: Vec<(ProcTarget, LspRange, EdgeKind, String)>,
}

impl<'a> OutgoingAstWalker<'a> {
    fn define_local(&mut self, name: &str, type_path: &[String], inferred: Option<TypeRef<'a>>) {
        if matches!(name, LOOP_VALUE | LOOP_KEY) || name.is_empty() {
            return;
        }
        let ty = if !type_path.is_empty() {
            Some(format!("/{}", type_path.join("/")))
        } else {
            inferred.filter(|t| !t.is_root()).map(|t| t.path.clone())
        };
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

    fn loc_to_range(&self, loc: Location, fallback: Location, needle: &str) -> LspRange {
        let effective = if !loc.is_builtins()
            && self
                .index
                .location_path(loc)
                .is_some_and(|p| p.as_path() == self.source_file)
        {
            loc
        } else if !fallback.is_builtins()
            && self
                .index
                .location_path(fallback)
                .is_some_and(|p| p.as_path() == self.source_file)
        {
            fallback
        } else {
            self.proc_val.location
        };
        let line0 = effective.line.saturating_sub(1);
        let raw_col0 = effective.column.saturating_sub(1) as u32;
        let len = needle.encode_utf16().count().max(1) as u32;

        // Refine column to exact `needle` occurrence on the source line when available.
        if let Some(line_str) = self.source_lines.get(line0 as usize) {
            let approx_byte = char_col_to_byte(line_str, raw_col0 as usize);
            if !needle.is_empty() {
                if needle == ".." {
                    if let Some(rel) = line_str[approx_byte..].find("..") {
                        let col = byte_to_utf16_col(line_str, approx_byte + rel);
                        return LspRange::single_line(line0, col, 2);
                    }
                    if let Some(pos) = line_str.find("..") {
                        let col = byte_to_utf16_col(line_str, pos);
                        return LspRange::single_line(line0, col, 2);
                    }
                } else {
                    if let Some(rel) =
                        find_ident_in_slice(&line_str[approx_byte..], needle).into_iter().next()
                    {
                        let col = byte_to_utf16_col(line_str, approx_byte + rel);
                        return LspRange::single_line(line0, col, len);
                    }
                    if let Some(pos) = find_ident_in_slice(line_str, needle).into_iter().next() {
                        let col = byte_to_utf16_col(line_str, pos);
                        return LspRange::single_line(line0, col, len);
                    }
                }
            }
        }
        LspRange::single_line(line0, raw_col0, len)
    }

    fn record_proc_ref(
        &mut self,
        proc_ref: ProcRef<'a>,
        loc: Location,
        fallback: Location,
        edge_kind: EdgeKind,
        edge_label: &str,
        needle: &str,
    ) {
        if proc_ref.is_builtin() || proc_ref.location.is_builtins() {
            return;
        }
        if let Some(target) = self.index.proc_target_from_ref(proc_ref, None) {
            let range = self.loc_to_range(loc, fallback, needle);
            self.hits
                .push((target, range, edge_kind, edge_label.to_owned()));
        }
    }

    fn try_record_component_call(
        &mut self,
        call_name: &str,
        args: &[Expression],
        loc: Location,
        fallback: Location,
    ) -> bool {
        if !matches!(
            call_name,
            "AddComponent"
                | "_AddComponent"
                | "LoadComponent"
                | "_LoadComponent"
                | "AddElement"
                | "_AddElement"
        ) {
            return false;
        }
        let Some(comp_path) = args.first().and_then(extract_prefab_path_from_arg) else {
            return false;
        };
        let is_element =
            call_name.contains("Element") || comp_path.starts_with("/datum/element");
        let entry_proc = if is_element { "Attach" } else { "Initialize" };
        let Some(proc_ref) = self
            .index
            .tree
            .find(&comp_path)
            .and_then(|t| t.get_proc(entry_proc))
        else {
            return false;
        };
        let lbl = if is_element {
            "AddElement"
        } else {
            "AddComponent"
        };
        let needle = comp_path.rsplit('/').next().unwrap_or(call_name);
        self.record_proc_ref(proc_ref, loc, fallback, EdgeKind::Component, lbl, needle);
        true
    }

    fn walk_block(&mut self, block: &[Spanned<Statement>]) {
        self.scopes.push(HashMap::new());
        for stmt in block {
            self.walk_stmt(&stmt.elem, stmt.location);
        }
        self.scopes.pop();
    }

    fn walk_stmt(&mut self, stmt: &Statement, loc: Location) {
        match stmt {
            Statement::Expr(e) | Statement::Throw(e) | Statement::Del(e) => {
                self.walk_expr(e, loc);
            }
            Statement::Return(e) | Statement::Crash(e) => {
                if let Some(expr) = e.as_deref() {
                    self.walk_expr(expr, loc);
                }
            }
            Statement::Var(v) => {
                let inferred = v.value.as_ref().and_then(|init| self.walk_expr(init, loc));
                self.define_local(v.name.as_str(), &v.var_type.type_path, inferred);
            }
            Statement::Vars(vs) => {
                for v in vs.iter() {
                    let inferred = v.value.as_ref().and_then(|init| self.walk_expr(init, loc));
                    self.define_local(v.name.as_str(), &v.var_type.type_path, inferred);
                }
            }
            Statement::While { condition, block } => {
                self.walk_expr(condition, loc);
                self.walk_block(block);
            }
            Statement::DoWhile { block, condition } => {
                self.walk_block(block);
                self.walk_expr(&condition.elem, condition.location);
            }
            Statement::If { arms, else_arm } => {
                for (cond, arm_block) in arms.iter() {
                    self.walk_expr(&cond.elem, cond.location);
                    self.walk_block(arm_block);
                }
                if let Some(else_block) = else_arm.as_deref() {
                    self.walk_block(else_block);
                }
            }
            Statement::ForInfinite { block }
            | Statement::Label { block, .. }
            | Statement::Block(block) => {
                self.walk_block(block);
            }
            Statement::Spawn { delay, block } => {
                if let Some(d) = delay.as_deref() {
                    self.walk_expr(d, loc);
                }
                self.walk_block(block);
            }
            Statement::ForLoop {
                init,
                test,
                inc,
                block,
            } => {
                self.scopes.push(HashMap::new());
                if let Some(init_stmt) = init.as_deref() {
                    self.walk_stmt(init_stmt, loc);
                }
                if let Some(test_expr) = test.as_deref() {
                    self.walk_expr(test_expr, loc);
                }
                if let Some(inc_stmt) = inc.as_deref() {
                    self.walk_stmt(inc_stmt, loc);
                }
                self.walk_block(block);
                self.scopes.pop();
            }
            Statement::ForList(fl) => {
                if let Some(ref in_list) = fl.in_list {
                    self.walk_expr(in_list, loc);
                }
                self.scopes.push(HashMap::new());
                if let Some(ref vt) = fl.var_type {
                    self.define_local(fl.name.as_str(), &vt.type_path, None);
                }
                for s in fl.block.iter() {
                    self.walk_stmt(&s.elem, s.location);
                }
                self.scopes.pop();
            }
            Statement::ForKeyValue(fkv) => {
                if let Some(ref in_list) = fkv.in_list {
                    self.walk_expr(in_list, loc);
                }
                self.scopes.push(HashMap::new());
                if let Some(ref vt) = fkv.var_type {
                    self.define_local(fkv.key.as_str(), &vt.type_path, None);
                    self.define_local(fkv.value.as_str(), &[], None);
                }
                for s in fkv.block.iter() {
                    self.walk_stmt(&s.elem, s.location);
                }
                self.scopes.pop();
            }
            Statement::ForRange(fr) => {
                self.walk_expr(&fr.start, loc);
                self.walk_expr(&fr.end, loc);
                if let Some(ref step) = fr.step {
                    self.walk_expr(step, loc);
                }
                self.scopes.push(HashMap::new());
                if let Some(ref vt) = fr.var_type {
                    self.define_local(fr.name.as_str(), &vt.type_path, None);
                }
                for s in fr.block.iter() {
                    self.walk_stmt(&s.elem, s.location);
                }
                self.scopes.pop();
            }
            Statement::Switch {
                input,
                cases,
                default,
            } => {
                self.walk_expr(input, loc);
                for (case_span, case_block) in cases.iter() {
                    for c in case_span.elem.iter() {
                        match c {
                            Case::Exact(e) => {
                                self.walk_expr(e, case_span.location);
                            }
                            Case::Range(a, b) => {
                                self.walk_expr(a, case_span.location);
                                self.walk_expr(b, case_span.location);
                            }
                        }
                    }
                    self.walk_block(case_block);
                }
                if let Some(def_block) = default.as_deref() {
                    self.walk_block(def_block);
                }
            }
            Statement::TryCatch {
                try_block,
                catch_params,
                catch_block,
            } => {
                self.walk_block(try_block);
                self.scopes.push(HashMap::new());
                for p in catch_params.iter() {
                    if let Some(name) = p.last() {
                        let start = usize::from(p.first().is_some_and(|s| s == "var"));
                        let tp = if p.len() > start + 1 {
                            &p[start..p.len() - 1]
                        } else {
                            &[]
                        };
                        self.define_local(name, tp, None);
                    }
                }
                for s in catch_block.iter() {
                    self.walk_stmt(&s.elem, s.location);
                }
                self.scopes.pop();
            }
            Statement::Setting { .. }
            | Statement::Continue(_)
            | Statement::Break(_)
            | Statement::Goto(_) => {}
        }
    }

    fn walk_args(&mut self, args: &[Expression], loc: Location) {
        for arg in args {
            if let Expression::AssignOp {
                op: AssignOp::Assign,
                lhs,
                rhs,
            } = arg
            {
                if matches!(lhs.as_term(), Some(Term::Ident(_))) {
                    self.walk_expr(rhs, loc);
                    continue;
                }
            }
            self.walk_expr(arg, loc);
        }
    }

    fn walk_expr(&mut self, expr: &Expression, fallback_loc: Location) -> Option<TypeRef<'a>> {
        match expr {
            Expression::Base { term, follow } => {
                let loc = if term.location.is_builtins() {
                    fallback_loc
                } else {
                    term.location
                };
                let (mut cur_ty, mut is_global_scope) = self.walk_term(&term.elem, loc);

                for f in follow.iter() {
                    let floc = if f.location.is_builtins() {
                        loc
                    } else {
                        f.location
                    };
                    match &f.elem {
                        Follow::Index(_, idx_expr) => {
                            self.walk_expr(idx_expr, floc);
                            cur_ty = None;
                            is_global_scope = false;
                        }
                        Follow::Unary(_) => {}
                        Follow::Field(_, field_name) => {
                            let fname = field_name.as_str();
                            if is_global_scope {
                                is_global_scope = false;
                                cur_ty = self
                                    .index
                                    .tree
                                    .root()
                                    .get_var_declaration(fname)
                                    .filter(|d| !d.var_type.type_path.is_empty())
                                    .and_then(|d| {
                                        let p = format!("/{}", d.var_type.type_path.join("/"));
                                        self.index.tree.find(&p)
                                    });
                            } else if let Some(ty) = cur_ty {
                                cur_ty = ty
                                    .get_var_declaration(fname)
                                    .filter(|d| !d.var_type.type_path.is_empty())
                                    .and_then(|d| {
                                        let p = format!("/{}", d.var_type.type_path.join("/"));
                                        self.index.tree.find(&p)
                                    });
                            }
                        }
                        Follow::StaticField(field_name) => {
                            let fname = field_name.as_str();
                            cur_ty = cur_ty.and_then(|ty| {
                                ty.get_var_declaration(fname)
                                    .filter(|d| !d.var_type.type_path.is_empty())
                                    .and_then(|d| {
                                        let p = format!("/{}", d.var_type.type_path.join("/"));
                                        self.index.tree.find(&p)
                                    })
                            });
                            is_global_scope = false;
                        }
                        Follow::Call(_, method_name, args) => {
                            self.walk_args(args, floc);
                            let mname = method_name.as_str();
                            if self.try_record_component_call(mname, args, floc, loc) {
                                cur_ty = None;
                                is_global_scope = false;
                                continue;
                            }
                            if mname == "_SendSignal" {
                                // Handled via signal listener resolution from raw source.
                                cur_ty = None;
                                is_global_scope = false;
                                continue;
                            }
                            if is_global_scope {
                                is_global_scope = false;
                                if let Some(pr) = self.index.tree.root().get_proc(mname) {
                                    self.record_proc_ref(
                                        pr,
                                        floc,
                                        loc,
                                        EdgeKind::Call,
                                        "calls",
                                        mname,
                                    );
                                    cur_ty = self.proc_return_type(pr);
                                } else {
                                    cur_ty = None;
                                }
                                continue;
                            }
                            if let Some(ty) = cur_ty {
                                if let Some(pr) = ty.get_proc(mname) {
                                    self.record_proc_ref(
                                        pr,
                                        floc,
                                        loc,
                                        EdgeKind::Call,
                                        "calls",
                                        mname,
                                    );
                                    cur_ty = self.proc_return_type(pr);
                                } else {
                                    cur_ty = None;
                                }
                            } else if let Some(pr) =
                                self.index.find_unique_user_proc_by_name(mname)
                            {
                                self.record_proc_ref(
                                    pr,
                                    floc,
                                    loc,
                                    EdgeKind::Call,
                                    "calls",
                                    mname,
                                );
                                cur_ty = self.proc_return_type(pr);
                            }
                        }
                        Follow::ProcReference(proc_name) => {
                            let pname = proc_name.as_str();
                            if let Some(ty) = cur_ty {
                                if let Some(pr) = ty.get_proc(pname) {
                                    self.record_proc_ref(
                                        pr,
                                        floc,
                                        loc,
                                        EdgeKind::ProcRef,
                                        "PROC_REF",
                                        pname,
                                    );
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
                self.walk_expr(lhs, fallback_loc);
                self.walk_expr(rhs, fallback_loc);
                None
            }
            Expression::AssignOp { lhs, rhs, .. } => {
                self.walk_expr(lhs, fallback_loc);
                self.walk_expr(rhs, fallback_loc)
            }
            Expression::TernaryOp { cond, if_, else_ } => {
                self.walk_expr(cond, fallback_loc);
                let a = self.walk_expr(if_, fallback_loc);
                let b = self.walk_expr(else_, fallback_loc);
                a.or(b)
            }
        }
    }

    fn walk_term(&mut self, term: &Term, loc: Location) -> (Option<TypeRef<'a>>, bool) {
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
                    "client" => return (self.index.tree.find("/client"), false),
                    "global" => return (None, true),
                    _ => {}
                }
                if let Some(opt_ty) = self.lookup_local(name) {
                    let ty = opt_ty.as_deref().and_then(|p| self.index.tree.find(p));
                    return (ty, false);
                }
                if !self.owner.is_root() {
                    if let Some(decl) = self.owner.get_var_declaration(name) {
                        let ty = (!decl.var_type.type_path.is_empty())
                            .then(|| format!("/{}", decl.var_type.type_path.join("/")))
                            .and_then(|p| self.index.tree.find(&p));
                        return (ty, false);
                    }
                }
                let root = self.index.tree.root();
                if let Some(decl) = root.get_var_declaration(name) {
                    let ty = (!decl.var_type.type_path.is_empty())
                        .then(|| format!("/{}", decl.var_type.type_path.join("/")))
                        .and_then(|p| self.index.tree.find(&p));
                    return (ty, false);
                }
                (None, false)
            }

            Term::GlobalIdent(ident) => {
                let ty = self
                    .index
                    .tree
                    .root()
                    .get_var_declaration(ident.as_str())
                    .filter(|d| !d.var_type.type_path.is_empty())
                    .and_then(|d| {
                        let p = format!("/{}", d.var_type.type_path.join("/"));
                        self.index.tree.find(&p)
                    });
                (ty, false)
            }

            Term::Expr(inner) => (self.walk_expr(inner, loc), false),

            Term::InterpString(_, parts) => {
                for (expr_opt, _) in parts.iter() {
                    if let Some(e) = expr_opt {
                        self.walk_expr(e, loc);
                    }
                }
                (None, false)
            }

            Term::Prefab(prefab) => {
                for (_, val) in prefab.vars.iter() {
                    self.walk_expr(val, loc);
                }
                // Check proc reference prefabs: `.proc/foo`, `/type.proc/foo`, `/type/proc/foo`, `/proc/foo`
                if let Some(marker_idx) = prefab
                    .path
                    .iter()
                    .position(|(_, seg)| seg == "proc" || seg == "verb")
                {
                    if let Some((_, pname)) = prefab.path.get(marker_idx + 1) {
                        let marker_op = prefab.path[marker_idx].0;
                        let owner_ty = if marker_idx == 0 {
                            if marker_op == PathOp::Dot {
                                Some(self.owner)
                            } else {
                                Some(self.index.tree.root())
                            }
                        } else {
                            let full = format!(
                                "/{}",
                                prefab.path[..marker_idx]
                                    .iter()
                                    .map(|(_, s)| s.as_str())
                                    .collect::<Vec<_>>()
                                    .join("/")
                            );
                            self.index.tree.find(&full)
                        };
                        if let Some(pr) = owner_ty.and_then(|t| t.get_proc(pname)) {
                            self.record_proc_ref(
                                pr,
                                loc,
                                loc,
                                EdgeKind::ProcRef,
                                "PROC_REF",
                                pname,
                            );
                        }
                    }
                    return (None, false);
                }
                if prefab.path.iter().all(|(op, _)| *op == PathOp::Slash) {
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
                self.walk_args(args, loc);
                let cname = name.as_str();
                if self.try_record_component_call(cname, args, loc, loc) {
                    return (None, false);
                }
                if cname == "_SendSignal" {
                    return (None, false);
                }
                if !self.owner.is_root() {
                    if let Some(pr) = self.owner.get_proc(cname) {
                        self.record_proc_ref(pr, loc, loc, EdgeKind::Call, "calls", cname);
                        return (self.proc_return_type(pr), false);
                    }
                }
                if let Some(pr) = self.index.tree.root().get_proc(cname) {
                    self.record_proc_ref(pr, loc, loc, EdgeKind::Call, "calls", cname);
                    return (self.proc_return_type(pr), false);
                }
                (None, false)
            }

            Term::GlobalCall(name, args) => {
                self.walk_args(args, loc);
                let cname = name.as_str();
                if let Some(pr) = self.index.tree.root().get_proc(cname) {
                    self.record_proc_ref(pr, loc, loc, EdgeKind::Call, "calls", cname);
                    return (self.proc_return_type(pr), false);
                }
                (None, false)
            }

            Term::ParentCall(args) => {
                self.walk_args(args, loc);
                if let Some(parent_target) = self.resolve_parent_target() {
                    let range = self.loc_to_range(loc, loc, "..");
                    self.hits
                        .push((parent_target, range, EdgeKind::Override, "..()".to_owned()));
                }
                (None, false)
            }

            Term::SelfCall(args) => {
                self.walk_args(args, loc);
                if let Some(self_ref) = self.owner.get_proc(self.proc_name) {
                    self.record_proc_ref(self_ref, loc, loc, EdgeKind::Call, "self", ".");
                }
                (None, false)
            }

            Term::List(items) => {
                self.walk_args(items, loc);
                (self.index.tree.find("/list"), false)
            }

            Term::NewImplicit { args } => {
                if let Some(a) = args.as_deref() {
                    self.walk_args(a, loc);
                }
                (None, false)
            }

            Term::NewPrefab { prefab, args } => {
                for (_, val) in prefab.vars.iter() {
                    self.walk_expr(val, loc);
                }
                if let Some(a) = args.as_deref() {
                    self.walk_args(a, loc);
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
                    self.walk_args(a, loc);
                }
                (None, false)
            }

            Term::Input { args, in_list, .. } | Term::Locate { args, in_list } => {
                self.walk_args(args, loc);
                if let Some(e) = in_list.as_deref() {
                    self.walk_expr(e, loc);
                }
                (None, false)
            }

            Term::Pick(items) => {
                for (w, e) in items.iter() {
                    if let Some(we) = w {
                        self.walk_expr(we, loc);
                    }
                    self.walk_expr(e, loc);
                }
                (None, false)
            }

            Term::DynamicCall(lhs, rhs) => {
                self.walk_args(lhs, loc);
                self.walk_args(rhs, loc);
                (None, false)
            }

            Term::ExternalCall {
                library,
                function,
                args,
            } => {
                if let Some(lib) = library.as_deref() {
                    self.walk_expr(lib, loc);
                }
                self.walk_expr(function, loc);
                self.walk_args(args, loc);
                (None, false)
            }
        }
    }

    fn resolve_parent_target(&self) -> Option<ProcTarget> {
        if let Some(tp) = self.owner.procs.get(self.proc_name) {
            if self.val_idx > 0 {
                let prev_pv = &tp.value[self.val_idx - 1];
                let kind = tp
                    .declaration
                    .as_ref()
                    .map(|d| d.kind)
                    .unwrap_or(ProcDeclKind::Proc);
                return self
                    .index
                    .proc_target_from_value(self.owner, self.proc_name, kind, prev_pv);
            }
        }
        // When `self.val_idx == 0` (base definition on `self.owner`), walk strictly to ancestor
        // types rather than calling `self.owner.get_proc()?.parent_proc()`, which would return
        // `tp.value[0]` itself whenever a modular same-type override exists!
        let parent_ty = self.owner.parent_type()?;
        let parent = parent_ty.get_proc(self.proc_name)?;
        self.index.proc_target_from_ref(parent, None)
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
}

// ---------------------------------------------------------------------------
// Unit Test Discovery Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DiscoveredUnitTest {
    id: String,
    name: String,
    type_path: String,
    file: String,
    abs_path: String,
    line: u32,
    run_line: Option<u32>,
    group: String,
}

impl DiscoveredUnitTest {
    fn into_json(self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "type_path": self.type_path,
            "file": self.file,
            "abs_path": self.abs_path,
            "line": self.line,
            "run_line": self.run_line,
            "group": self.group
        })
    }
}

#[derive(Debug, Default)]
struct ScannedTestEntry {
    line: u32,
    run_line: Option<u32>,
    is_abstract: bool,
}

impl WorkspaceIndex {
    fn is_abstract_type(ty: TypeRef<'_>) -> bool {
        let Some(tv) = ty.vars.get("abstract_type") else {
            return false;
        };
        if let Some(Constant::Prefab(pop)) = &tv.value.constant {
            let abs_path = format!("/{}", pop.path.join("/"));
            if abs_path == ty.path {
                return true;
            }
        }
        if let Some(expr) = &tv.value.expression {
            match expr.as_term() {
                Some(Term::__TYPE__) => return true,
                Some(Term::Ident(id)) if id.as_str() == "type" => return true,
                _ => {}
            }
        }
        false
    }

    /// Fast BFS + line scan over `**/unit_tests/**/*.dm` for projects where `UNIT_TESTS`
    /// is guarded by `#ifdef UNIT_TESTS`.
    fn scan_unindexed_unit_test_files(&self) -> Vec<DiscoveredUnitTest> {
        let mut dm_files: Vec<PathBuf> = Vec::new();
        let mut queue: VecDeque<(PathBuf, usize, bool)> = VecDeque::new();
        queue.push_back((self.env_dir.clone(), 0, false));

        while let Some((dir, depth, inside_unit_tests)) = queue.pop_front() {
            if depth > 10 {
                continue;
            }
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() {
                    continue;
                }
                let fname_os = entry.file_name();
                let Some(fname) = fname_os.to_str() else {
                    continue;
                };
                if ft.is_dir() {
                    if matches!(
                        fname,
                        ".git"
                            | ".hg"
                            | ".svn"
                            | "target"
                            | "node_modules"
                            | ".dmrun-cache"
                            | "data"
                            | "tgui"
                            | "icons"
                            | "sound"
                            | "_maps"
                            | "maps"
                    ) {
                        continue;
                    }
                    let now_in_ut = inside_unit_tests || fname.eq_ignore_ascii_case("unit_tests");
                    queue.push_back((entry.path(), depth + 1, now_in_ut));
                } else if ft.is_file()
                    && inside_unit_tests
                    && Path::new(fname)
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("dm"))
                {
                    dm_files.push(normalize_path(&entry.path()));
                }
            }
        }

        dm_files.sort();
        let mut results = Vec::new();

        for file in dm_files {
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            if !text.contains("/datum/unit_test/") {
                continue;
            }
            let rel = file
                .strip_prefix(&self.env_dir)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            let group = derive_unit_test_group(&rel);
            let abs_str = file.display().to_string();

            let mut entries: BTreeMap<String, ScannedTestEntry> = BTreeMap::new();
            let mut active_type: Option<String> = None;
            let mut scan_state = CodeScanState::default();

            for (line_idx, raw_line) in text.lines().enumerate() {
                let line1 = (line_idx + 1) as u32;
                let code_spans = scan_code_spans_stateful(raw_line, &mut scan_state);
                if code_spans.is_empty() {
                    continue;
                }
                let code = extract_joined_spans(raw_line, &code_spans);
                let trimmed = code.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }

                let is_indented = raw_line.starts_with([' ', '\t']);
                if !is_indented {
                    active_type = None;
                    if let Some(rest) = trimmed.strip_prefix("/datum/unit_test/") {
                        if let Some((ty_path, is_run_decl)) = parse_unit_test_header(rest) {
                            let ent = entries.entry(ty_path.clone()).or_insert(ScannedTestEntry {
                                line: line1,
                                run_line: None,
                                is_abstract: false,
                            });
                            if is_run_decl {
                                ent.run_line = Some(line1);
                            } else if !trimmed.contains('(') && !trimmed.contains("/var/") {
                                // Explicit type header block takes precedence as `line`.
                                ent.line = ent.line.min(line1);
                            }
                            active_type = Some(ty_path);
                        }
                    }
                } else if let Some(ref cur_ty) = active_type {
                    if let Some(ent) = entries.get_mut(cur_ty) {
                        // Check `abstract_type = /datum/unit_test/...` or `abstract_type = type`
                        if let Some(rhs) = trimmed
                            .strip_prefix("abstract_type")
                            .or_else(|| trimmed.strip_prefix("var/abstract_type"))
                            .and_then(|r| r.trim_start().strip_prefix('='))
                        {
                            let val = rhs.trim();
                            if val == cur_ty || val == "type" {
                                ent.is_abstract = true;
                            }
                        }
                        // Check indented `Run(` or `proc/Run(`
                        let proc_head = trimmed.strip_prefix("proc/").unwrap_or(trimmed);
                        if proc_head.starts_with("Run(")
                            || proc_head
                                .strip_prefix("Run")
                                .is_some_and(|r| r.trim_start().starts_with('('))
                        {
                            ent.run_line.get_or_insert(line1);
                        }
                    }
                }
            }

            for (ty_path, ent) in entries {
                if ent.is_abstract {
                    continue;
                }
                let name = ty_path
                    .strip_prefix("/datum/unit_test/")
                    .unwrap_or(&ty_path)
                    .to_owned();
                results.push(DiscoveredUnitTest {
                    id: ty_path.clone(),
                    name,
                    type_path: ty_path,
                    file: rel.clone(),
                    abs_path: abs_str.clone(),
                    line: ent.line,
                    run_line: ent.run_line,
                    group: group.clone(),
                });
            }
        }

        results
    }
}

/// Parse the tail after `"/datum/unit_test/"` on a column-0 line.
/// Returns `Some((subtype_path, is_run_proc_header))` or `None` if it belongs to `/datum/unit_test` itself.
fn parse_unit_test_header(rest: &str) -> Option<(String, bool)> {
    // Skip `/datum/unit_test/proc/...`, `/datum/unit_test/verb/...`, `/datum/unit_test/var/...`
    // and `/datum/unit_test/Run(...)` (base class members).
    let head_end = rest
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '/')
        .unwrap_or(rest.len());
    let head = rest[..head_end].trim_end_matches('/');
    if head.is_empty() {
        return None;
    }
    let after_head = rest[head_end..].trim_start();
    let is_proc_decl = after_head.starts_with('(');

    let full = format!("/datum/unit_test/{head}");
    let first_seg = head.split('/').next().unwrap_or("");
    if matches!(first_seg, "proc" | "verb" | "var") {
        return None;
    }

    if let Some((owner, marker, member)) = split_member_path(&full) {
        if owner == "/datum/unit_test" {
            return None;
        }
        let is_run = (marker == "proc" || marker == "verb") && member == "Run" && is_proc_decl;
        return Some((owner.to_owned(), is_run));
    }

    if is_proc_decl {
        // Shorthand proc override `/datum/unit_test/foo/Run()` or `/datum/unit_test/Run()`.
        let (owner, proc_name) = full.rsplit_once('/')?;
        if owner == "/datum/unit_test" {
            return None;
        }
        return Some((owner.to_owned(), proc_name == "Run"));
    }

    // Plain subtype header `/datum/unit_test/foo` or `/datum/unit_test/foo/bar`
    Some((full, false))
}

fn derive_unit_test_group(rel_path: &str) -> String {
    let lower = rel_path.to_ascii_lowercase();
    if let Some(idx) = lower.find("unit_tests/") {
        let after = &rel_path[idx + "unit_tests/".len()..];
        if let Some((subdir, _)) = after.split_once('/') {
            if !subdir.is_empty() {
                return subdir.to_owned();
            }
        }
    }
    Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unit_tests")
        .to_owned()
}

// ---------------------------------------------------------------------------
// DMM Placement Helpers
// ---------------------------------------------------------------------------

/// Fast boundary-aware substring check on raw `.dmm` text before full parsing.
fn raw_dmm_might_contain_type(raw: &str, norm: &str, include_subtypes: bool) -> bool {
    let bytes = raw.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = raw[from..].find(norm) {
        let start = from + rel;
        let end = start + norm.len();
        let left_ok = start == 0 || !is_path_byte(bytes[start - 1]);
        let right_ok = if end >= bytes.len() {
            true
        } else {
            let next = bytes[end];
            if include_subtypes {
                next == b'/' || !is_path_byte(next)
            } else {
                !is_path_byte(next)
            }
        };
        if left_ok && right_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Exact fallback traversal of a `ParsedDmm` when `search_parsed_dmm` truncated at 5000 hits.
fn collect_exact_dmm_matches<F>(
    dmm: &dmrun_atelier::ParsedDmm,
    path_matches: &F,
) -> Vec<(i32, i32, i32, String)>
where
    F: Fn(&str) -> bool,
{
    let mut matching_keys: HashMap<&str, Vec<&str>> = HashMap::new();
    for (k, prefabs) in &dmm.dict {
        let hits: Vec<&str> = prefabs
            .iter()
            .filter(|p| path_matches(&p.path))
            .map(|p| p.path.as_str())
            .collect();
        if !hits.is_empty() {
            matching_keys.insert(k.as_str(), hits);
        }
    }
    if matching_keys.is_empty() {
        return Vec::new();
    }

    let keylen = dmm.keylen.max(1);
    let mut out = Vec::new();
    for &((x0, y0, z0), ref rows) in &dmm.blocks {
        let n = rows.len() as i32;
        for (r, row) in rows.iter().enumerate() {
            let cols = row.len() / keylen;
            for c in 0..cols {
                let Some(key) = row.get(c * keylen..(c + 1) * keylen) else {
                    continue;
                };
                let Some(hits) = matching_keys.get(key) else {
                    continue;
                };
                let x = x0 + c as i32;
                let y = y0 + (n - 1 - r as i32);
                for &p in hits {
                    out.push((x, y, z0, p.to_owned()));
                }
            }
        }
    }
    out.sort_by(|a, b| (a.2, a.1, a.0, &a.3).cmp(&(b.2, b.1, b.0, &b.3)));
    out
}

// ---------------------------------------------------------------------------
// Self-Contained Text & AST Utility Helpers
// ---------------------------------------------------------------------------

fn is_component_entry(type_path: &str, proc_name: &str) -> bool {
    (type_path.starts_with("/datum/component/") && proc_name == "Initialize")
        || (type_path.starts_with("/datum/element/") && proc_name == "Attach")
}

fn type_paths_compatible(a: &str, b: &str) -> bool {
    if b.is_empty() {
        return a.is_empty();
    }
    if a.is_empty() {
        return false;
    }
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('/'))
}

fn extract_prefab_path_from_arg(expr: &Expression) -> Option<String> {
    match expr.as_term()? {
        Term::Prefab(prefab) if prefab.path.iter().all(|(op, _)| *op == PathOp::Slash) => {
            Some(format!(
                "/{}",
                prefab
                    .path
                    .iter()
                    .map(|(_, s)| s.as_str())
                    .collect::<Vec<_>>()
                    .join("/")
            ))
        }
        Term::List(items) => items.first().and_then(extract_prefab_path_from_arg),
        Term::Call(name, args) if name.as_str() == "list" => {
            args.first().and_then(extract_prefab_path_from_arg)
        }
        Term::Expr(inner) => extract_prefab_path_from_arg(inner),
        _ => None,
    }
}

/// Detect `Type::ident` or unary `::ident` at `byte_col`. Returns `(scope_type_path, ident)`.
fn extract_scope_access_at(line: &str, byte_col: usize) -> Option<(String, String)> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut pos = byte_col.min(bytes.len());
    if pos == bytes.len() || !is_ident_byte(bytes[pos]) {
        if pos > 0 && is_ident_byte(bytes[pos - 1]) {
            pos -= 1;
        } else {
            return None;
        }
    }
    let mut id_start = pos;
    while id_start > 0 && is_ident_byte(bytes[id_start - 1]) {
        id_start -= 1;
    }
    let mut id_end = pos + 1;
    while id_end < bytes.len() && is_ident_byte(bytes[id_end]) {
        id_end += 1;
    }
    if id_start < 2 || bytes[id_start - 1] != b':' || bytes[id_start - 2] != b':' {
        return None;
    }
    let ident = line[id_start..id_end].to_owned();
    let mut t_end = id_start - 2;
    while t_end > 0 && bytes[t_end - 1].is_ascii_whitespace() {
        t_end -= 1;
    }
    let mut t_start = t_end;
    while t_start > 0 && is_path_byte(bytes[t_start - 1]) {
        t_start -= 1;
    }
    let raw_ty = line[t_start..t_end].trim();
    if raw_ty.starts_with('/') {
        Some((raw_ty.trim_end_matches('/').to_owned(), ident))
    } else if raw_ty.is_empty() {
        Some((String::new(), ident))
    } else {
        None
    }
}

fn is_proc_header_name(line: &str, abs_byte: usize, line1: u32, enclosing_proc: &ProcRange) -> bool {
    if line1 != enclosing_proc.start_line {
        return false;
    }
    let before = &line[..abs_byte];
    !before.contains('(') && !before.contains('=')
}

fn byte_to_utf16_col(line: &str, byte_idx: usize) -> u32 {
    line[..byte_idx.min(line.len())]
        .chars()
        .map(|c| c.len_utf16() as u32)
        .sum()
}

fn find_ident_in_slice(slice: &str, ident: &str) -> Vec<usize> {
    let mut hits = Vec::new();
    let bytes = slice.as_bytes();
    let mut search = 0usize;
    while let Some(pos) = slice[search..].find(ident) {
        let abs = search + pos;
        let end = abs + ident.len();
        let before_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let after_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
        if before_ok && after_ok {
            hits.push(abs);
        }
        search = abs + 1;
    }
    hits
}

fn find_exact_typepath_in_slice(slice: &str, type_path: &str) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = slice[from..].find(type_path) {
        let start = from + rel;
        let end = start + type_path.len();
        let left_ok = start == 0 || !is_path_byte(bytes[start - 1]);
        let right_ok = end >= bytes.len() || !is_path_byte(bytes[end]);
        if left_ok && right_ok {
            return Some(start);
        }
        from = start + 1;
    }
    None
}

fn has_call_ident_in_slice(slice: &str, call_name: &str) -> bool {
    let bytes = slice.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = slice[from..].find(call_name) {
        let start = from + rel;
        let end = start + call_name.len();
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let right_ok = slice[end..].trim_start().starts_with('(');
        if left_ok && right_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

fn find_attach_call_on_line(line: &str, code_spans: &[(usize, usize)]) -> Option<&'static str> {
    [
        "AddComponent",
        "_AddComponent",
        "LoadComponent",
        "_LoadComponent",
        "AddElement",
        "_AddElement",
    ]
    .into_iter()
    .find(|&kw| {
        code_spans
            .iter()
            .any(|&(s, e)| has_call_ident_in_slice(&line[s..e], kw))
    })
}

fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn extract_joined_spans(line: &str, spans: &[(usize, usize)]) -> String {
    if spans.len() == 1 {
        return line[spans[0].0..spans[0].1].to_owned();
    }
    let mut out = String::new();
    for &(s, e) in spans {
        out.push_str(&line[s..e]);
    }
    out
}

fn find_enclosing_call_in_lines(
    lines: &[&str],
    line_idx: usize,
    start_byte_on_line: usize,
    candidates: &[&str],
) -> Option<(String, usize)> {
    let start_l = line_idx.saturating_sub(18);
    let mut depth = 0i32;
    for l in (start_l..=line_idx).rev() {
        let clean = strip_line_comment(lines[l]);
        let bytes = clean.as_bytes();
        let mut i = if l == line_idx {
            start_byte_on_line.min(bytes.len())
        } else {
            bytes.len()
        };
        let mut in_quote: Option<u8> = None;
        while i > 0 {
            i -= 1;
            let b = bytes[i];
            if let Some(q) = in_quote {
                if b == q && (i == 0 || bytes[i - 1] != b'\\') {
                    in_quote = None;
                }
                continue;
            }
            if b == b'"' || b == b'\'' {
                in_quote = Some(b);
                continue;
            }
            match b {
                b')' => depth += 1,
                b'(' => {
                    if depth == 0 {
                        let mut end = i;
                        while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                            end -= 1;
                        }
                        let mut start = end;
                        while start > 0 && is_ident_byte(bytes[start - 1]) {
                            start -= 1;
                        }
                        let callee = &clean[start..end];
                        if candidates.contains(&callee) {
                            return Some((callee.to_owned(), l));
                        }
                    } else {
                        depth -= 1;
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn extract_call_starting_at(
    lines: &[&str],
    start_line_idx: usize,
    call_name: &str,
) -> Option<String> {
    let end_l = (start_line_idx + 18).min(lines.len());
    let joined = lines[start_line_idx..end_l]
        .iter()
        .map(|l| strip_line_comment(l).trim().trim_end_matches('\\').trim())
        .collect::<Vec<_>>()
        .join(" ");
    let bytes = joined.as_bytes();
    let mut from = 0usize;
    let mut found_pos = None;
    while let Some(rel) = joined[from..].find(call_name) {
        let pos = from + rel;
        let end = pos + call_name.len();
        let left_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
        let right_ok = joined[end..].trim_start().starts_with('(');
        if left_ok && right_ok {
            found_pos = Some(pos);
            break;
        }
        from = pos + 1;
    }
    let pos = found_pos?;
    let mut i = pos + call_name.len();
    let mut depth = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(joined[pos..=i].to_owned());
                }
            }
            _ => {}
        }
        i += 1;
    }
    Some(joined[pos..joined.len().min(pos + 240)].to_owned())
}

fn split_top_level_commas(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = raw.as_bytes();
    let mut depth = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(raw[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = raw[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn extract_first_typepath_arg(call: &str) -> Option<String> {
    let open = call.find('(')?;
    let first = call[open + 1..]
        .split([',', ')'])
        .next()?
        .trim()
        .trim_start_matches("list(")
        .trim();
    if first.starts_with('/') {
        let end = first
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '/')
            .unwrap_or(first.len());
        Some(first[..end].trim_end_matches('/').to_owned())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Comprehensive Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn build_sample_ss13_workspace() -> (tempfile::TempDir, PathBuf, WorkspaceIndex) {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("hierarchy_test.dme");
        let src = concat!(
            "#define COMSIG_POWER_CHANGED \"power_changed\"\n",                                    // 0
            "#define PROC_REF(X) (.proc/##X)\n",                                                    // 1
            "#define TYPE_PROC_REF(TYPE, X) (##TYPE.proc/##X)\n",                                   // 2
            "#define GLOBAL_PROC_REF(X) (/proc/##X)\n",                                             // 3
            "#define SEND_SIGNAL(target, sigtype, arguments...) target._SendSignal(sigtype, list(target, ##arguments))\n", // 4
            "#define RegisterSignal(target, sigtype, proc_to_call) target._RegisterSignal(sigtype, proc_to_call)\n",       // 5
            "#define AddComponent(new_type, arguments...) _AddComponent(list(new_type, ##arguments))\n",                   // 6
            "/proc/log_power(msg)\n",                                                               // 7
            "    return msg\n",                                                                     // 8
            "/datum/component/shield\n",                                                            // 9
            "/datum/component/shield/proc/Initialize(cooldown = 10)\n",                             // 10
            "    log_power(\"shield_init\")\n",                                                     // 11
            "    return cooldown\n",                                                                // 12
            "/obj/machinery/power_console\n",                                                       // 13
            "    var/obj/machinery/power_console/linked\n",                                         // 14
            "/obj/machinery/power_console/proc/boot()\n",                                           // 15
            "    log_power(\"boot\")\n",                                                            // 16
            "    return TRUE\n",                                                                    // 17
            "/obj/machinery/power_console/proc/setup(obj/machinery/power_console/peer)\n",          // 18
            "    peer.boot()\n",                                                                    // 19
            "    peer.AddComponent(/datum/component/shield, cooldown = 20)\n",                      // 20
            "    RegisterSignal(src, COMSIG_POWER_CHANGED, PROC_REF(on_power))\n",                  // 21
            "    var/cb = TYPE_PROC_REF(/obj/machinery/power_console, on_power)\n",                 // 22
            "    return cb\n",                                                                      // 23
            "/obj/machinery/power_console/proc/trigger_surge()\n",                                  // 24
            "    SEND_SIGNAL(src, COMSIG_POWER_CHANGED, 9000)\n",                                   // 25
            "/obj/machinery/power_console/proc/on_power(datum/source, level)\n",                    // 26
            "    log_power(level)\n",                                                               // 27
            "    return level\n",                                                                   // 28
            "/obj/machinery/power_console/proc/direct_notify()\n",                                  // 29
            "    on_power(src, 1)\n",                                                               // 30
            "    on_power(src, 2)\n",                                                               // 31
            "/obj/machinery/power_console/sub\n",                                                   // 32
            "    parent_type = /obj/machinery/power_console\n",                                     // 33
            "/obj/machinery/power_console/sub/boot()\n",                                            // 34
            "    var/obj/machinery/power_console/other = linked\n",                                 // 35
            "    other.direct_notify()\n",                                                          // 36
            "    AddComponent(/datum/component/shield, cooldown = 5)\n",                            // 37
            "    return ..()\n",                                                                    // 38
        );
        fs::write(&dme, src).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        (dir, dme, idx)
    }

    #[test]
    fn call_hierarchy_prepare_incoming_and_outgoing_cover_direct_procref_signals_parent_and_components(
    ) {
        let (_dir, dme, idx) = build_sample_ss13_workspace();
        let overlays = HashMap::new();

        // 1. prepare_call_hierarchy works on:
        //    - proc declaration (line 26: `on_power`)
        let prep_decl = idx.prepare_call_hierarchy(&dme, 26, 36, &overlays);
        let on_power_item = prep_decl
            .as_array()
            .expect("prepare on decl")
            .first()
            .cloned()
            .unwrap();
        assert_eq!(on_power_item["name"], json!("on_power"));
        assert_eq!(on_power_item["detail"], json!("/obj/machinery/power_console"));
        assert_eq!(on_power_item["selectionRange"]["start"]["line"], json!(26));

        //    - PROC_REF(on_power) (line 21, col 58)
        let prep_procref = idx.prepare_call_hierarchy(&dme, 21, 58, &overlays);
        assert_eq!(prep_procref[0]["name"], json!("on_power"));
        assert_eq!(prep_procref[0]["selectionRange"]["start"]["line"], json!(26));

        //    - TYPE_PROC_REF(..., on_power) (line 22, col 60)
        let prep_type_ref = idx.prepare_call_hierarchy(&dme, 22, 60, &overlays);
        assert_eq!(prep_type_ref[0]["name"], json!("on_power"));

        //    - `..()` inside `/obj/machinery/power_console/sub/boot()` (line 38, col 12) -> resolves to parent `boot` (line 15)
        let prep_parent = idx.prepare_call_hierarchy(&dme, 38, 12, &overlays);
        let parent_boot_item = prep_parent[0].clone();
        assert_eq!(parent_boot_item["name"], json!("boot"));
        assert_eq!(parent_boot_item["detail"], json!("/obj/machinery/power_console"));
        assert_eq!(parent_boot_item["selectionRange"]["start"]["line"], json!(15));

        //    - call site `peer.boot()` (line 19, col 10)
        let prep_call = idx.prepare_call_hierarchy(&dme, 19, 10, &overlays);
        assert_eq!(prep_call[0]["name"], json!("boot"));
        assert_eq!(prep_call[0]["selectionRange"]["start"]["line"], json!(15));

        // 2. call_hierarchy_incoming on `on_power`:
        //    Must find:
        //    - `direct_notify` with 2 grouped fromRanges (lines 30 & 31)
        //    - `setup` via `PROC_REF` & `TYPE_PROC_REF` (lines 21 & 22)
        //    - `trigger_surge` via `SEND_SIGNAL(src, COMSIG_POWER_CHANGED, ...)` with `[signal COMSIG_POWER_CHANGED]` in detail!
        let inc_on_power = idx.call_hierarchy_incoming(&on_power_item, &overlays);
        let inc_arr = inc_on_power.as_array().unwrap();

        let direct = inc_arr
            .iter()
            .find(|c| c["from"]["name"] == "direct_notify")
            .expect("missing direct_notify caller");
        assert_eq!(
            direct["fromRanges"].as_array().unwrap().len(),
            2,
            "expected 2 grouped call ranges in direct_notify: {direct:#?}"
        );

        let setup_ref = inc_arr
            .iter()
            .find(|c| c["from"]["name"] == "setup")
            .expect("missing setup PROC_REF caller");
        assert_eq!(
            setup_ref["fromRanges"].as_array().unwrap().len(),
            2,
            "expected 2 grouped PROC_REF/TYPE_PROC_REF ranges in setup: {setup_ref:#?}"
        );

        let sig_caller = inc_arr
            .iter()
            .find(|c| c["from"]["name"] == "trigger_surge")
            .expect("missing trigger_surge SEND_SIGNAL caller");
        assert!(
            sig_caller["from"]["detail"]
                .as_str()
                .unwrap_or("")
                .contains("[signal COMSIG_POWER_CHANGED]"),
            "expected [signal COMSIG_POWER_CHANGED] in detail: {sig_caller:#?}"
        );

        // 3. call_hierarchy_incoming on parent `boot` (line 15):
        //    Must find `setup` (`peer.boot()`) AND `/obj/machinery/power_console/sub/boot` (`..()`)!
        let inc_boot = idx.call_hierarchy_incoming(&parent_boot_item, &overlays);
        let inc_boot_arr = inc_boot.as_array().unwrap();
        assert!(
            inc_boot_arr.iter().any(|c| c["from"]["name"] == "setup"),
            "expected setup -> boot: {inc_boot_arr:#?}"
        );
        assert!(
            inc_boot_arr.iter().any(|c| {
                c["from"]["name"] == "boot"
                    && c["from"]["detail"] == "/obj/machinery/power_console/sub"
            }),
            "expected child override ..() -> parent boot: {inc_boot_arr:#?}"
        );

        // 4. call_hierarchy_outgoing on `/obj/machinery/power_console/sub/boot()` (line 34):
        //    Must find:
        //    - typed local receiver call `other.direct_notify()` -> `/obj/machinery/power_console/proc/direct_notify`
        //    - `AddComponent(/datum/component/shield, ...)` -> `/datum/component/shield/proc/Initialize`
        //    - `..()` -> `/obj/machinery/power_console/proc/boot`
        let prep_sub_boot = idx.prepare_call_hierarchy(&dme, 34, 35, &overlays);
        let sub_boot_item = prep_sub_boot[0].clone();
        let out_sub_boot = idx.call_hierarchy_outgoing(&sub_boot_item, &overlays);
        let out_arr = out_sub_boot.as_array().unwrap();
        assert!(
            out_arr
                .iter()
                .any(|c| c["to"]["name"] == "direct_notify"
                    && c["to"]["detail"] == "/obj/machinery/power_console"),
            "expected typed receiver call other.direct_notify(): {out_arr:#?}"
        );
        assert!(
            out_arr.iter().any(|c| {
                c["to"]["name"] == "Initialize"
                    && c["to"]["detail"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("/datum/component/shield")
            }),
            "expected AddComponent -> /datum/component/shield/Initialize: {out_arr:#?}"
        );
        assert!(
            out_arr
                .iter()
                .any(|c| c["to"]["name"] == "boot"
                    && c["to"]["detail"] == "/obj/machinery/power_console"),
            "expected ..() -> parent boot: {out_arr:#?}"
        );

        // 5. call_hierarchy_outgoing on `trigger_surge()` (line 24):
        //    Must find `on_power` via `SEND_SIGNAL(src, COMSIG_POWER_CHANGED, ...)`!
        let prep_surge = idx.prepare_call_hierarchy(&dme, 24, 36, &overlays);
        let out_surge = idx.call_hierarchy_outgoing(&prep_surge[0], &overlays);
        let out_surge_arr = out_surge.as_array().unwrap();
        assert!(
            out_surge_arr.iter().any(|c| {
                c["to"]["name"] == "on_power"
                    && c["to"]["detail"]
                        .as_str()
                        .unwrap_or("")
                        .contains("[signal COMSIG_POWER_CHANGED]")
            }),
            "expected SEND_SIGNAL listener on_power in outgoingCalls: {out_surge_arr:#?}"
        );
    }

    #[test]
    fn call_graph_json_depth_1_and_depth_2_expand_cleanly() {
        let (_dir, dme, idx) = build_sample_ss13_workspace();
        let overlays = HashMap::new();

        // Root = `/obj/machinery/power_console/proc/trigger_surge` (line 24):
        // Hop 1 outgoing: `trigger_surge` -> `signal:COMSIG_POWER_CHANGED` -> `on_power`
        // Hop 2 outgoing: `on_power` -> `/proc/log_power`
        let g1 = idx.call_graph_json(&dme, 24, 36, 1, &overlays);
        assert_eq!(
            g1["root_label"],
            json!("/obj/machinery/power_console/proc/trigger_surge")
        );
        let nodes1 = g1["nodes"].as_array().unwrap();
        let edges1 = g1["edges"].as_array().unwrap();
        assert!(
            nodes1.iter().any(|n| n["kind"] == "signal" && n["label"] == "COMSIG_POWER_CHANGED"),
            "depth 1 should contain signal node: {g1:#?}"
        );
        assert!(
            nodes1
                .iter()
                .any(|n| n["proc_name"] == "on_power" && n["direction"] == "outgoing"),
            "depth 1 should reach on_power: {g1:#?}"
        );
        assert!(
            !nodes1.iter().any(|n| n["proc_name"] == "log_power"),
            "depth 1 must NOT reach 2-hop callee log_power: {g1:#?}"
        );
        assert!(
            edges1.iter().any(|e| e["kind"] == "signal" && e["label"] == "SEND_SIGNAL"),
            "depth 1 should have SEND_SIGNAL edge: {edges1:#?}"
        );

        // Depth 2 expands `on_power` -> `/proc/log_power`!
        let g2 = idx.call_graph_json(&dme, 24, 36, 2, &overlays);
        let nodes2 = g2["nodes"].as_array().unwrap();
        let edges2 = g2["edges"].as_array().unwrap();
        assert!(
            nodes2.iter().any(|n| n["proc_name"] == "log_power"),
            "depth 2 must reach 2-hop callee log_power: {g2:#?}"
        );
        assert!(
            edges2.iter().any(|e| e["kind"] == "call" && e["to"] == "proc:/proc/log_power"),
            "depth 2 must include call edge to /proc/log_power: {edges2:#?}"
        );
        assert_eq!(g2["truncated"], json!(false));

        // Also test incoming multi-hop depth 1 vs depth 2 on `log_power` (line 7):
        // Hop 1 incoming: `boot`, `on_power`, `shield/Initialize`
        // Hop 2 incoming: `setup`, `direct_notify`, `trigger_surge`, `sub/boot`
        let gi1 = idx.call_graph_json(&dme, 7, 8, 1, &overlays);
        let gi1_nodes = gi1["nodes"].as_array().unwrap();
        assert!(gi1_nodes.iter().any(|n| n["proc_name"] == "on_power"));
        assert!(!gi1_nodes.iter().any(|n| n["proc_name"] == "direct_notify"));

        let gi2 = idx.call_graph_json(&dme, 7, 8, 2, &overlays);
        let gi2_nodes = gi2["nodes"].as_array().unwrap();
        assert!(
            gi2_nodes.iter().any(|n| n["proc_name"] == "direct_notify"),
            "depth 2 incoming should reach direct_notify: {gi2:#?}"
        );
    }

    #[test]
    fn discover_unit_tests_supports_indexed_types_and_unindexed_ifdef_fallback() {
        // Case 1: Indexed `/datum/unit_test/*` + abstract base skipping + standalone `/proc/test_*`
        {
            let dir = tempfile::tempdir().unwrap();
            let ut_dir = dir.path().join("code/modules/unit_tests/atmos");
            fs::create_dir_all(&ut_dir).unwrap();
            let ut_file = ut_dir.join("pipe_test.dm");
            fs::write(
                &ut_file,
                concat!(
                    "/datum/unit_test\n",
                    "    var/abstract_type = /datum/unit_test\n",
                    "/datum/unit_test/proc/Run()\n",
                    "    return\n",
                    "/datum/unit_test/base_atmos\n",
                    "    abstract_type = /datum/unit_test/base_atmos\n",
                    "/datum/unit_test/base_atmos/pressure_check\n",
                    "/datum/unit_test/base_atmos/pressure_check/Run()\n",
                    "    return TRUE\n",
                    "/proc/test_simple_math()\n",
                    "    return 1 + 1\n",
                ),
            )
            .unwrap();
            let dme = dir.path().join("mygame.dme");
            fs::write(&dme, "#include \"code/modules/unit_tests/atmos/pipe_test.dm\"\n").unwrap();

            let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
            let res = idx.discover_unit_tests();
            assert_eq!(res["requires_unit_tests_define"], json!(false), "res: {res:#?}");
            let tests = res["tests"].as_array().unwrap();
            assert_eq!(res["total"], json!(2), "res: {res:#?}");
            assert!(
                tests
                    .iter()
                    .any(|t| t["type_path"] == "/datum/unit_test/base_atmos/pressure_check"
                        && t["run_line"] == json!(8)
                        && t["group"] == json!("atmos")),
                "missing concrete indexed unit test: {tests:#?}"
            );
            assert!(
                tests
                    .iter()
                    .any(|t| t["type_path"] == "/proc/test_simple_math"
                        && t["name"] == json!("test_simple_math")),
                "missing standalone /proc/test_* proc: {tests:#?}"
            );
            // Abstract base and `/datum/unit_test` itself must NOT appear!
            assert!(!tests.iter().any(|t| t["type_path"] == "/datum/unit_test"));
            assert!(
                !tests
                    .iter()
                    .any(|t| t["type_path"] == "/datum/unit_test/base_atmos")
            );
        }

        // Case 2: `#ifdef UNIT_TESTS` unindexed SS13 fallback file scan!
        {
            let dir = tempfile::tempdir().unwrap();
            let ut_dir = dir.path().join("code/modules/unit_tests");
            fs::create_dir_all(&ut_dir).unwrap();
            fs::write(
                ut_dir.join("power_grid.dm"),
                concat!(
                    "// Base helper should be skipped\n",
                    "/datum/unit_test/proc/Fail(msg)\n",
                    "    return msg\n",
                    "/datum/unit_test/abstract_power\n",
                    "    abstract_type = /datum/unit_test/abstract_power\n",
                    "/datum/unit_test/apc_boot\n",
                    "    var/expected = 1\n",
                    "/datum/unit_test/apc_boot/Run()\n",
                    "    return expected\n",
                    "/datum/unit_test/smes_charge\n",
                    "    Run()\n",
                    "        return TRUE\n",
                ),
            )
            .unwrap();
            let dme = dir.path().join("tgstation.dme");
            fs::write(
                &dme,
                concat!(
                    "/datum/dummy\n",
                    "#ifdef UNIT_TESTS\n",
                    "#include \"code/modules/unit_tests/power_grid.dm\"\n",
                    "#endif\n",
                ),
            )
            .unwrap();

            // Build WITHOUT `-D UNIT_TESTS` -> `self.tree` has 0 `/datum/unit_test` types!
            let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
            let res = idx.discover_unit_tests();
            assert_eq!(
                res["requires_unit_tests_define"],
                json!(true),
                "expected fallback define flag: {res:#?}"
            );
            let tests = res["tests"].as_array().unwrap();
            assert_eq!(tests.len(), 2, "expected 2 fallback tests: {tests:#?}");
            let apc = tests
                .iter()
                .find(|t| t["name"] == "apc_boot")
                .expect("missing apc_boot");
            assert_eq!(apc["line"], json!(6));
            assert_eq!(apc["run_line"], json!(8));
            assert_eq!(apc["group"], json!("power_grid"));

            let smes = tests
                .iter()
                .find(|t| t["name"] == "smes_charge")
                .expect("missing smes_charge");
            assert_eq!(smes["line"], json!(10));
            assert_eq!(smes["run_line"], json!(11));
        }
    }

    #[test]
    fn find_dmm_placements_matches_exact_subtypes_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("station.dme");
        fs::write(&dme, "/obj/machinery/power/apc\n/obj/machinery/power/apc/directional/north\n").unwrap();

        let maps_dir = dir.path().join("_maps");
        fs::create_dir_all(&maps_dir).unwrap();

        // Map 1: contains exact APC, directional subtype APC, and similarly-named `apc_frame` (must NOT match!)
        fs::write(
            maps_dir.join("alpha.dmm"),
            r#""aa" = (/turf/open/floor, /area/station)
"bb" = (/obj/machinery/power/apc{name = "Hallway APC"}, /turf/open/floor, /area/station)
"cc" = (/obj/machinery/power/apc/directional/north, /turf/open/floor, /area/station)
"dd" = (/obj/machinery/power/apc_frame, /turf/open/floor, /area/station)

(1,1,1) = {"
aabbcc
ddaaaa
"}
"#,
        )
        .unwrap();

        // Map 2: contains 2 exact APCs on z=1 and z=2
        fs::write(
            maps_dir.join("beta.dmm"),
            r#""aa" = (/turf/open/floor, /area/station)
"bb" = (/obj/machinery/power/apc, /turf/open/floor, /area/station)

(1,1,1) = {"
bbaa
"}
(1,1,2) = {"
aabb
"}
"#,
        )
        .unwrap();

        // Map 3: unrelated map (skipped by raw pre-filter)
        fs::write(
            maps_dir.join("empty.dmm"),
            r#""aa" = (/turf/open/space, /area/space)

(1,1,1) = {"
aa
"}
"#,
        )
        .unwrap();

        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();

        // 1. Exact only (`include_subtypes = false`): 1 in alpha + 2 in beta = 3 total across 2 maps.
        let exact = idx.find_dmm_placements("/obj/machinery/power/apc", false, 50);
        assert_eq!(exact["type_path"], json!("/obj/machinery/power/apc"));
        assert_eq!(exact["total_maps_matched"], json!(2), "exact: {exact:#?}");
        assert_eq!(exact["total_placements"], json!(3), "exact: {exact:#?}");
        assert_eq!(exact["truncated"], json!(false));
        let exact_arr = exact["placements"].as_array().unwrap();
        assert_eq!(exact_arr.len(), 3);
        assert!(exact_arr
            .iter()
            .all(|p| p["exact_path"] == "/obj/machinery/power/apc"));

        // 2. Include subtypes (`include_subtypes = true`): 2 in alpha (exact + north, NOT apc_frame!) + 2 in beta = 4 total!
        let sub = idx.find_dmm_placements("obj/machinery/power/apc/", true, 50);
        assert_eq!(sub["type_path"], json!("/obj/machinery/power/apc"));
        assert_eq!(sub["total_maps_matched"], json!(2), "sub: {sub:#?}");
        assert_eq!(sub["total_placements"], json!(4), "sub: {sub:#?}");
        assert_eq!(sub["truncated"], json!(false));
        let sub_arr = sub["placements"].as_array().unwrap();
        assert!(sub_arr
            .iter()
            .any(|p| p["exact_path"] == "/obj/machinery/power/apc/directional/north"
                && p["count_in_map"] == json!(2)));
        assert!(!sub_arr
            .iter()
            .any(|p| p["exact_path"] == "/obj/machinery/power/apc_frame"));

        // 3. Truncation with limit = 2
        let limited = idx.find_dmm_placements("/obj/machinery/power/apc", true, 2);
        assert_eq!(limited["total_maps_matched"], json!(2));
        assert_eq!(limited["total_placements"], json!(4));
        assert_eq!(limited["truncated"], json!(true));
        assert_eq!(limited["placements"].as_array().unwrap().len(), 2);

        // 4. Empty / root path returns clean empty payload
        let empty = idx.find_dmm_placements("/", true, 10);
        assert_eq!(empty["total_placements"], json!(0));
        assert_eq!(empty["placements"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn multiline_register_signals_add_element_global_scope_and_body_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("edge_cases.dme");
        let src = concat!(
            "#define COMSIG_GLOB_ALERT \"glob_alert\"\n",                                          // 0
            "#define COMSIG_STEP_IN \"step_in\"\n",                                                 // 1
            "#define PROC_REF(X) (.proc/##X)\n",                                                    // 2
            "#define GLOBAL_PROC_REF(X) (/proc/##X)\n",                                             // 3
            "#define RegisterSignals(t, sigs, p) t._RegisterSignals(sigs, p)\n",                    // 4
            "#define SEND_GLOBAL_SIGNAL(sig, a...) _SendGlobal(sig, list(##a))\n",                  // 5
            "#define AddElement(el, a...) _AddElement(list(el, ##a))\n",                            // 6
            "/proc/ping(val)\n",                                                                    // 7
            "    return val\n",                                                                     // 8
            "/datum/element/sticky\n",                                                              // 9
            "/datum/element/sticky/proc/Attach(datum/target)\n",                                    // 10
            "    return target\n",                                                                  // 11
            "/obj/pad\n",                                                                           // 12
            "/obj/pad/proc/ping()\n",                                                               // 13
            "    return \"member\"\n",                                                              // 14
            "/obj/pad/proc/init_pad()\n",                                                           // 15
            "    AddElement(/datum/element/sticky)\n",                                              // 16
            "    RegisterSignals(\n",                                                               // 17
            "        src,\n",                                                                       // 18
            "        list(COMSIG_GLOB_ALERT, COMSIG_STEP_IN),\n",                                   // 19
            "        PROC_REF(on_alert),\n",                                                        // 20
            "    )\n",                                                                              // 21
            "    var/g = GLOBAL_PROC_REF(ping)\n",                                                  // 22
            "    ping()\n",                                                                         // 23
            "    ::ping(42)\n",                                                                     // 24
            "    return g\n",                                                                       // 25
            "/obj/pad/proc/on_alert(datum/source)\n",                                               // 26
            "    return TRUE\n",                                                                    // 27
            "/proc/broadcast_alert()\n",                                                            // 28
            "    SEND_GLOBAL_SIGNAL(COMSIG_GLOB_ALERT)\n",                                          // 29
        );
        fs::write(&dme, src).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let overlays = HashMap::new();

        // 1. Multi-line `RegisterSignals(..., list(COMSIG_GLOB_ALERT, COMSIG_STEP_IN), PROC_REF(on_alert))`
        //    links `broadcast_alert` (`SEND_GLOBAL_SIGNAL(COMSIG_GLOB_ALERT)`) -> `on_alert`!
        let on_alert_item = idx.prepare_call_hierarchy(&dme, 26, 18, &overlays)[0].clone();
        let inc_alert = idx.call_hierarchy_incoming(&on_alert_item, &overlays);
        assert!(
            inc_alert.as_array().unwrap().iter().any(|c| {
                c["from"]["name"] == "broadcast_alert"
                    && c["from"]["detail"]
                        .as_str()
                        .unwrap_or("")
                        .contains("[signal COMSIG_GLOB_ALERT]")
            }),
            "expected SEND_GLOBAL_SIGNAL caller broadcast_alert: {inc_alert:#?}"
        );

        // And outgoing from `broadcast_alert` reaches `on_alert`!
        let bcast_item = idx.prepare_call_hierarchy(&dme, 28, 10, &overlays)[0].clone();
        let out_bcast = idx.call_hierarchy_outgoing(&bcast_item, &overlays);
        assert!(
            out_bcast
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["to"]["name"] == "on_alert"),
            "expected outgoing SEND_GLOBAL_SIGNAL -> on_alert: {out_bcast:#?}"
        );

        // 2. `AddElement(/datum/element/sticky)` <-> `/datum/element/sticky/proc/Attach` (bidirectional!)
        let init_pad_item = idx.prepare_call_hierarchy(&dme, 15, 18, &overlays)[0].clone();
        let out_pad = idx.call_hierarchy_outgoing(&init_pad_item, &overlays);
        assert!(
            out_pad.as_array().unwrap().iter().any(|c| {
                c["to"]["name"] == "Attach"
                    && c["to"]["detail"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("/datum/element/sticky")
            }),
            "expected AddElement -> Attach in outgoing: {out_pad:#?}"
        );
        let attach_item = idx.prepare_call_hierarchy(&dme, 10, 30, &overlays)[0].clone();
        let inc_attach = idx.call_hierarchy_incoming(&attach_item, &overlays);
        assert!(
            inc_attach
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["from"]["name"] == "init_pad"),
            "expected init_pad -> Attach in incoming: {inc_attach:#?}"
        );

        // 3. Global `/proc/ping` vs shadowed `/obj/pad/proc/ping`:
        //    - Line 23 `ping()` calls `/obj/pad/proc/ping` (NOT global!)
        //    - Line 24 `::ping(42)` and line 22 `GLOBAL_PROC_REF(ping)` call global `/proc/ping`!
        let global_ping_item = idx.prepare_call_hierarchy(&dme, 7, 8, &overlays)[0].clone();
        let inc_gping = idx.call_hierarchy_incoming(&global_ping_item, &overlays);
        let init_pad_gping = inc_gping
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["from"]["name"] == "init_pad")
            .expect("missing init_pad caller for global /proc/ping");
        let gping_lines: Vec<u64> = init_pad_gping["fromRanges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["start"]["line"].as_u64().unwrap())
            .collect();
        assert_eq!(
            gping_lines,
            vec![22, 24],
            "expected ONLY GLOBAL_PROC_REF (22) & ::ping (24), not shadowed ping() (23): {init_pad_gping:#?}"
        );

        // 4. `call_graph_json` invoked on non-call line inside `init_pad` (line 25 `return g`) falls back to enclosing proc,
        //    and depth=0 clamps to 1!
        let graph_fallback = idx.call_graph_json(&dme, 25, 4, 0, &overlays);
        assert_eq!(graph_fallback["root_label"], json!("/obj/pad/proc/init_pad"));
        assert!(
            graph_fallback["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["kind"] == "component" && n["proc_name"] == "Attach"),
            "expected component node for sticky/Attach: {graph_fallback:#?}"
        );
    }

    #[test]
    fn modular_same_type_override_resolves_parent_without_self_loop_and_depth2_keeps_outgoing() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("mod.dme");
        let base_dm = dir.path().join("base.dm");
        let mod_dm = dir.path().join("modular.dm");
        fs::write(&dme, "#include \"base.dm\"\n#include \"modular.dm\"\n").unwrap();

        // Build > 25 incoming callers to trigger CALL_GRAPH_BRANCH_LIMIT on incoming!
        let mut base_src = String::from(concat!(
            "/obj/door/proc/Initialize()\n",
            "\treturn 1\n",
            "/obj/door/airlock/proc/callee_helper()\n",
            "\treturn 2\n",
            "/obj/door/airlock/Initialize()\n",
            "\t. = ..()\n",
            "\tcallee_helper()\n",
        ));
        for i in 0..28 {
            base_src.push_str(&format!(
                "/obj/caller/c{i}/proc/kick(obj/door/airlock/A)\n\tA.Initialize()\n"
            ));
        }
        fs::write(&base_dm, &base_src).unwrap();
        // Modular same-type override of `/obj/door/airlock/Initialize()`!
        fs::write(
            &mod_dm,
            "/obj/door/airlock/Initialize()\n\t. = ..()\n\tcallee_helper()\n",
        )
        .unwrap();

        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let overlays = HashMap::new();

        // 1. Base `airlock/Initialize` (base.dm line 5 -> 0-based line 4):
        //    - selectionRange must point to `Initialize`, NOT col 0!
        //    - `..()` must resolve to `/obj/door/proc/Initialize`, NOT self!
        let prep = idx.prepare_call_hierarchy(&base_dm, 4, 20, &overlays);
        let item = prep.as_array().unwrap()[0].clone();
        assert_eq!(
            item["selectionRange"]["start"]["character"],
            json!(18),
            "expected selectionRange to start at `Initialize` col 18: {item:#?}"
        );
        let out = idx.call_hierarchy_outgoing(&item, &overlays);
        let out_arr = out.as_array().unwrap();
        assert!(
            out_arr
                .iter()
                .any(|c| c["to"]["detail"] == json!("/obj/door") && c["to"]["name"] == json!("Initialize")),
            "expected ..() on base airlock/Initialize to resolve to /obj/door/Initialize (not self): {out_arr:#?}"
        );
        assert!(
            !out_arr
                .iter()
                .any(|c| c["to"]["detail"] == json!("/obj/door/airlock") && c["to"]["name"] == json!("Initialize")),
            "must NOT emit self-loop on base airlock/Initialize: {out_arr:#?}"
        );

        // 2. Call graph at depth=2 when incoming hits 25-branch cap MUST still preserve outgoing `callee_helper` & `/obj/door/Initialize`!
        let g2 = idx.call_graph_json_with_options(&base_dm, 4, 20, 2, 40, None, &overlays);
        let g2_nodes = g2["nodes"].as_array().unwrap();
        let g2_edges = g2["edges"].as_array().unwrap();
        assert!(g2_nodes.len() <= 40, "must honor max_nodes=40, got {}", g2_nodes.len());
        assert!(
            g2_nodes.iter().any(|n| n["direction"] == json!("outgoing") && n["proc_name"] == json!("callee_helper")),
            "depth=2 must NEVER starve outgoing callees when incoming hits branch limit: {g2:#?}"
        );
        assert!(
            !g2_edges.iter().any(|e| e["from"] == e["to"]),
            "callGraph must have ZERO self-loop edges: {g2_edges:#?}"
        );
    }
}
