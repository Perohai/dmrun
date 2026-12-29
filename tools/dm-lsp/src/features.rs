//! Extended LSP & IDE features backed by `WorkspaceIndex` and `dmrun-atelier`:
//! - Find All References (`textDocument/references`)
//! - Go to Implementation / Subtypes & Proc Overrides (`textDocument/implementation`)
//! - Go to Type Definition (`textDocument/typeDefinition`)
//! - Signature Help (`textDocument/signatureHelp`)
//! - Prepare Rename & Workspace Rename (`textDocument/prepareRename`, `textDocument/rename`)
//! - Semantic Tokens (`textDocument/semanticTokens/full`)
//! - Code Lens (`textDocument/codeLens`)
//! - Document Links (`textDocument/documentLink`)
//! - DMI Icon Hover Previews, `icon_state` / `icon` Completion, and Icon-State Diagnostics
//! - Object Tree sidebar query API (`dmrun/objectTree`, `dmrun/typeAtPosition`)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use dm::ast::ProcDeclKind;
use dm::constants::Constant;
use dm::objtree::{ProcRef, TypeRef};
use serde_json::{json, Value};

use crate::atelier_rpc::{cached_inspect_dmi, list_dmi_files, render_dmi_state_preview};
use crate::engine_source::{EngineSourceHit, EngineSourceIndex};
use crate::workspace::{
    analyze_cursor, char_col_to_byte, format_proc_signature, format_var_detail, is_ident_byte,
    is_path_byte, matches_prefix, normalize_dm_path, normalize_path, path_to_uri,
    split_member_path, CursorTarget, WorkspaceIndex,
};

/// Ordered semantic token types advertised in LSP `semanticTokensProvider.legend`.
pub const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "type",      // 0: DM type paths (/obj/item, /mob/living)
    "function",  // 1: Global procs & builtins
    "method",    // 2: Type procs & verbs
    "property",  // 3: Type vars / fields
    "variable",  // 4: Local vars / globals
    "parameter", // 5: Proc parameters
    "macro",     // 6: #define macros
    "keyword",   // 7: DM keywords (var, proc, verb, src, usr, world)
];

/// Ordered semantic token modifiers advertised in LSP `semanticTokensProvider.legend`.
pub const SEMANTIC_TOKEN_MODIFIERS: &[&str] = &[
    "declaration",    // bit 0
    "readonly",       // bit 1 (const / macro)
    "defaultLibrary", // bit 2 (built-in)
    "static",         // bit 3 (global / static vars)
];

const TOK_TYPE: u32 = 0;
const TOK_FUNCTION: u32 = 1;
const TOK_METHOD: u32 = 2;
const TOK_PROPERTY: u32 = 3;
const TOK_VARIABLE: u32 = 4;
const TOK_PARAMETER: u32 = 5;
const TOK_MACRO: u32 = 6;

const MOD_DECLARATION: u32 = 1 << 0;
const MOD_READONLY: u32 = 1 << 1;
const MOD_DEFAULT_LIB: u32 = 1 << 2;
const MOD_STATIC: u32 = 1 << 3;

#[derive(Debug, Clone)]
enum ResolvedSymbol {
    TypePath(String),
    Macro(String),
    Local {
        file: PathBuf,
        start_line: u32,
        end_line: u32,
        name: String,
    },
    Member {
        name: String,
        #[allow(dead_code)]
        is_proc: bool,
    },
}

impl WorkspaceIndex {
    // -----------------------------------------------------------------------
    // 1. Find All References (`textDocument/references`)
    // -----------------------------------------------------------------------

    pub fn references(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        include_declaration: bool,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(sym) = self.resolve_symbol_at(path, line0, col0, overlays) else {
            return json!([]);
        };
        let locs = self.find_symbol_occurrences(&sym, include_declaration, overlays, 500);
        Value::Array(locs)
    }

    fn resolve_symbol_at(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<ResolvedSymbol> {
        let text = self.read_text(path, overlays)?;
        let line_str = text.lines().nth(line0 as usize)?;
        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);
        let ctx = analyze_cursor(line_str, col0 as usize)?;

        match ctx {
            CursorTarget::Path { prefix, full } => {
                for candidate in [&prefix, &full] {
                    let norm = normalize_dm_path(candidate, &current_type);
                    if let Some((_, marker, name)) = split_member_path(&norm) {
                        return Some(ResolvedSymbol::Member {
                            name: name.to_owned(),
                            is_proc: marker != "var",
                        });
                    }
                    if self.tree.find(&norm).is_some() {
                        return Some(ResolvedSymbol::TypePath(norm));
                    }
                    if let Some((owner, name)) = norm.rsplit_once('/') {
                        let ty = if owner.is_empty() {
                            Some(self.tree.root())
                        } else {
                            self.tree.find(owner)
                        };
                        if let Some(t) = ty {
                            if t.get_proc(name).is_some() {
                                return Some(ResolvedSymbol::Member {
                                    name: name.to_owned(),
                                    is_proc: true,
                                });
                            }
                            if t.get_var_declaration(name).is_some() || t.get_value(name).is_some() {
                                return Some(ResolvedSymbol::Member {
                                    name: name.to_owned(),
                                    is_proc: false,
                                });
                            }
                        }
                    }
                }
                // Fallback for `var/<type>/<name>` or `var/<name>` declarations where
                // `analyze_cursor` stripped `var/` into `/<...>/<name>`.
                if let Some(leaf) = prefix.rsplit('/').next().filter(|s| !s.is_empty()) {
                    if let Some(pr) = enclosing_proc {
                        if pr.locals.iter().any(|l| l.name == leaf) {
                            return Some(ResolvedSymbol::Local {
                                file: normalize_path(path),
                                start_line: pr.start_line.saturating_sub(1),
                                end_line: pr.end_line.saturating_sub(1),
                                name: leaf.to_owned(),
                            });
                        }
                    }
                    if !current_type.is_empty() {
                        if let Some(ty) = self.tree.find(&current_type) {
                            if ty.get_var_declaration(leaf).is_some() || ty.get_value(leaf).is_some()
                            {
                                return Some(ResolvedSymbol::Member {
                                    name: leaf.to_owned(),
                                    is_proc: false,
                                });
                            }
                            if ty.get_proc(leaf).is_some() {
                                return Some(ResolvedSymbol::Member {
                                    name: leaf.to_owned(),
                                    is_proc: true,
                                });
                            }
                        }
                    }
                }
                None
            }
            CursorTarget::Member { receiver, member } => {
                let is_proc = self
                    .resolve_receiver_type(&receiver, &current_type, enclosing_proc)
                    .is_some_and(|ty| ty.get_proc(&member).is_some());
                Some(ResolvedSymbol::Member {
                    name: member,
                    is_proc,
                })
            }
            CursorTarget::Ident(ident) => {
                if self.macros.contains_key(&ident) {
                    return Some(ResolvedSymbol::Macro(ident));
                }
                if let Some(pr) = enclosing_proc {
                    if pr.locals.iter().any(|l| l.name == ident) {
                        return Some(ResolvedSymbol::Local {
                            file: normalize_path(path),
                            start_line: pr.start_line.saturating_sub(1),
                            end_line: pr.end_line.saturating_sub(1),
                            name: ident,
                        });
                    }
                }
                if !current_type.is_empty() {
                    if let Some(ty) = self.tree.find(&current_type) {
                        if ty.get_proc(&ident).is_some() {
                            return Some(ResolvedSymbol::Member {
                                name: ident,
                                is_proc: true,
                            });
                        }
                        if ty.get_var_declaration(&ident).is_some()
                            || ty.get_value(&ident).is_some()
                        {
                            return Some(ResolvedSymbol::Member {
                                name: ident,
                                is_proc: false,
                            });
                        }
                    }
                }
                if self.tree.root().get_proc(&ident).is_some() {
                    return Some(ResolvedSymbol::Member {
                        name: ident,
                        is_proc: true,
                    });
                }
                if self.tree.root().get_var_declaration(&ident).is_some()
                    || self.tree.root().get_value(&ident).is_some()
                {
                    return Some(ResolvedSymbol::Member {
                        name: ident,
                        is_proc: false,
                    });
                }
                let as_abs = format!("/{ident}");
                if self.tree.find(&as_abs).is_some() {
                    return Some(ResolvedSymbol::TypePath(as_abs));
                }
                Some(ResolvedSymbol::Member {
                    name: ident,
                    is_proc: false,
                })
            }
        }
    }

    fn find_symbol_occurrences(
        &self,
        sym: &ResolvedSymbol,
        include_declaration: bool,
        overlays: &HashMap<PathBuf, String>,
        limit: usize,
    ) -> Vec<Value> {
        let mut results = Vec::new();
        let mut seen: HashSet<(PathBuf, u32, u32)> = HashSet::new();

        match sym {
            ResolvedSymbol::Local {
                file,
                start_line,
                end_line,
                name,
            } => {
                let Some(text) = self.read_text(file, overlays) else {
                    return results;
                };
                let Some(uri) = path_to_uri(file) else {
                    return results;
                };
                let mut in_block_comment = false;
                for (line_idx, line) in text.lines().enumerate() {
                    let line0 = line_idx as u32;
                    let code_spans = scan_code_spans(line, &mut in_block_comment);
                    if line0 < *start_line || line0 > *end_line {
                        continue;
                    }
                    for (span_start, span_end) in code_spans {
                        for col_byte in find_ident_in_slice(&line[span_start..span_end], name) {
                            let abs_byte = span_start + col_byte;
                            let col_utf16 = byte_to_utf16_col(line, abs_byte);
                            if !include_declaration
                                && line0 == *start_line
                                && line[..abs_byte].contains("var/")
                            {
                                continue;
                            }
                            if seen.insert((file.clone(), line0, col_utf16)) {
                                results.push(json!({
                                    "uri": uri,
                                    "range": {
                                        "start": { "line": line0, "character": col_utf16 },
                                        "end": { "line": line0, "character": col_utf16 + name.len() as u32 }
                                    }
                                }));
                            }
                        }
                    }
                }
            }
            ResolvedSymbol::TypePath(target_path) => {
                for file in self.candidate_source_files(overlays) {
                    if results.len() >= limit {
                        break;
                    }
                    let Some(text) = self.read_text(&file, overlays) else {
                        continue;
                    };
                    let Some(uri) = path_to_uri(&file) else {
                        continue;
                    };
                    let mut in_block_comment = false;
                    for (line_idx, line) in text.lines().enumerate() {
                        let line0 = line_idx as u32;
                        let code_spans = scan_code_spans(line, &mut in_block_comment);
                        for (span_start, span_end) in code_spans {
                            let slice = &line[span_start..span_end];
                            let mut search_from = 0usize;
                            while let Some(rel) = slice[search_from..].find(target_path.as_str()) {
                                let abs_rel = search_from + rel;
                                let after = abs_rel + target_path.len();
                                let before_ok = abs_rel == 0
                                    || !is_path_byte(slice.as_bytes()[abs_rel - 1]);
                                let after_ok = after >= slice.len()
                                    || !is_ident_byte(slice.as_bytes()[after]);
                                if before_ok && after_ok {
                                    let abs_byte = span_start + abs_rel;
                                    let col_utf16 = byte_to_utf16_col(line, abs_byte);
                                    if seen.insert((file.clone(), line0, col_utf16)) {
                                        results.push(json!({
                                            "uri": uri,
                                            "range": {
                                                "start": { "line": line0, "character": col_utf16 },
                                                "end": { "line": line0, "character": col_utf16 + target_path.len() as u32 }
                                            }
                                        }));
                                        if results.len() >= limit {
                                            break;
                                        }
                                    }
                                }
                                search_from = abs_rel + 1;
                            }
                        }
                    }
                }
            }
            ResolvedSymbol::Macro(name) | ResolvedSymbol::Member { name, .. } => {
                let decl_loc = match sym {
                    ResolvedSymbol::Macro(m) => self
                        .macros
                        .get(m)
                        .filter(|info| !info.is_builtin)
                        .and_then(|info| {
                            let p = self.location_path(info.location)?;
                            Some((p.clone(), info.location.line.saturating_sub(1)))
                        }),
                    _ => None,
                };
                for file in self.candidate_source_files(overlays) {
                    if results.len() >= limit {
                        break;
                    }
                    let Some(text) = self.read_text(&file, overlays) else {
                        continue;
                    };
                    let Some(uri) = path_to_uri(&file) else {
                        continue;
                    };
                    let mut in_block_comment = false;
                    for (line_idx, line) in text.lines().enumerate() {
                        let line0 = line_idx as u32;
                        let code_spans = scan_code_spans(line, &mut in_block_comment);
                        for (span_start, span_end) in code_spans {
                            for col_byte in find_ident_in_slice(&line[span_start..span_end], name) {
                                let abs_byte = span_start + col_byte;
                                if !include_declaration {
                                    if let Some((ref dp, dl)) = decl_loc {
                                        if *dp == file && dl == line0 {
                                            continue;
                                        }
                                    }
                                }
                                let col_utf16 = byte_to_utf16_col(line, abs_byte);
                                if seen.insert((file.clone(), line0, col_utf16)) {
                                    results.push(json!({
                                        "uri": uri,
                                        "range": {
                                            "start": { "line": line0, "character": col_utf16 },
                                            "end": { "line": line0, "character": col_utf16 + name.len() as u32 }
                                        }
                                    }));
                                    if results.len() >= limit {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        results
    }

    fn candidate_source_files(&self, overlays: &HashMap<PathBuf, String>) -> Vec<PathBuf> {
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

    // -----------------------------------------------------------------------
    // 2. Go to Implementation / Subtypes & Proc Overrides (`textDocument/implementation`)
    // -----------------------------------------------------------------------

    pub fn implementation(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(text) = self.read_text(path, overlays) else {
            return json!([]);
        };
        let Some(line_str) = text.lines().nth(line0 as usize) else {
            return json!([]);
        };
        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);
        let Some(ctx) = analyze_cursor(line_str, col0 as usize) else {
            return json!([]);
        };

        let mut locs: Vec<Value> = Vec::new();

        match ctx {
            CursorTarget::Path { prefix, full } => {
                let norm = normalize_dm_path(&prefix, &current_type);
                let norm_full = normalize_dm_path(&full, &current_type);
                if let Some((owner, marker, name)) =
                    split_member_path(&norm).or_else(|| split_member_path(&norm_full))
                {
                    if marker == "proc" || marker == "verb" {
                        let base_ty = if owner.is_empty() {
                            Some(self.tree.root())
                        } else {
                            self.tree.find(owner)
                        };
                        if let Some(ty) = base_ty {
                            self.collect_proc_overrides(ty, name, &mut locs);
                        }
                    }
                } else if let Some(ty) = self.tree.find(&norm).or_else(|| self.tree.find(&norm_full)) {
                    self.collect_subtype_locations(ty, &mut locs);
                } else if let Some((owner, name)) = norm.rsplit_once('/') {
                    if let Some(ty) = self.tree.find(owner) {
                        if ty.get_proc(name).is_some() {
                            self.collect_proc_overrides(ty, name, &mut locs);
                        }
                    }
                }
            }
            CursorTarget::Member { receiver, member } => {
                if let Some(ty) = self.resolve_receiver_type(&receiver, &current_type, enclosing_proc) {
                    self.collect_proc_overrides(ty, &member, &mut locs);
                }
            }
            CursorTarget::Ident(ident) => {
                if !current_type.is_empty() {
                    if let Some(ty) = self.tree.find(&current_type) {
                        if ty.get_proc(&ident).is_some() {
                            self.collect_proc_overrides(ty, &ident, &mut locs);
                        }
                    }
                }
                if locs.is_empty() {
                    if let Some(ty) = self.tree.find(&format!("/{ident}")) {
                        self.collect_subtype_locations(ty, &mut locs);
                    }
                }
            }
        }

        Value::Array(locs)
    }

    fn collect_subtype_locations(&self, base: TypeRef<'_>, out: &mut Vec<Value>) {
        let prefix = if base.is_root() {
            "/".to_owned()
        } else {
            format!("{}/", base.path)
        };
        for ty in self.tree.iter_types() {
            if ty.is_root() || ty.path == base.path || ty.location.is_builtins() {
                continue;
            }
            if ty.path.starts_with(&prefix) {
                if let Some(loc) = self.to_lsp_location(ty.location, ty.name().len()) {
                    out.push(loc);
                    if out.len() >= 200 {
                        break;
                    }
                }
            }
        }
    }

    fn collect_proc_overrides(&self, base: TypeRef<'_>, proc_name: &str, out: &mut Vec<Value>) {
        // Walk up to the declaring ancestor if possible, so all siblings/overrides show up.
        let root_owner = base
            .get_proc(proc_name)
            .map(|p| {
                let mut cur = p;
                while let Some(parent) = cur.parent_proc() {
                    cur = parent;
                }
                cur.ty()
            })
            .unwrap_or(base);
        let prefix = if root_owner.is_root() {
            "/".to_owned()
        } else {
            format!("{}/", root_owner.path)
        };
        for ty in self.tree.iter_types() {
            let matches_tree = ty.path == root_owner.path || ty.path.starts_with(&prefix);
            if !matches_tree {
                continue;
            }
            if let Some(tp) = ty.procs.get(proc_name) {
                for pv in &tp.value {
                    if !pv.location.is_builtins() {
                        if let Some(loc) = self.to_lsp_location(pv.location, proc_name.len()) {
                            out.push(loc);
                            if out.len() >= 200 {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 3. Go to Type Definition (`textDocument/typeDefinition`)
    // -----------------------------------------------------------------------

    pub fn type_definition(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<Value> {
        let text = self.read_text(path, overlays)?;
        let line_str = text.lines().nth(line0 as usize)?;
        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);
        let ctx = analyze_cursor(line_str, col0 as usize)?;

        let target_ty = match ctx {
            CursorTarget::Ident(ident) => {
                self.resolve_ident_type(&ident, &current_type, enclosing_proc)
            }
            CursorTarget::Member { receiver, member } => {
                let recv_ty = self.resolve_receiver_type(&receiver, &current_type, enclosing_proc)?;
                let decl = recv_ty.get_var_declaration(&member)?;
                if decl.var_type.type_path.is_empty() {
                    return None;
                }
                let p = format!("/{}", decl.var_type.type_path.join("/"));
                self.tree.find(&p)
            }
            CursorTarget::Path { prefix, full } => {
                let norm = normalize_dm_path(&prefix, &current_type);
                self.tree
                    .find(&norm)
                    .or_else(|| self.tree.find(&normalize_dm_path(&full, &current_type)))
            }
        }?;

        if target_ty.location.is_builtins() {
            return None;
        }
        self.to_lsp_location(target_ty.location, target_ty.name().len())
    }

    // -----------------------------------------------------------------------
    // 4. Signature Help (`textDocument/signatureHelp`)
    // -----------------------------------------------------------------------

    pub fn signature_help(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(text) = self.read_text(path, overlays) else {
            return Value::Null;
        };
        let Some(line_str) = text.lines().nth(line0 as usize) else {
            return Value::Null;
        };
        let Some((callee_expr, active_param)) = parse_call_site(line_str, col0 as usize) else {
            return Value::Null;
        };
        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);

        // Handle `..(` -> parent proc of enclosing proc.
        if callee_expr == ".." {
            if let Some(pr) = enclosing_proc {
                let owner_ty = if pr.type_path.is_empty() {
                    Some(self.tree.root())
                } else {
                    self.tree.find(&pr.type_path)
                };
                if let Some(parent_proc) = owner_ty
                    .and_then(|ty| ty.get_proc(&pr.proc_name))
                    .and_then(|p| p.parent_proc())
                {
                    return self.build_proc_signature_help(parent_proc, active_param, overlays);
                }
            }
            return Value::Null;
        }

        // Handle `receiver.proc(` or `receiver:proc(`.
        if let Some((receiver, member)) = split_call_receiver(&callee_expr) {
            if let Some(recv_ty) = self.resolve_receiver_type(receiver, &current_type, enclosing_proc) {
                if let Some(proc_ref) = recv_ty.get_proc(member) {
                    return self.build_proc_signature_help(proc_ref, active_param, overlays);
                }
            }
            // Fallback: search by proc name in any type if receiver is untyped.
            if let Some(proc_ref) = self.find_any_proc_by_name(member) {
                return self.build_proc_signature_help(proc_ref, active_param, overlays);
            }
            return Value::Null;
        }

        // Handle explicit path `/obj/foo/proc/bar(` or `/proc/bar(`.
        if callee_expr.contains('/') {
            let norm = normalize_dm_path(&callee_expr, &current_type);
            if let Some((owner, _, name)) = split_member_path(&norm) {
                let ty = if owner.is_empty() {
                    Some(self.tree.root())
                } else {
                    self.tree.find(owner)
                };
                if let Some(proc_ref) = ty.and_then(|t| t.get_proc(name)) {
                    return self.build_proc_signature_help(proc_ref, active_param, overlays);
                }
            }
        }

        // Handle function-like macro `#define FOO(a, b)`.
        if let Some(m) = self.macros.get(&callee_expr) {
            if m.is_function {
                let params = extract_macro_params(&m.signature);
                let param_objs: Vec<Value> = params.iter().map(|p| json!({ "label": p })).collect();
                let doc = self.doc_for_location_pub(m.location, overlays);
                let mut sig_obj = json!({
                    "label": m.signature,
                    "parameters": param_objs,
                });
                if let Some(d) = doc {
                    sig_obj["documentation"] = json!({ "kind": "markdown", "value": d });
                }
                return json!({
                    "signatures": [sig_obj],
                    "activeSignature": 0,
                    "activeParameter": active_param.min(params.len().saturating_sub(1))
                });
            }
        }

        // Handle enclosing type proc, then global/builtin proc.
        if !current_type.is_empty() {
            if let Some(proc_ref) = self
                .tree
                .find(&current_type)
                .and_then(|ty| ty.get_proc(&callee_expr))
            {
                return self.build_proc_signature_help(proc_ref, active_param, overlays);
            }
        }
        if let Some(proc_ref) = self.tree.root().get_proc(&callee_expr) {
            return self.build_proc_signature_help(proc_ref, active_param, overlays);
        }

        Value::Null
    }

    fn build_proc_signature_help(
        &self,
        proc_ref: ProcRef<'_>,
        active_param: usize,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let decl = proc_ref.get_declaration();
        let pv = proc_ref.get();
        let label = format_proc_signature(&proc_ref.ty().path, proc_ref.name(), decl, pv);
        let params: Vec<Value> = pv
            .parameters
            .iter()
            .map(|p| json!({ "label": crate::workspace::format_parameter(p) }))
            .collect();
        let mut sig = json!({
            "label": label,
            "parameters": params,
        });
        if let Some(doc) = self.doc_for_location_pub(proc_ref.location, overlays) {
            sig["documentation"] = json!({ "kind": "markdown", "value": doc });
        }
        let active = if params.is_empty() {
            0
        } else {
            active_param.min(params.len() - 1)
        };
        json!({
            "signatures": [sig],
            "activeSignature": 0,
            "activeParameter": active
        })
    }

    fn find_any_proc_by_name<'a>(&'a self, name: &str) -> Option<ProcRef<'a>> {
        for ty in self.tree.iter_types() {
            if ty.procs.contains_key(name) {
                if let Some(p) = ty.get_proc(name) {
                    return Some(p);
                }
            }
        }
        None
    }

    // -----------------------------------------------------------------------
    // 5. Prepare Rename & Rename (`textDocument/prepareRename`, `textDocument/rename`)
    // -----------------------------------------------------------------------

    pub fn prepare_rename(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(text) = self.read_text(path, overlays) else {
            return Value::Null;
        };
        let Some(line_str) = text.lines().nth(line0 as usize) else {
            return Value::Null;
        };
        let Some((ident, start_col, end_col)) = ident_span_at(line_str, col0 as usize) else {
            return Value::Null;
        };
        // Refuse renaming built-in keywords or built-in root types.
        if matches!(
            ident.as_str(),
            "var" | "proc" | "verb" | "src" | "usr" | "world" | "args" | "null" | "datum" | "atom"
                | "area" | "turf" | "obj" | "mob" | "client" | "list"
        ) {
            return Value::Null;
        }
        if let Some(m) = self.macros.get(&ident) {
            if m.is_builtin {
                return Value::Null;
            }
        }
        json!({
            "range": {
                "start": { "line": line0, "character": start_col },
                "end": { "line": line0, "character": end_col }
            },
            "placeholder": ident
        })
    }

    pub fn rename(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        new_name: &str,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let new_name = new_name.trim();
        if new_name.is_empty()
            || !new_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || new_name.as_bytes()[0].is_ascii_digit()
        {
            return Value::Null;
        }
        let Some(sym) = self.resolve_symbol_at(path, line0, col0, overlays) else {
            return Value::Null;
        };
        // For type paths, rename only the final segment across references to that type.
        let (locs, replacement) = match &sym {
            ResolvedSymbol::TypePath(tp) => {
                let Some((parent, _old_leaf)) = tp.rsplit_once('/') else {
                    return Value::Null;
                };
                let new_full = if parent.is_empty() {
                    format!("/{new_name}")
                } else {
                    format!("{parent}/{new_name}")
                };
                (
                    self.find_symbol_occurrences(&sym, true, overlays, 500),
                    new_full,
                )
            }
            _ => (
                self.find_symbol_occurrences(&sym, true, overlays, 500),
                new_name.to_owned(),
            ),
        };

        let mut changes: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for loc in locs {
            let Some(uri) = loc.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(range) = loc.get("range").cloned() else {
                continue;
            };
            changes.entry(uri.to_owned()).or_default().push(json!({
                "range": range,
                "newText": replacement
            }));
        }
        json!({ "changes": changes })
    }

    // -----------------------------------------------------------------------
    // 6. Semantic Tokens (`textDocument/semanticTokens/full`)
    // -----------------------------------------------------------------------

    pub fn semantic_tokens_full(
        &self,
        path: &Path,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(text) = self.read_text(path, overlays) else {
            return json!({ "data": [] });
        };

        let mut raw_tokens: Vec<(u32, u32, u32, u32, u32)> = Vec::new();
        let mut in_block_comment = false;
        let mut skip_pp_continuation = false;

        for (line_idx, line) in text.lines().enumerate() {
            let line0 = line_idx as u32;
            if skip_pp_continuation {
                skip_pp_continuation = line.trim_end_matches('\r').ends_with('\\');
                continue;
            }
            let was_in_block_comment = in_block_comment;
            let code_spans = scan_code_spans(line, &mut in_block_comment);
            if code_spans.is_empty() {
                continue;
            }

            // Detect preprocessor directives at the start of the line so `#warn` / `#error` /
            // `#include` / `#pragma` message text is never painted as code symbols, and
            // `#if defined(...)` never paints `defined` as a method call.
            let mut min_code_byte = 0usize;
            let mut pp_macro_only = false;
            if !was_in_block_comment {
                let bytes = line.as_bytes();
                let mut p = 0usize;
                while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if p < bytes.len() && bytes[p] == b'#' {
                    p += 1;
                    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                        p += 1;
                    }
                    let dir_start = p;
                    while p < bytes.len() && bytes[p].is_ascii_alphabetic() {
                        p += 1;
                    }
                    let directive = &line[dir_start..p];
                    min_code_byte = p;
                    if matches!(directive, "warn" | "error" | "include" | "pragma") {
                        skip_pp_continuation = line.trim_end_matches('\r').ends_with('\\');
                        continue;
                    }
                    if matches!(directive, "else" | "endif") {
                        continue;
                    }
                    if matches!(directive, "if" | "elif" | "ifdef" | "ifndef" | "undef") {
                        pp_macro_only = true;
                    }
                }
            }

            let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);
            let local_names: HashMap<&str, bool> = enclosing_proc
                .map(|pr| {
                    pr.locals
                        .iter()
                        .map(|l| (l.name.as_str(), l.is_param))
                        .collect()
                })
                .unwrap_or_default();

            let bytes = line.as_bytes();
            for (span_start, span_end) in code_spans {
                let mut i = span_start.max(min_code_byte);
                while i < span_end {
                    let b = bytes[i];
                    if b.is_ascii_alphabetic() || b == b'_' {
                        let start = i;
                        i += 1;
                        while i < span_end && is_ident_byte(bytes[i]) {
                            i += 1;
                        }
                        let ident = &line[start..i];
                        let prev_byte = if start > span_start {
                            Some(bytes[start - 1])
                        } else {
                            None
                        };
                        let next_byte = bytes.get(i).copied();

                        if matches!(
                            ident,
                            "var" | "proc" | "verb" | "if" | "else" | "for" | "while" | "do"
                                | "switch" | "return" | "spawn" | "sleep" | "new" | "del" | "in"
                                | "to" | "as" | "src" | "usr" | "args" | "world" | "null" | "try"
                                | "catch" | "throw" | "break" | "continue" | "goto" | "set"
                                | "tmp" | "const" | "static" | "global" | "final" | "protected"
                                | "private" | "step" | "defined"
                        ) {
                            continue;
                        }

                        let mut tok: Option<(u32, u32)> = None;

                        if pp_macro_only {
                            if let Some(m) = self.macros.get(ident) {
                                let mut mods = MOD_READONLY;
                                if m.is_builtin {
                                    mods |= MOD_DEFAULT_LIB;
                                }
                                tok = Some((TOK_MACRO, mods));
                            }
                        } else if let Some(m) = self.macros.get(ident) {
                            let mut mods = if m.is_function { 0 } else { MOD_READONLY };
                            if m.is_builtin {
                                mods |= MOD_DEFAULT_LIB;
                            }
                            tok = Some((TOK_MACRO, mods));
                        } else if prev_byte == Some(b'/') || next_byte == Some(b'/') {
                            // Segment of an absolute or relative DM path (type path, proc decl,
                            // typed parameter `datum/source`, `atom/movable/AM`, or `var/static/list/x`).
                            if prev_byte == Some(b'/') && next_byte == Some(b'(') {
                                tok = Some((TOK_METHOD, MOD_DECLARATION));
                            } else {
                                let mut ps = start;
                                while ps > span_start && is_path_byte(bytes[ps - 1]) {
                                    ps -= 1;
                                }
                                let raw = &line[ps..i];
                                let (stripped, is_var_decl, is_static_decl) =
                                    strip_dm_var_and_modifiers(raw);
                                let candidate = if stripped.is_empty() {
                                    String::new()
                                } else if stripped.starts_with('/') {
                                    stripped.to_owned()
                                } else {
                                    format!("/{stripped}")
                                };
                                let is_known_type = !candidate.is_empty()
                                    && (self.tree.find(&candidate).is_some()
                                        || is_builtin_dm_type_path(&candidate));
                                let followed_by_slash = next_byte == Some(b'/');

                                if is_known_type && (followed_by_slash || !is_var_decl) {
                                    tok = Some((TOK_TYPE, 0));
                                } else if !followed_by_slash
                                    && (raw.contains("/proc/")
                                        || raw.contains("/verb/")
                                        || raw.starts_with("proc/")
                                        || raw.starts_with("verb/"))
                                {
                                    tok = Some((TOK_METHOD, MOD_DECLARATION));
                                } else if !followed_by_slash {
                                    if let Some(&is_param) = local_names.get(ident) {
                                        let mut mods = if is_var_decl { MOD_DECLARATION } else { 0 };
                                        if is_static_decl {
                                            mods |= MOD_STATIC;
                                        }
                                        tok = Some((
                                            if is_param { TOK_PARAMETER } else { TOK_VARIABLE },
                                            mods,
                                        ));
                                    } else if is_var_decl {
                                        let mut mods = MOD_DECLARATION;
                                        if is_static_decl {
                                            mods |= MOD_STATIC;
                                        }
                                        let kind = if enclosing_proc.is_some() {
                                            TOK_VARIABLE
                                        } else {
                                            TOK_PROPERTY
                                        };
                                        tok = Some((kind, mods));
                                    }
                                }
                            }
                        } else if let Some(&is_param) = local_names.get(ident) {
                            tok = Some((
                                if is_param { TOK_PARAMETER } else { TOK_VARIABLE },
                                0,
                            ));
                        } else if next_byte == Some(b'(') {
                            if prev_byte == Some(b'.') || prev_byte == Some(b':') {
                                tok = Some((TOK_METHOD, 0));
                            } else if is_builtin_dm_constructor(ident) {
                                tok = Some((TOK_FUNCTION, MOD_DEFAULT_LIB));
                            } else if let Some(p) = self.tree.root().get_proc(ident) {
                                let mods = if p.is_builtin() { MOD_DEFAULT_LIB } else { 0 };
                                tok = Some((TOK_FUNCTION, mods));
                            } else {
                                tok = Some((TOK_METHOD, 0));
                            }
                        } else if prev_byte == Some(b'.') || prev_byte == Some(b':') {
                            tok = Some((TOK_PROPERTY, 0));
                        } else if !current_type.is_empty() {
                            if let Some(ty) = self.tree.find(&current_type) {
                                if ty.get_var_declaration(ident).is_some()
                                    || ty.get_value(ident).is_some()
                                {
                                    tok = Some((TOK_PROPERTY, 0));
                                }
                            }
                            if tok.is_none()
                                && (self.tree.root().get_var_declaration(ident).is_some()
                                    || self.tree.root().get_value(ident).is_some())
                            {
                                tok = Some((TOK_VARIABLE, MOD_STATIC));
                            }
                        } else if self.tree.root().get_var_declaration(ident).is_some()
                            || self.tree.root().get_value(ident).is_some()
                        {
                            tok = Some((TOK_VARIABLE, MOD_STATIC));
                        }

                        if let Some((tt, mods)) = tok {
                            let col = byte_to_utf16_col(line, start);
                            let len = ident.encode_utf16().count() as u32;
                            raw_tokens.push((line0, col, len, tt, mods));
                        }
                    } else {
                        i += 1;
                    }
                }
            }
        }

        // Delta-encode per LSP spec: [deltaLine, deltaStartChar, length, tokenType, tokenModifiers].
        let mut data: Vec<u32> = Vec::with_capacity(raw_tokens.len() * 5);
        let mut prev_line = 0u32;
        let mut prev_col = 0u32;
        for (line, col, len, tt, mods) in raw_tokens {
            let delta_line = line - prev_line;
            let delta_col = if delta_line == 0 { col - prev_col } else { col };
            data.push(delta_line);
            data.push(delta_col);
            data.push(len);
            data.push(tt);
            data.push(mods);
            prev_line = line;
            prev_col = col;
        }
        json!({ "data": data })
    }

    // -----------------------------------------------------------------------
    // 7. Code Lens (`textDocument/codeLens`)
    // -----------------------------------------------------------------------

    pub fn code_lens(&self, path: &Path) -> Value {
        let norm = normalize_path(path);
        let Some(file_id) = self.path_to_file_id.get(&norm).copied() else {
            return json!([]);
        };
        let Some(uri) = path_to_uri(&norm) else {
            return json!([]);
        };

        let mut lenses: Vec<Value> = Vec::new();

        for ty in self.tree.iter_types() {
            if !ty.is_root() && ty.location.file == file_id && !ty.location.is_builtins() {
                let subtypes = ty.children().count();
                if subtypes > 0 {
                    let line0 = ty.location.line.saturating_sub(1);
                    let col0 = ty.location.column.saturating_sub(1) as u32;
                    let label = if subtypes == 1 {
                        "1 subtype".to_owned()
                    } else {
                        format!("{subtypes} subtypes")
                    };
                    lenses.push(json!({
                        "range": {
                            "start": { "line": line0, "character": col0 },
                            "end": { "line": line0, "character": col0 + ty.name().len() as u32 }
                        },
                        "command": {
                            "title": label,
                            "command": "dmrun.peekImplementations",
                            "arguments": [uri, line0, col0]
                        }
                    }));
                }
            }

            for (proc_name, tp) in ty.procs.iter() {
                for pv in &tp.value {
                    if pv.location.file != file_id || pv.location.is_builtins() {
                        continue;
                    }
                    let line0 = pv.location.line.saturating_sub(1);
                    let col0 = pv.location.column.saturating_sub(1) as u32;

                    if let Some(pref) = ty.get_proc(proc_name) {
                        if let Some(parent) = pref.parent_proc() {
                            let parent_label = if parent.ty().is_root() {
                                format!("Overrides /proc/{proc_name}")
                            } else {
                                format!("Overrides {}/proc/{proc_name}", parent.ty().path)
                            };
                            let parent_loc = if !parent.location.is_builtins() {
                                self.to_lsp_location(parent.location, proc_name.len())
                            } else {
                                None
                            };
                            if let Some(ploc) = parent_loc {
                                lenses.push(json!({
                                    "range": {
                                        "start": { "line": line0, "character": col0 },
                                        "end": { "line": line0, "character": col0 + proc_name.len() as u32 }
                                    },
                                    "command": {
                                        "title": parent_label,
                                        "command": "dmrun.gotoLocation",
                                        "arguments": [ploc]
                                    }
                                }));
                            }
                        }

                        // Count subtype overrides
                        let prefix = if ty.is_root() {
                            "/".to_owned()
                        } else {
                            format!("{}/", ty.path)
                        };
                        let mut override_count = 0usize;
                        for sub in self.tree.iter_types() {
                            if sub.path != ty.path
                                && sub.path.starts_with(&prefix)
                                && sub.procs.contains_key(proc_name)
                            {
                                override_count += 1;
                            }
                        }
                        if override_count > 0 {
                            let title = if override_count == 1 {
                                "1 override".to_owned()
                            } else {
                                format!("{override_count} overrides")
                            };
                            lenses.push(json!({
                                "range": {
                                    "start": { "line": line0, "character": col0 },
                                    "end": { "line": line0, "character": col0 + proc_name.len() as u32 }
                                },
                                "command": {
                                    "title": title,
                                    "command": "dmrun.peekImplementations",
                                    "arguments": [uri, line0, col0]
                                }
                            }));
                        }
                    }
                }
            }
        }

        Value::Array(lenses)
    }

    // -----------------------------------------------------------------------
    // 8. Document Links (`textDocument/documentLink`)
    // -----------------------------------------------------------------------

    pub fn document_links(
        &self,
        path: &Path,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(text) = self.read_text(path, overlays) else {
            return json!([]);
        };
        let file_dir = path.parent().unwrap_or(&self.env_dir);
        let mut links: Vec<Value> = Vec::new();
        let mut in_block_comment = false;

        for (line_idx, line) in text.lines().enumerate() {
            let line0 = line_idx as u32;

            // `#include "foo/bar.dm"`
            if let Some(inc_pos) = line.find("#include") {
                let after = &line[inc_pos + 8..];
                if let Some(q1) = after.find('"') {
                    let rest = &after[q1 + 1..];
                    if let Some(q2) = rest.find('"') {
                        let raw = &rest[..q2];
                        let rel = raw.replace('\\', "/");
                        if let Some(resolved) = self.resolve_asset_path(file_dir, &rel) {
                            if let Some(target_uri) = path_to_uri(&resolved) {
                                let start_b = inc_pos + 8 + q1 + 1;
                                let end_b = start_b + q2;
                                links.push(json!({
                                    "range": {
                                        "start": { "line": line0, "character": byte_to_utf16_col(line, start_b) },
                                        "end": { "line": line0, "character": byte_to_utf16_col(line, end_b) }
                                    },
                                    "target": target_uri,
                                    "tooltip": format!("Open {}", rel)
                                }));
                            }
                        }
                    }
                }
            }

            // Single-quoted resource paths: `'icons/obj/tools.dmi'`, `'sound/effects/pop.ogg'`, `'maps/box.dmm'`
            for (q_start, q_end, raw) in scan_single_quoted_resources(line, &mut in_block_comment) {
                let rel = raw.replace('\\', "/");
                if let Some(resolved) = self.resolve_asset_path(file_dir, &rel) {
                    if let Some(target_uri) = path_to_uri(&resolved) {
                        let is_dmi = rel.to_ascii_lowercase().ends_with(".dmi");
                        let tooltip = if is_dmi {
                            format!("Open {} in DMRun DMI Editor", rel)
                        } else {
                            format!("Open {}", rel)
                        };
                        links.push(json!({
                            "range": {
                                "start": { "line": line0, "character": byte_to_utf16_col(line, q_start) },
                                "end": { "line": line0, "character": byte_to_utf16_col(line, q_end) }
                            },
                            "target": target_uri,
                            "tooltip": tooltip
                        }));
                    }
                }
            }
        }

        Value::Array(links)
    }

    pub fn resolve_asset_path(&self, file_dir: &Path, raw_rel: &str) -> Option<PathBuf> {
        let rel = raw_rel.trim().replace('\\', "/");
        if rel.is_empty() {
            return None;
        }
        let candidates = [
            self.env_dir.join(&rel),
            file_dir.join(&rel),
        ];
        for cand in candidates {
            if cand.is_file() {
                return Some(normalize_path(&cand));
            }
        }
        None
    }

    // -----------------------------------------------------------------------
    // 9. DMI Icon Hover Previews, Completion & Validation Diagnostics
    // -----------------------------------------------------------------------

    /// Resolve a DM type's inherited `(dmi_path, icon_state)` if `icon` points to a local `.dmi`.
    pub fn resolve_type_icon_info(&self, ty: TypeRef<'_>) -> Option<(PathBuf, Option<String>)> {
        let mut icon_rel: Option<String> = None;
        let mut icon_state: Option<String> = None;

        for parent in ty.iter_parent_types() {
            if parent.is_root() {
                break;
            }
            if icon_rel.is_none() {
                if let Some(tv) = parent.get().vars.get("icon") {
                    if let Some(Constant::Resource(res)) = &tv.value.constant {
                        icon_rel = Some(res.as_str().to_owned());
                    }
                }
            }
            if icon_state.is_none() {
                if let Some(tv) = parent.get().vars.get("icon_state") {
                    if let Some(Constant::String(s)) = &tv.value.constant {
                        icon_state = Some(s.as_str().to_owned());
                    }
                }
            }
            if icon_rel.is_some() && icon_state.is_some() {
                break;
            }
        }

        let rel = icon_rel?;
        let path = self.resolve_asset_path(&self.env_dir, &rel)?;
        Some((path, icon_state))
    }

    /// Build a markdown snippet with an embedded crisp base64 PNG sprite preview for a DM type.
    pub fn format_type_icon_markdown(&self, ty: TypeRef<'_>) -> Option<String> {
        let (dmi_path, state_opt) = self.resolve_type_icon_info(ty)?;
        let preview = render_dmi_state_preview(&dmi_path, state_opt.as_deref(), 0, 0, None)
            .or_else(|_| render_dmi_state_preview(&dmi_path, None, 0, 0, None))
            .ok()?;
        let rel = dmi_path
            .strip_prefix(&self.env_dir)
            .unwrap_or(&dmi_path)
            .display();
        Some(format!(
            "![{state}]({uri})\n\n**Icon:** `{rel}` · state `\"{state}\"` · `{w}×{h}` · `{dirs}` dir(s), `{frames}` frame(s)",
            state = preview.state,
            uri = preview.data_uri,
            w = preview.width,
            h = preview.height,
            dirs = preview.dirs,
            frames = preview.frames,
        ))
    }

    /// Hover handler when the cursor is inside a `'file.dmi'` resource literal or `icon_state = "..."` string.
    pub fn hover_icon_literal(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<String> {
        let text = self.read_text(path, overlays)?;
        let line_str = text.lines().nth(line0 as usize)?;
        let byte_col = char_col_to_byte(line_str, col0 as usize);
        let file_dir = path.parent().unwrap_or(&self.env_dir);

        // Case 1: cursor inside `'something.dmi'`
        if let Some(rel) = quoted_literal_at(line_str, byte_col, b'\'') {
            if rel.to_ascii_lowercase().ends_with(".dmi") {
                if let Some(dmi_path) = self.resolve_asset_path(file_dir, &rel) {
                    if let Ok(meta) = cached_inspect_dmi(&dmi_path) {
                        let mut parts = Vec::new();
                        if let Ok(preview) =
                            render_dmi_state_preview(&dmi_path, None, 0, 0, None)
                        {
                            parts.push(format!("![{}]({})", preview.state, preview.data_uri));
                        }
                        parts.push(format!(
                            "**DMI Sprite Sheet:** `{rel}` (`{}×{}`, sheet `{}×{}`, **{}** state(s))",
                            meta.width,
                            meta.height,
                            meta.sheet_width,
                            meta.sheet_height,
                            meta.states.len()
                        ));
                        let sample: Vec<String> = meta
                            .states
                            .iter()
                            .take(12)
                            .map(|s| format!("`\"{}\"`", s.name))
                            .collect();
                        if !sample.is_empty() {
                            let more = if meta.states.len() > 12 {
                                format!(" (+{} more)", meta.states.len() - 12)
                            } else {
                                String::new()
                            };
                            parts.push(format!("**States:** {}{}", sample.join(", "), more));
                        }
                        return Some(parts.join("\n\n"));
                    }
                }
            }
        }

        // Case 2: cursor inside `icon_state = "foo"` (skip dynamic interpolated strings like "[base_state]_open")
        if let Some(state_name) = icon_state_string_at(line_str, byte_col) {
            if state_name.contains('[') {
                return None;
            }
            let (current_type, _) = self.enclosing_type_at(path, line0 + 1, &text);
            if !current_type.is_empty() {
                if let Some(ty) = self.tree.find(&current_type) {
                    if let Some((dmi_path, _)) = self.resolve_type_icon_info(ty) {
                        let rel = dmi_path
                            .strip_prefix(&self.env_dir)
                            .unwrap_or(&dmi_path)
                            .display();
                        if let Ok(preview) = render_dmi_state_preview(
                            &dmi_path,
                            Some(&state_name),
                            0,
                            0,
                            None,
                        ) {
                            let mut flags = Vec::new();
                            if preview.rewind {
                                flags.push("rewind");
                            }
                            if preview.movement {
                                flags.push("movement");
                            }
                            let flag_str = if flags.is_empty() {
                                String::new()
                            } else {
                                format!(" · {}", flags.join(", "))
                            };
                            return Some(format!(
                                "![{st}]({uri})\n\n**Icon State** `\"{st}\"` in `{rel}`\n\n`{w}×{h}` · `{dirs}` dir(s) · `{frames}` frame(s){flag_str}",
                                st = preview.state,
                                uri = preview.data_uri,
                                w = preview.width,
                                h = preview.height,
                                dirs = preview.dirs,
                                frames = preview.frames,
                            ));
                        } else if let Ok(meta) = cached_inspect_dmi(&dmi_path) {
                            let suggestions: Vec<String> = meta
                                .states
                                .iter()
                                .take(10)
                                .map(|s| format!("`\"{}\"`", s.name))
                                .collect();
                            return Some(format!(
                                "⚠️ **Unknown `icon_state` `\"{state_name}\"`** in `{rel}` ({} states available: {})",
                                meta.states.len(),
                                suggestions.join(", ")
                            ));
                        }
                    }
                }
            }
        }

        None
    }

    /// Context-aware completion inside `icon_state = "|"` and `icon = '|'`.
    pub fn complete_icon_or_state(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<Value> {
        let text = self.read_text(path, overlays)?;
        let line_str = text.lines().nth(line0 as usize)?;
        let byte_col = char_col_to_byte(line_str, col0 as usize);
        let before = &line_str[..byte_col];

        // Check `icon_state = "prefix|` or `icon_state == "prefix|`
        if let Some(q_pos) = before.rfind('"') {
            let pre_quote = before[..q_pos].trim_end();
            if pre_quote.ends_with('=')
                && pre_quote
                    .trim_end_matches('=')
                    .trim_end()
                    .ends_with("icon_state")
            {
                let prefix = &before[q_pos + 1..];
                let prefix_lc = prefix.to_ascii_lowercase();
                let (current_type, _) = self.enclosing_type_at(path, line0 + 1, &text);
                if let Some(ty) = (!current_type.is_empty())
                    .then(|| self.tree.find(&current_type))
                    .flatten()
                {
                    if let Some((dmi_path, _)) = self.resolve_type_icon_info(ty) {
                        if let Ok(meta) = cached_inspect_dmi(&dmi_path) {
                            let mut items = Vec::new();
                            for st in &meta.states {
                                if matches_prefix(&st.name, &prefix_lc) {
                                    items.push(json!({
                                        "label": st.name,
                                        "kind": 12, // Value
                                        "detail": format!(
                                            "{}×{} · {} dir(s), {} frame(s)",
                                            meta.width, meta.height, st.dirs, st.frames
                                        ),
                                        "documentation": format!(
                                            "Icon state from `{}`",
                                            dmi_path.strip_prefix(&self.env_dir).unwrap_or(&dmi_path).display()
                                        )
                                    }));
                                }
                            }
                            return Some(Value::Array(items));
                        }
                    }
                }
            }
        }

        // Check `icon = 'prefix|`
        if let Some(q_pos) = before.rfind('\'') {
            let pre_quote = before[..q_pos].trim_end();
            let quotes_before = before[..q_pos].bytes().filter(|&b| b == b'\'').count();
            if quotes_before % 2 == 0
                && (pre_quote.ends_with('=') || pre_quote.ends_with('(') || pre_quote.ends_with(','))
            {
                let prefix = &before[q_pos + 1..];
                let query = if prefix.is_empty() { None } else { Some(prefix) };
                let files = list_dmi_files(&self.env_dir, query, 100);
                let items: Vec<Value> = files
                    .into_iter()
                    .map(|f| {
                        json!({
                            "label": f.path,
                            "kind": 17, // File
                            "detail": format!("DMI sprite sheet ({} B)", f.size)
                        })
                    })
                    .collect();
                return Some(Value::Array(items));
            }
        }

        None
    }

    /// Validate `icon_state = "..."` declarations on user types against their resolved `.dmi` files.
    pub fn dmi_diagnostics_map(&self) -> BTreeMap<PathBuf, Vec<Value>> {
        let mut out: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
        for ty in self.tree.iter_types() {
            if ty.is_root() {
                continue;
            }
            let Some(tv) = ty.vars.get("icon_state") else {
                continue;
            };
            if tv.value.location.is_builtins() {
                continue;
            }
            let Some(Constant::String(state_lit)) = &tv.value.constant else {
                continue;
            };
            let state_name = state_lit.as_str();
            if state_name.is_empty() {
                continue;
            }
            let Some((dmi_path, _)) = self.resolve_type_icon_info(ty) else {
                continue;
            };
            let Ok(meta) = cached_inspect_dmi(&dmi_path) else {
                continue;
            };
            if !meta.states.iter().any(|s| s.name == state_name) {
                if let Some(file_path) = self.location_path(tv.value.location) {
                    let line0 = tv.value.location.line.saturating_sub(1);
                    let col0 = tv.value.location.column.saturating_sub(1) as u32;
                    let rel_dmi = dmi_path
                        .strip_prefix(&self.env_dir)
                        .unwrap_or(&dmi_path)
                        .display();
                    out.entry(file_path.clone()).or_default().push(json!({
                        "range": {
                            "start": { "line": line0, "character": col0 },
                            "end": { "line": line0, "character": col0 + 10 }
                        },
                        "severity": 2, // Warning
                        "source": "dmrun-dmi",
                        "code": "unknown-icon-state",
                        "message": format!(
                            "icon_state \"{state_name}\" not found in '{rel_dmi}' ({} states available)",
                            meta.states.len()
                        )
                    }));
                }
            }
        }
        out
    }

    // -----------------------------------------------------------------------
    // 10. Object Tree Sidebar RPC (`dmrun/objectTree`, `dmrun/typeAtPosition`)
    // -----------------------------------------------------------------------

    /// Query children of a DM Object Tree node for VS Code's Object Tree sidebar.
    pub fn object_tree_children(
        &self,
        parent_path: &str,
        include_builtins: bool,
        include_inherited: bool,
        filter: Option<&str>,
    ) -> Value {
        let filter_lc = filter
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        // Special virtual groups under root:
        if parent_path == "__globals_procs__" {
            return self.object_tree_members_for(
                self.tree.root(),
                true,
                false,
                include_builtins,
                false,
                filter_lc.as_deref(),
            );
        }
        if parent_path == "__globals_vars__" {
            return self.object_tree_members_for(
                self.tree.root(),
                false,
                true,
                include_builtins,
                false,
                filter_lc.as_deref(),
            );
        }
        if parent_path == "__macros__" {
            let mut items: Vec<Value> = self
                .macros
                .values()
                .filter(|m| include_builtins || !m.is_builtin)
                .filter(|m| {
                    filter_lc
                        .as_deref()
                        .is_none_or(|f| m.name.to_ascii_lowercase().contains(f))
                })
                .map(|m| {
                    let loc = (!m.is_builtin)
                        .then(|| self.to_lsp_location(m.location, m.name.len()))
                        .flatten();
                    json!({
                        "kind": "macro",
                        "id": format!("macro:{}", m.name),
                        "label": m.name,
                        "detail": m.signature,
                        "isBuiltin": m.is_builtin,
                        "hasChildren": false,
                        "location": loc,
                    })
                })
                .collect();
            items.sort_by(|a, b| {
                a["label"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["label"].as_str().unwrap_or(""))
            });
            items.truncate(500);
            return Value::Array(items);
        }

        // If filter is active at root level, do a flat search across all types!
        if parent_path.is_empty() {
            if let Some(ref f) = filter_lc {
                let mut matches = Vec::new();
                for ty in self.tree.iter_types() {
                    if ty.is_root() {
                        continue;
                    }
                    if !include_builtins && ty.location.is_builtins() && !self.has_user_descendants(ty) {
                        continue;
                    }
                    if ty.path.to_ascii_lowercase().contains(f) {
                        matches.push(self.type_tree_node(ty, include_builtins));
                        if matches.len() >= 250 {
                            break;
                        }
                    }
                }
                return Value::Array(matches);
            }
        }

        let Some(base_ty) = (if parent_path.is_empty() {
            Some(self.tree.root())
        } else {
            self.tree.find(parent_path)
        }) else {
            return json!([]);
        };

        let mut nodes: Vec<Value> = Vec::new();

        // At root, include virtual groups for Globals & Macros first.
        if base_ty.is_root() {
            let user_global_procs = base_ty
                .procs
                .values()
                .filter(|p| include_builtins || p.value.iter().any(|v| !v.location.is_builtins()))
                .count();
            let user_global_vars = base_ty
                .vars
                .values()
                .filter(|v| {
                    include_builtins
                        || !v.value.location.is_builtins()
                        || v.declaration.as_ref().is_some_and(|d| !d.location.is_builtins())
                })
                .count();
            let user_macros = self
                .macros
                .values()
                .filter(|m| include_builtins || !m.is_builtin)
                .count();

            if user_global_procs > 0 {
                nodes.push(json!({
                    "kind": "group",
                    "id": "__globals_procs__",
                    "path": "__globals_procs__",
                    "label": "Global Procs",
                    "detail": format!("{user_global_procs}"),
                    "hasChildren": true,
                }));
            }
            if user_global_vars > 0 {
                nodes.push(json!({
                    "kind": "group",
                    "id": "__globals_vars__",
                    "path": "__globals_vars__",
                    "label": "Global Vars",
                    "detail": format!("{user_global_vars}"),
                    "hasChildren": true,
                }));
            }
            if user_macros > 0 {
                nodes.push(json!({
                    "kind": "group",
                    "id": "__macros__",
                    "path": "__macros__",
                    "label": "Macros (#define)",
                    "detail": format!("{user_macros}"),
                    "hasChildren": true,
                }));
            }
        }

        // Direct child subtypes
        let mut child_types: Vec<TypeRef<'_>> = base_ty
            .children()
            .filter(|c| include_builtins || !c.location.is_builtins() || self.has_user_descendants(*c))
            .collect();
        child_types.sort_by(|a, b| a.name().cmp(b.name()));
        for child in child_types {
            nodes.push(self.type_tree_node(child, include_builtins));
        }

        // For non-root types, also list vars & procs directly under the type!
        if !base_ty.is_root() {
            if let Value::Array(vars) = self.object_tree_members_for(
                base_ty,
                false,
                true,
                include_builtins,
                include_inherited,
                None,
            ) {
                nodes.extend(vars);
            }
            if let Value::Array(procs) = self.object_tree_members_for(
                base_ty,
                true,
                false,
                include_builtins,
                include_inherited,
                None,
            ) {
                nodes.extend(procs);
            }
        }

        Value::Array(nodes)
    }

    fn has_user_descendants(&self, ty: TypeRef<'_>) -> bool {
        if !ty.location.is_builtins() {
            return true;
        }
        if ty.vars.values().any(|v| !v.value.location.is_builtins())
            || ty
                .procs
                .values()
                .any(|p| p.value.iter().any(|v| !v.location.is_builtins()))
        {
            return true;
        }
        let prefix = format!("{}/", ty.path);
        self.tree
            .iter_types()
            .any(|sub| sub.path.starts_with(&prefix) && !sub.location.is_builtins())
    }

    fn type_tree_node(&self, ty: TypeRef<'_>, include_builtins: bool) -> Value {
        let child_count = ty
            .children()
            .filter(|c| include_builtins || !c.location.is_builtins() || self.has_user_descendants(*c))
            .count();
        let var_count = ty
            .vars
            .values()
            .filter(|v| include_builtins || !v.value.location.is_builtins())
            .count();
        let proc_count = ty
            .procs
            .values()
            .filter(|p| include_builtins || p.value.iter().any(|v| !v.location.is_builtins()))
            .count();
        let has_children = child_count > 0 || var_count > 0 || proc_count > 0;
        let loc = (!ty.location.is_builtins())
            .then(|| self.to_lsp_location(ty.location, ty.name().len()))
            .flatten();

        let icon_info = self.resolve_type_icon_info(ty).map(|(p, st)| {
            json!({
                "path": p.display().to_string(),
                "state": st
            })
        });

        let mut detail_parts = Vec::new();
        if child_count > 0 {
            detail_parts.push(format!("{child_count}T"));
        }
        if var_count > 0 {
            detail_parts.push(format!("{var_count}V"));
        }
        if proc_count > 0 {
            detail_parts.push(format!("{proc_count}P"));
        }

        json!({
            "kind": "type",
            "id": format!("type:{}", ty.path),
            "path": ty.path,
            "label": ty.name(),
            "detail": detail_parts.join(" · "),
            "isBuiltin": ty.location.is_builtins(),
            "hasChildren": has_children,
            "location": loc,
            "iconInfo": icon_info,
        })
    }

    fn object_tree_members_for(
        &self,
        ty: TypeRef<'_>,
        want_procs: bool,
        want_vars: bool,
        include_builtins: bool,
        include_inherited: bool,
        filter_lc: Option<&str>,
    ) -> Value {
        let mut nodes: Vec<Value> = Vec::new();
        let mut seen_vars: HashSet<String> = HashSet::new();
        let mut seen_procs: HashSet<String> = HashSet::new();

        let chain: Vec<TypeRef<'_>> = if include_inherited && !ty.is_root() {
            ty.iter_parent_types().filter(|t| !t.is_root()).collect()
        } else {
            vec![ty]
        };

        if want_vars {
            for owner in &chain {
                let is_inherited = owner.path != ty.path;
                let mut var_names: Vec<&String> = owner.vars.keys().collect();
                var_names.sort();
                for name in var_names {
                    if !seen_vars.insert(name.clone()) {
                        continue;
                    }
                    if filter_lc.is_some_and(|f| !name.to_ascii_lowercase().contains(f)) {
                        continue;
                    }
                    let tv = &owner.vars[name];
                    let loc = tv
                        .declaration
                        .as_ref()
                        .map(|d| d.location)
                        .unwrap_or(tv.value.location);
                    let is_builtin = loc.is_builtins();
                    if !include_builtins && is_builtin {
                        continue;
                    }
                    let lsp_loc = (!is_builtin)
                        .then(|| self.to_lsp_location(loc, name.len()))
                        .flatten();
                    let mut detail = format_var_detail(name, tv);
                    if is_inherited {
                        detail = format!("{detail} (from {})", owner.path);
                    }
                    nodes.push(json!({
                        "kind": "var",
                        "id": format!("var:{}:{}", ty.path, name),
                        "path": format!("{}/var/{}", ty.path, name),
                        "label": name,
                        "detail": detail,
                        "isBuiltin": is_builtin,
                        "isInherited": is_inherited,
                        "isOverride": tv.declaration.is_none(),
                        "hasChildren": false,
                        "location": lsp_loc,
                    }));
                }
            }
        }

        if want_procs {
            for owner in &chain {
                let is_inherited = owner.path != ty.path;
                let mut proc_names: Vec<&String> = owner.procs.keys().collect();
                proc_names.sort();
                for name in proc_names {
                    if !seen_procs.insert(name.clone()) {
                        continue;
                    }
                    if filter_lc.is_some_and(|f| !name.to_ascii_lowercase().contains(f)) {
                        continue;
                    }
                    let tp = &owner.procs[name];
                    let Some(pv) = tp.value.last() else {
                        continue;
                    };
                    let is_builtin = pv.location.is_builtins();
                    if !include_builtins && is_builtin {
                        continue;
                    }
                    let is_verb = tp
                        .declaration
                        .as_ref()
                        .is_some_and(|d| d.kind == ProcDeclKind::Verb);
                    let is_override = tp.declaration.is_none();
                    let lsp_loc = (!is_builtin)
                        .then(|| self.to_lsp_location(pv.location, name.len()))
                        .flatten();
                    let params: Vec<String> = pv
                        .parameters
                        .iter()
                        .map(|p| crate::workspace::format_parameter(p))
                        .collect();
                    let mut detail = format!("({})", params.join(", "));
                    if is_override {
                        detail.push_str(" [override]");
                    }
                    if is_inherited {
                        detail.push_str(&format!(" (from {})", owner.path));
                    }
                    nodes.push(json!({
                        "kind": if is_verb { "verb" } else { "proc" },
                        "id": format!("proc:{}:{}", ty.path, name),
                        "path": format!("{}/{}/{}", ty.path, if is_verb { "verb" } else { "proc" }, name),
                        "label": name,
                        "detail": detail,
                        "isBuiltin": is_builtin,
                        "isInherited": is_inherited,
                        "isOverride": is_override,
                        "hasChildren": false,
                        "location": lsp_loc,
                    }));
                }
            }
        }

        Value::Array(nodes)
    }

    pub fn type_at_position(
        &self,
        path: &Path,
        line0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let Some(text) = self.read_text(path, overlays) else {
            return Value::Null;
        };
        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);
        if current_type.is_empty() && enclosing_proc.is_none() {
            return Value::Null;
        }
        let ancestors: Vec<String> = self
            .tree
            .find(&current_type)
            .map(|ty| {
                let mut chain: Vec<String> = ty
                    .iter_parent_types()
                    .filter(|t| !t.is_root())
                    .map(|t| t.path.clone())
                    .collect();
                chain.reverse();
                chain
            })
            .unwrap_or_default();
        json!({
            "typePath": current_type,
            "procName": enclosing_proc.map(|p| p.proc_name.clone()),
            "ancestors": ancestors,
        })
    }

    // -----------------------------------------------------------------------
    // 11. DMRun Rust Engine Source Peek (Hover & F12 for DM Built-ins)
    // -----------------------------------------------------------------------

    /// Resolve the DMRun Rust engine source implementation for the built-in DM proc,
    /// type method, built-in var, built-in type, or `rust_g` function at `(path, line0, col0)`.
    pub fn engine_source_hit_at(
        &self,
        engine: &EngineSourceIndex,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<EngineSourceHit> {
        let text = self.read_text(path, overlays)?;
        let line_str = text.lines().nth(line0 as usize)?;
        let byte_col = char_col_to_byte(line_str, col0 as usize);

        // 1. Check `"rustg_func_name"` string literal (e.g. `call_ext("rust_g", "http_request_fire", ...)`).
        if let Some(lit) = quoted_literal_at(line_str, byte_col, b'"') {
            if let Some(hit) = engine.lookup_rustg(&lit) {
                return Some(hit);
            }
        }

        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);
        let ctx = analyze_cursor(line_str, col0 as usize)?;

        match ctx {
            CursorTarget::Path { prefix, full } => {
                for candidate in [&prefix, &full] {
                    let norm = normalize_dm_path(candidate, &current_type);
                    if let Some((owner, marker, name)) = split_member_path(&norm) {
                        if marker == "proc" || marker == "verb" {
                            if let Some(hit) = engine.lookup_proc(owner, name) {
                                return Some(hit);
                            }
                        } else if marker == "var" {
                            if let Some(hit) = engine.lookup_var(name) {
                                return Some(hit);
                            }
                        }
                    }
                    if let Some(ty) = self.tree.find(&norm) {
                        if ty.location.is_builtins() {
                            if let Some(hit) = engine.lookup_type(&ty.path) {
                                return Some(hit);
                            }
                        }
                    }
                }
                None
            }
            CursorTarget::Member { receiver, member } => {
                if let Some(recv_ty) = self.resolve_receiver_type(&receiver, &current_type, enclosing_proc) {
                    if let Some(proc_ref) = recv_ty.get_proc(&member) {
                        if proc_ref.is_builtin() {
                            if let Some(hit) = engine.lookup_proc(&proc_ref.ty().path, &member) {
                                return Some(hit);
                            }
                        }
                    } else if recv_ty.get_var_declaration(&member).is_some_and(|d| d.location.is_builtins()) {
                        if let Some(hit) = engine.lookup_var(&member) {
                            return Some(hit);
                        }
                    }
                    if let Some(hit) = engine.lookup_proc(&recv_ty.path, &member) {
                        return Some(hit);
                    }
                }
                None
            }
            CursorTarget::Ident(ident) => {
                // Skip user macros & local vars so we never hijack user symbols.
                if self.macros.get(&ident).is_some_and(|m| !m.is_builtin) {
                    return None;
                }
                if enclosing_proc.is_some_and(|pr| pr.locals.iter().any(|l| l.name == ident)) {
                    return None;
                }
                // Enclosing type built-in proc or var
                if !current_type.is_empty() {
                    if let Some(ty) = self.tree.find(&current_type) {
                        if let Some(proc_ref) = ty.get_proc(&ident) {
                            if proc_ref.is_builtin() {
                                if let Some(hit) = engine.lookup_proc(&proc_ref.ty().path, &ident) {
                                    return Some(hit);
                                }
                            } else {
                                return None;
                            }
                        }
                        if let Some(decl) = ty.get_var_declaration(&ident) {
                            if decl.location.is_builtins() {
                                if let Some(hit) = engine.lookup_var(&ident) {
                                    return Some(hit);
                                }
                            } else {
                                return None;
                            }
                        }
                    }
                }
                // Global built-in proc (or DMRun extension native like `dmrun_*`)
                if let Some(proc_ref) = self.tree.root().get_proc(&ident) {
                    if proc_ref.is_builtin() {
                        if let Some(hit) = engine.lookup_proc("", &ident) {
                            return Some(hit);
                        }
                    } else {
                        return None;
                    }
                } else if let Some(hit) = engine.lookup_proc("", &ident) {
                    return Some(hit);
                }
                // Built-in top-level type name (e.g. `world`, `mob`, `icon`)
                let as_abs = format!("/{ident}");
                if let Some(ty) = self.tree.find(&as_abs) {
                    if ty.location.is_builtins() {
                        if let Some(hit) = engine.lookup_type(&ty.path) {
                            return Some(hit);
                        }
                    }
                }
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Text Scanning Helpers
// ---------------------------------------------------------------------------

/// Return non-comment, non-string byte spans within `line`, updating `in_block_comment`.
fn scan_code_spans(line: &str, in_block_comment: &mut bool) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0usize;
    let mut span_start: Option<usize> = if *in_block_comment { None } else { Some(0) };

    while i < len {
        if *in_block_comment {
            if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block_comment = false;
                i += 2;
                span_start = Some(i);
            } else {
                i += 1;
            }
            continue;
        }

        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            if let Some(s) = span_start.take() {
                if s < i {
                    spans.push((s, i));
                }
            }
            break;
        }

        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            if let Some(s) = span_start.take() {
                if s < i {
                    spans.push((s, i));
                }
            }
            *in_block_comment = true;
            i += 2;
            continue;
        }

        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            if let Some(s) = span_start.take() {
                if s < i {
                    spans.push((s, i));
                }
            }
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                // DM string interpolation: `"hello [var_name]"` contains live code inside `[...]`.
                if quote == b'"' && bytes[i] == b'[' {
                    let interp_start = i + 1;
                    let mut depth = 1usize;
                    i += 1;
                    while i < len && depth > 0 {
                        if bytes[i] == b'\\' {
                            i += 2;
                            continue;
                        }
                        if bytes[i] == b'[' {
                            depth += 1;
                        } else if bytes[i] == b']' {
                            depth -= 1;
                            if depth == 0 {
                                if interp_start < i {
                                    spans.push((interp_start, i));
                                }
                                i += 1;
                                break;
                            }
                        }
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            span_start = Some(i);
            continue;
        }

        i += 1;
    }

    if let Some(s) = span_start {
        if s < len {
            spans.push((s, len));
        }
    }
    spans
}

fn scan_single_quoted_resources(
    line: &str,
    in_block_comment: &mut bool,
) -> Vec<(usize, usize, String)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < len {
        if *in_block_comment {
            if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block_comment = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'\'' {
            let start = i + 1;
            i += 1;
            while i < len && bytes[i] != b'\'' {
                i += 1;
            }
            if i < len && i > start {
                out.push((start, i, line[start..i].to_owned()));
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    out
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

fn byte_to_utf16_col(line: &str, byte_idx: usize) -> u32 {
    line[..byte_idx.min(line.len())]
        .chars()
        .map(|c| c.len_utf16() as u32)
        .sum()
}

fn ident_span_at(line: &str, col: usize) -> Option<(String, u32, u32)> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut pos = char_col_to_byte(line, col).min(bytes.len());
    if pos == bytes.len() || !is_ident_byte(bytes[pos]) {
        if pos > 0 && is_ident_byte(bytes[pos - 1]) {
            pos -= 1;
        } else {
            return None;
        }
    }
    let mut start = pos;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos + 1;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    Some((
        line[start..end].to_owned(),
        byte_to_utf16_col(line, start),
        byte_to_utf16_col(line, end),
    ))
}

/// Parse backwards from `(line, col)` to find the active call expression and comma index.
fn parse_call_site(line: &str, col: usize) -> Option<(String, usize)> {
    let pos = char_col_to_byte(line, col).min(line.len());
    let bytes = line.as_bytes();
    let mut depth = 0i32;
    let mut commas = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut i = pos;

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
            b')' | b']' => depth += 1,
            b'[' => depth -= 1,
            b',' if depth == 0 => commas += 1,
            b'(' => {
                if depth == 0 {
                    // Found the enclosing open paren at `i`. Extract callee immediately before `i`.
                    let mut end = i;
                    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                        end -= 1;
                    }
                    if end == 0 {
                        return None;
                    }
                    // Check `..(`
                    if end >= 2 && &line[end - 2..end] == ".." {
                        return Some(("..".to_owned(), commas));
                    }
                    let mut start = end;
                    while start > 0 {
                        let c = bytes[start - 1];
                        if is_ident_byte(c) || matches!(c, b'.' | b':' | b'/' | b'?') {
                            start -= 1;
                        } else {
                            break;
                        }
                    }
                    let callee = line[start..end].trim();
                    if callee.is_empty() {
                        return None;
                    }
                    return Some((callee.to_owned(), commas));
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn split_call_receiver(callee: &str) -> Option<(&str, &str)> {
    let idx = callee.rfind(|c| c == '.' || c == ':')?;
    let member = &callee[idx + 1..];
    if member.is_empty() {
        return None;
    }
    let recv = callee[..idx].trim_end_matches('?').trim();
    if recv.is_empty() {
        return None;
    }
    Some((recv, member))
}

fn extract_macro_params(signature: &str) -> Vec<String> {
    let Some(open) = signature.find('(') else {
        return Vec::new();
    };
    let Some(close) = signature[open + 1..].find(')') else {
        return Vec::new();
    };
    signature[open + 1..open + 1 + close]
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn quoted_literal_at(line: &str, byte_col: usize, quote: u8) -> Option<String> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == quote {
            let start = i + 1;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    break;
                }
                i += 1;
            }
            if i < bytes.len() && byte_col >= start.saturating_sub(1) && byte_col <= i {
                return Some(line[start..i].to_owned());
            }
        }
        i += 1;
    }
    None
}

fn icon_state_string_at(line: &str, byte_col: usize) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.contains("icon_state") {
        return None;
    }
    let val = quoted_literal_at(line, byte_col, b'"')?;
    // Ensure `icon_state` appears before the quoted literal on this line.
    let eq_pos = line.find("icon_state")?;
    if byte_col > eq_pos {
        Some(val)
    } else {
        None
    }
}

fn strip_dm_var_and_modifiers(raw: &str) -> (&str, bool, bool) {
    let mut s = raw;
    let mut is_var_decl = false;
    let mut is_static = false;
    if let Some(rest) = s.strip_prefix("var/") {
        s = rest;
        is_var_decl = true;
    } else if let Some(idx) = s.find("/var/") {
        s = &s[idx + 5..];
        is_var_decl = true;
    }
    loop {
        if let Some(rest) = s.strip_prefix("static/") {
            s = rest;
            is_static = true;
        } else if let Some(rest) = s.strip_prefix("global/") {
            s = rest;
            is_static = true;
        } else if let Some(rest) = s
            .strip_prefix("const/")
            .or_else(|| s.strip_prefix("tmp/"))
            .or_else(|| s.strip_prefix("final/"))
            .or_else(|| s.strip_prefix("protected/"))
            .or_else(|| s.strip_prefix("private/"))
        {
            s = rest;
        } else {
            break;
        }
    }
    (s, is_var_decl, is_static)
}

fn is_builtin_dm_type_path(path: &str) -> bool {
    matches!(
        path,
        "/datum"
            | "/atom"
            | "/atom/movable"
            | "/area"
            | "/turf"
            | "/obj"
            | "/mob"
            | "/world"
            | "/client"
            | "/list"
            | "/icon"
            | "/image"
            | "/sound"
            | "/matrix"
            | "/regex"
            | "/savefile"
            | "/database"
            | "/exception"
            | "/mutable_appearance"
            | "/particles"
            | "/generator"
    )
}

fn is_builtin_dm_constructor(ident: &str) -> bool {
    matches!(
        ident,
        "list"
            | "newlist"
            | "alist"
            | "icon"
            | "image"
            | "sound"
            | "matrix"
            | "regex"
            | "filter"
            | "file"
            | "savefile"
            | "database"
            | "mutable_appearance"
            | "particles"
            | "generator"
    )
}

#[cfg(test)]
mod semantic_token_tests {
    use super::*;
    use std::fs;

    #[test]
    fn semantic_tokens_skip_warn_error_messages_and_defined_operator() {
        let dir = std::env::temp_dir().join(format!(
            "dmrun-lsp-semtok-pp-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let dme = dir.join("test.dme");
        let source = concat!(
            "#define OPENDREAM 1\n",
            "#if defined(OPENDREAM)\n",
            "    #warn Remember to build TGUI.cmd with OPENDREAM \\\n",
            "        and do run tgui-build.cmd in bin directory.\n",
            "    #error OPENDREAM error in build.cmd\n",
            "#endif // defined(OPENDREAM)\n",
            "/world/proc/demo()\n",
            "    var/x = OPENDREAM\n",
        );
        fs::write(&dme, source).unwrap();

        let index = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let res = index.semantic_tokens_full(&dme, &HashMap::new());
        let data: Vec<u32> = res["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as u32)
            .collect();

        // Decode delta-encoded LSP semantic tokens into (line, col, len, token_type).
        let mut decoded = Vec::new();
        let (mut line, mut col) = (0u32, 0u32);
        for chunk in data.chunks_exact(5) {
            line += chunk[0];
            col = if chunk[0] == 0 { col + chunk[1] } else { chunk[1] };
            decoded.push((line, col, chunk[2], chunk[3]));
        }

        // Lines 2, 3 (#warn + continuation), 4 (#error), and 5 (#endif) must emit ZERO tokens.
        for &(tok_line, tok_col, tok_len, tok_type) in &decoded {
            assert!(
                !(2..=5).contains(&tok_line),
                "unexpected semantic token on preprocessor line {tok_line} col {tok_col} len {tok_len} type {tok_type}"
            );
        }

        // Line 1 (`#if defined(OPENDREAM)`): must highlight OPENDREAM as TOK_MACRO, never `defined` as TOK_METHOD.
        let line1_tokens: Vec<_> = decoded.iter().copied().filter(|t| t.0 == 1).collect();
        assert_eq!(line1_tokens.len(), 1, "expected only OPENDREAM on line 1: {line1_tokens:?}");
        assert_eq!(line1_tokens[0].3, TOK_MACRO);

        // Line 7 (`    var/x = OPENDREAM`): normal DM code still emits semantic tokens.
        assert!(
            decoded.iter().any(|t| t.0 == 7 && t.3 == TOK_MACRO),
            "expected OPENDREAM macro token in normal DM code: {decoded:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn semantic_tokens_cover_typed_params_var_modifiers_macros_and_globals() {
        let dir = std::env::temp_dir().join(format!(
            "dmrun-lsp-semtok-full-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let dme = dir.join("test.dme");
        let source = concat!(
            "#define COMSIG_ATOM_ENTERED \"entered\"\n",
            "#define PROC_REF(X) .proc/X\n",
            "#define SIGNAL_HANDLER\n",
            "var/global/SSobj = null\n",
            "/datum/element/connect_loc\n",
            "/obj/structure/table_frame\n",
            "/obj/structure/table/optable/abductor/proc/Initialize(mapload, obj/structure/table_frame/frame_used)\n",
            "    var/static/list/loc_connections = list(\n",
            "        COMSIG_ATOM_ENTERED = PROC_REF(on_entered),\n",
            "    )\n",
            "    AddElement(/datum/element/connect_loc, loc_connections)\n",
            "/obj/structure/table/optable/abductor/proc/on_entered(datum/source, atom/movable/AM)\n",
            "    SIGNAL_HANDLER\n",
            "    var/x = SSobj\n",
        );
        fs::write(&dme, source).unwrap();

        let index = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let res = index.semantic_tokens_full(&dme, &HashMap::new());
        let data: Vec<u32> = res["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as u32)
            .collect();

        let lines: Vec<&str> = source.lines().collect();
        let mut decoded: Vec<(u32, String, u32, u32)> = Vec::new();
        let (mut line, mut col) = (0u32, 0u32);
        for chunk in data.chunks_exact(5) {
            line += chunk[0];
            col = if chunk[0] == 0 { col + chunk[1] } else { chunk[1] };
            let text = &lines[line as usize][col as usize..(col + chunk[2]) as usize];
            decoded.push((line, text.to_owned(), chunk[3], chunk[4]));
        }

        let find_tok = |l: u32, name: &str| {
            decoded
                .iter()
                .find(|(tl, tn, _, _)| *tl == l && tn == name)
                .map(|(_, _, tt, mods)| (*tt, *mods))
        };

        // Line 6: typed parameter `obj/structure/table_frame/frame_used` + `mapload`
        assert_eq!(find_tok(6, "obj"), Some((TOK_TYPE, 0)), "decoded: {decoded:?}");
        assert_eq!(find_tok(6, "table_frame"), Some((TOK_TYPE, 0)));
        assert_eq!(find_tok(6, "frame_used"), Some((TOK_PARAMETER, 0)));
        assert_eq!(find_tok(6, "mapload"), Some((TOK_PARAMETER, 0)));

        // Line 7: `var/static/list/loc_connections = list(`
        assert_eq!(find_tok(7, "list"), Some((TOK_TYPE, 0)));
        assert_eq!(
            find_tok(7, "loc_connections"),
            Some((TOK_VARIABLE, MOD_DECLARATION | MOD_STATIC))
        );
        // Second `list` on line 7 is constructor call `list(`
        let list_calls: Vec<_> = decoded
            .iter()
            .filter(|(tl, tn, _, _)| *tl == 7 && tn == "list")
            .collect();
        assert_eq!(list_calls.len(), 2, "expected type list + call list(): {list_calls:?}");
        assert_eq!(list_calls[1].2, TOK_FUNCTION);
        assert_eq!(list_calls[1].3, MOD_DEFAULT_LIB);

        // Line 8: object-like macro `COMSIG_ATOM_ENTERED` + function-like macro `PROC_REF`
        assert_eq!(find_tok(8, "COMSIG_ATOM_ENTERED"), Some((TOK_MACRO, MOD_READONLY)));
        assert_eq!(find_tok(8, "PROC_REF"), Some((TOK_MACRO, 0)));

        // Line 11: `datum/source`, `atom/movable/AM`
        assert_eq!(find_tok(11, "datum"), Some((TOK_TYPE, 0)));
        assert_eq!(find_tok(11, "source"), Some((TOK_PARAMETER, 0)));
        assert_eq!(find_tok(11, "atom"), Some((TOK_TYPE, 0)));
        assert_eq!(find_tok(11, "movable"), Some((TOK_TYPE, 0)));
        assert_eq!(find_tok(11, "AM"), Some((TOK_PARAMETER, 0)));

        // Line 12 & 13: `SIGNAL_HANDLER` macro + `SSobj` global var
        assert_eq!(find_tok(12, "SIGNAL_HANDLER"), Some((TOK_MACRO, MOD_READONLY)));
        assert_eq!(find_tok(13, "SSobj"), Some((TOK_VARIABLE, MOD_STATIC)));

        let _ = fs::remove_dir_all(&dir);
    }
}
