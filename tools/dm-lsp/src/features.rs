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
    analyze_cursor, char_col_to_byte, cursor_on_parent_call, extract_component_named_arg,
    extract_proc_ref_target, format_proc_signature, format_var_detail, is_ident_byte,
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
pub(crate) enum ResolvedSymbol {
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
        is_proc: bool,
        /// Concrete type where the symbol was resolved (e.g. `"/datum/element/cleaning"`), or `""` for globals.
        owner_type: Option<String>,
        /// Highest ancestor declaring this member (inheritance family root), or `""` for globals.
        declaring_root: Option<String>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct ReferenceFilter {
    pub type_prefix: Option<String>,
    pub file_prefix: Option<String>,
    pub calls_only: bool,
    pub strict_for_rename: bool,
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
        let locs = self.find_symbol_occurrences(
            &sym,
            include_declaration,
            overlays,
            500,
            &ReferenceFilter::default(),
        );
        Value::Array(locs)
    }

    pub fn references_filtered(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        include_declaration: bool,
        filter: &ReferenceFilter,
        limit: usize,
        overlays: &HashMap<PathBuf, String>,
    ) -> (Option<Value>, Value) {
        let Some(sym) = self.resolve_symbol_at(path, line0, col0, overlays) else {
            return (None, json!([]));
        };
        let meta = match &sym {
            ResolvedSymbol::TypePath(tp) => json!({ "kind": "type", "name": tp }),
            ResolvedSymbol::Macro(m) => json!({ "kind": "macro", "name": m }),
            ResolvedSymbol::Local { name, .. } => json!({ "kind": "local", "name": name }),
            ResolvedSymbol::Member {
                name,
                is_proc,
                owner_type,
                declaring_root,
            } => json!({
                "kind": if *is_proc { "proc" } else { "var" },
                "name": name,
                "owner_type": owner_type,
                "declaring_root": declaring_root,
            }),
        };
        let locs = self.find_symbol_occurrences(&sym, include_declaration, overlays, limit, filter);
        (Some(meta), Value::Array(locs))
    }

    fn declaring_root_for_member(&self, ty: TypeRef<'_>, name: &str, is_proc: bool) -> String {
        if ty.is_root() {
            return String::new();
        }
        let mut root_path = ty.path.clone();
        for anc in ty.iter_parent_types() {
            if anc.is_root() {
                break;
            }
            let has_member = if is_proc {
                anc.procs.contains_key(name)
            } else {
                anc.vars.contains_key(name)
            };
            if has_member {
                root_path = anc.path.clone();
                let is_decl = if is_proc {
                    anc.procs.get(name).is_some_and(|p| p.declaration.is_some())
                } else {
                    anc.vars.get(name).is_some_and(|v| v.declaration.is_some())
                };
                if is_decl {
                    break;
                }
            }
        }
        root_path
    }

    fn member_symbol_on(&self, ty: TypeRef<'_>, name: &str, is_proc: bool) -> ResolvedSymbol {
        let owner = if ty.is_root() {
            String::new()
        } else {
            ty.path.clone()
        };
        let root = self.declaring_root_for_member(ty, name, is_proc);
        ResolvedSymbol::Member {
            name: name.to_owned(),
            is_proc,
            owner_type: Some(owner),
            declaring_root: Some(root),
        }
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
        let byte_col = char_col_to_byte(line_str, col0 as usize);

        // Handle `TYPE_PROC_REF(/type, proc)` / `PROC_REF(proc)` / `GLOBAL_PROC_REF(proc)`.
        if let Some((owner_type, proc_name)) =
            extract_proc_ref_target(line_str, byte_col, &current_type)
        {
            let ty = if owner_type.is_empty() {
                Some(self.tree.root())
            } else {
                self.tree.find(&owner_type)
            };
            if let Some(t) = ty {
                return Some(self.member_symbol_on(t, &proc_name, true));
            }
        }

        // Handle unary global scope operator `::proc_name` -> always resolves on root `/`.
        if (byte_col >= 2 && line_str[..byte_col].ends_with("::"))
            || {
                let mut id_s = byte_col.min(line_str.len());
                let b = line_str.as_bytes();
                while id_s > 0 && is_ident_byte(b[id_s - 1]) {
                    id_s -= 1;
                }
                id_s >= 2
                    && b[id_s - 1] == b':'
                    && b[id_s - 2] == b':'
                    && (id_s == 2 || !is_path_byte(b[id_s - 3]))
            }
        {
            if let Some((ident, _, _)) = ident_span_at(line_str, col0 as usize) {
                if !is_dm_keyword(&ident) {
                    let root = self.tree.root();
                    if root.get_proc(&ident).is_some() {
                        return Some(self.member_symbol_on(root, &ident, true));
                    }
                    if root.get_var_declaration(&ident).is_some() || root.get_value(&ident).is_some() {
                        return Some(self.member_symbol_on(root, &ident, false));
                    }
                }
            }
        }

        let ctx = analyze_cursor(line_str, col0 as usize)?;

        match ctx {
            CursorTarget::Path { prefix, full } => {
                for candidate in [&prefix, &full] {
                    let norm = normalize_dm_path(candidate, &current_type);
                    if let Some((owner, marker, name)) = split_member_path(&norm) {
                        let is_proc = marker != "var";
                        let ty = if owner.is_empty() {
                            Some(self.tree.root())
                        } else {
                            self.tree.find(owner)
                        };
                        if let Some(t) = ty {
                            return Some(self.member_symbol_on(t, name, is_proc));
                        }
                        return Some(ResolvedSymbol::Member {
                            name: name.to_owned(),
                            is_proc,
                            owner_type: Some(owner.to_owned()),
                            declaring_root: Some(owner.to_owned()),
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
                                return Some(self.member_symbol_on(t, name, true));
                            }
                            if t.get_var_declaration(name).is_some() || t.get_value(name).is_some() {
                                return Some(self.member_symbol_on(t, name, false));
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
                                return Some(self.member_symbol_on(ty, leaf, false));
                            }
                            if ty.get_proc(leaf).is_some() {
                                return Some(self.member_symbol_on(ty, leaf, true));
                            }
                        }
                    }
                }
                None
            }
            CursorTarget::Member { receiver, member } => {
                let prefer_proc =
                    crate::workspace::cursor_ident_followed_by_open_paren(line_str, col0 as usize);
                let recv_ty = self
                    .resolve_receiver_type(&receiver, &current_type, enclosing_proc)
                    .or_else(|| self.resolve_overlay_local_type(&text, line0 as usize, &receiver));
                if let Some(ty) = recv_ty {
                    if prefer_proc {
                        if ty.get_proc(&member).is_some() {
                            return Some(self.member_symbol_on(ty, &member, true));
                        }
                        if ty.get_var_declaration(&member).is_some() || ty.get_value(&member).is_some() {
                            return Some(self.member_symbol_on(ty, &member, false));
                        }
                    } else {
                        if ty.get_var_declaration(&member).is_some() || ty.get_value(&member).is_some() {
                            return Some(self.member_symbol_on(ty, &member, false));
                        }
                        if ty.get_proc(&member).is_some() {
                            return Some(self.member_symbol_on(ty, &member, true));
                        }
                    }
                }
                // Dotted macro calls like `who.AddComponent(...)`
                if self.macros.contains_key(&member) {
                    return Some(ResolvedSymbol::Macro(member));
                }
                Some(ResolvedSymbol::Member {
                    name: member,
                    is_proc: prefer_proc,
                    owner_type: None,
                    declaring_root: None,
                })
            }
            CursorTarget::Ident(ident) => {
                if is_dm_keyword(&ident) {
                    return None;
                }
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
                            return Some(self.member_symbol_on(ty, &ident, true));
                        }
                        if ty.get_var_declaration(&ident).is_some()
                            || ty.get_value(&ident).is_some()
                        {
                            return Some(self.member_symbol_on(ty, &ident, false));
                        }
                    }
                }
                if self.tree.root().get_proc(&ident).is_some() {
                    return Some(self.member_symbol_on(self.tree.root(), &ident, true));
                }
                if self.tree.root().get_var_declaration(&ident).is_some()
                    || self.tree.root().get_value(&ident).is_some()
                {
                    return Some(self.member_symbol_on(self.tree.root(), &ident, false));
                }
                let as_abs = format!("/{ident}");
                if self.tree.find(&as_abs).is_some() {
                    return Some(ResolvedSymbol::TypePath(as_abs));
                }
                Some(ResolvedSymbol::Member {
                    name: ident,
                    is_proc: false,
                    owner_type: None,
                    declaring_root: None,
                })
            }
        }
    }

    fn type_paths_compatible(candidate: &str, root: &str) -> bool {
        if root.is_empty() {
            return candidate.is_empty();
        }
        if candidate.is_empty() {
            return false;
        }
        candidate == root
            || candidate
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/'))
            || root
                .strip_prefix(candidate)
                .is_some_and(|rest| rest.starts_with('/'))
    }

    fn type_in_subtree(candidate: &str, prefix: &str) -> bool {
        if prefix.is_empty() || prefix == "/" {
            return true;
        }
        candidate == prefix
            || candidate
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    }

    fn find_symbol_occurrences(
        &self,
        sym: &ResolvedSymbol,
        include_declaration: bool,
        overlays: &HashMap<PathBuf, String>,
        limit: usize,
        filter: &ReferenceFilter,
    ) -> Vec<Value> {
        let mut results = Vec::new();
        let mut seen: HashSet<(PathBuf, u32, u32)> = HashSet::new();
        let file_prefix_lc = filter
            .file_prefix
            .as_deref()
            .map(|s| s.trim().replace('\\', "/").to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let type_prefix_norm = filter
            .type_prefix
            .as_deref()
            .map(|s| {
                let t = s.trim().trim_end_matches('/');
                if t.starts_with('/') {
                    t.to_owned()
                } else {
                    format!("/{t}")
                }
            })
            .filter(|s| s.len() > 1);

        let file_allowed = |file: &Path| -> bool {
            let Some(ref fp) = file_prefix_lc else {
                return true;
            };
            let rel = file
                .strip_prefix(&self.env_dir)
                .unwrap_or(file)
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            rel.starts_with(fp) || rel.contains(fp)
        };

        match sym {
            ResolvedSymbol::Local {
                file,
                start_line,
                end_line,
                name,
            } => {
                if !file_allowed(file) {
                    return results;
                }
                let Some(text) = self.read_text(file, overlays) else {
                    return results;
                };
                let Some(uri) = path_to_uri(file) else {
                    return results;
                };
                let mut scan_state = CodeScanState::default();
                for (line_idx, line) in text.lines().enumerate() {
                    let line0 = line_idx as u32;
                    let code_spans = scan_code_spans_stateful(line, &mut scan_state);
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
                let bare_path = target_path.trim_start_matches('/');
                let has_bare = bare_path.contains('/');
                for file in self.candidate_source_files(overlays) {
                    if results.len() >= limit {
                        break;
                    }
                    if !file_allowed(&file) {
                        continue;
                    }
                    let Some(text) = self.read_text(&file, overlays) else {
                        continue;
                    };
                    if !text.contains(bare_path) {
                        continue;
                    }
                    let Some(uri) = path_to_uri(&file) else {
                        continue;
                    };
                    let mut scan_state = CodeScanState::default();
                    for (line_idx, line) in text.lines().enumerate() {
                        let line0 = line_idx as u32;
                        let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                        if !line.contains(bare_path) {
                            continue;
                        }
                        for (span_start, span_end) in code_spans {
                            let slice = &line[span_start..span_end];
                            // 1. Standard `/type/path` (including `var/obj/...`, `var/list/obj/...`, `const/obj/...`).
                            let mut search_from = 0usize;
                            while let Some(rel) = slice[search_from..].find(target_path.as_str()) {
                                let abs_rel = search_from + rel;
                                let after = abs_rel + target_path.len();
                                let before_ok = abs_rel == 0
                                    || !is_path_byte(slice.as_bytes()[abs_rel - 1])
                                    || is_dm_var_modifier_prefix(&slice[..abs_rel]);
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
                            // 2. Bare typed parameter paths without leading `/` (e.g. `proc/foo(obj/machinery/bar/X)`).
                            if has_bare && results.len() < limit {
                                let mut bfrom = 0usize;
                                while let Some(rel) = slice[bfrom..].find(bare_path) {
                                    let abs_rel = bfrom + rel;
                                    let after = abs_rel + bare_path.len();
                                    let prev_b = abs_rel.checked_sub(1).map(|i| slice.as_bytes()[i]);
                                    let before_bare_ok = prev_b.is_none_or(|b| !is_path_byte(b));
                                    let after_is_slash = after < slice.len()
                                        && slice.as_bytes()[after] == b'/';
                                    if before_bare_ok && after_is_slash {
                                        let abs_byte = span_start + abs_rel;
                                        let col_utf16 = byte_to_utf16_col(line, abs_byte);
                                        if seen.insert((file.clone(), line0, col_utf16)) {
                                            results.push(json!({
                                                "uri": uri,
                                                "range": {
                                                    "start": { "line": line0, "character": col_utf16 },
                                                    "end": { "line": line0, "character": col_utf16 + bare_path.len() as u32 }
                                                }
                                            }));
                                            if results.len() >= limit {
                                                break;
                                            }
                                        }
                                    }
                                    bfrom = abs_rel + 1;
                                }
                            }
                        }
                    }
                }
            }
            ResolvedSymbol::Macro(name) => {
                let decl_loc = self
                    .macros
                    .get(name)
                    .filter(|info| !info.is_builtin)
                    .and_then(|info| {
                        let p = self.location_path(info.location)?;
                        Some((p.clone(), info.location.line.saturating_sub(1)))
                    });
                for file in self.candidate_source_files(overlays) {
                    if results.len() >= limit {
                        break;
                    }
                    if !file_allowed(&file) {
                        continue;
                    }
                    let Some(text) = self.read_text(&file, overlays) else {
                        continue;
                    };
                    if !text.contains(name.as_str()) {
                        continue;
                    }
                    let Some(uri) = path_to_uri(&file) else {
                        continue;
                    };
                    let mut scan_state = CodeScanState::default();
                    for (line_idx, line) in text.lines().enumerate() {
                        let line0 = line_idx as u32;
                        let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                        if !line.contains(name.as_str()) {
                            continue;
                        }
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
                                if let Some(ref tp) = type_prefix_norm {
                                    let (cur_ty, _) = self.enclosing_type_at(&file, line0 + 1, &text);
                                    if !Self::type_in_subtree(&cur_ty, tp) {
                                        continue;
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
            ResolvedSymbol::Member {
                name,
                is_proc,
                owner_type: _,
                declaring_root,
            } => {
                let effective_root = type_prefix_norm
                    .as_deref()
                    .or(declaring_root.as_deref());
                for file in self.candidate_source_files(overlays) {
                    if results.len() >= limit {
                        break;
                    }
                    if !file_allowed(&file) {
                        continue;
                    }
                    let Some(text) = self.read_text(&file, overlays) else {
                        continue;
                    };
                    if !text.contains(name.as_str()) {
                        continue;
                    }
                    let Some(uri) = path_to_uri(&file) else {
                        continue;
                    };
                    let mut scan_state = CodeScanState::default();
                    for (line_idx, line) in text.lines().enumerate() {
                        let line0 = line_idx as u32;
                        let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                        if !line.contains(name.as_str()) {
                            continue;
                        }
                        let mut enclosing_cache: Option<(String, Option<&crate::workspace::ProcRange>)> = None;
                        for (span_start, span_end) in code_spans {
                            for col_byte in find_ident_in_slice(&line[span_start..span_end], name) {
                                let abs_byte = span_start + col_byte;
                                let (cur_ty, enc_proc) = enclosing_cache.get_or_insert_with(|| {
                                    self.enclosing_type_at(&file, line0 + 1, &text)
                                });
                                if !self.member_occurrence_matches(
                                    line,
                                    abs_byte,
                                    name,
                                    *is_proc,
                                    effective_root,
                                    type_prefix_norm.as_deref(),
                                    cur_ty,
                                    *enc_proc,
                                    include_declaration,
                                    filter.calls_only,
                                    filter.strict_for_rename,
                                ) {
                                    continue;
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

    #[allow(clippy::too_many_arguments)]
    fn member_occurrence_matches(
        &self,
        line: &str,
        abs_byte: usize,
        name: &str,
        is_proc: bool,
        declaring_root: Option<&str>,
        explicit_type_prefix: Option<&str>,
        current_type: &str,
        enclosing_proc: Option<&crate::workspace::ProcRange>,
        include_declaration: bool,
        calls_only: bool,
        strict_for_rename: bool,
    ) -> bool {
        let bytes = line.as_bytes();
        let after_idx = abs_byte + name.len();
        let prev_byte = abs_byte.checked_sub(1).map(|i| bytes[i]);
        let next_byte = bytes.get(after_idx).copied();
        let next_non_ws = line[after_idx..].trim_start().as_bytes().first().copied();
        let is_call_syntax = next_non_ws == Some(b'(');

        // 1. Check `TYPE_PROC_REF(/type, name)` / `PROC_REF(name)` / `GLOBAL_PROC_REF(name)`.
        if let Some((ref_owner, ref_proc)) = extract_proc_ref_target(line, abs_byte, current_type) {
            if ref_proc == name {
                if !is_proc {
                    return false;
                }
                if let Some(tp) = explicit_type_prefix {
                    return Self::type_in_subtree(&ref_owner, tp);
                }
                if let Some(root) = declaring_root {
                    return Self::type_paths_compatible(&ref_owner, root);
                }
                return true;
            }
        }

        // 2. Path-delimited occurrence (`/type/proc/name`, `/type/name(...)`, `var/list/name`, `/datum/pet_command/name`).
        if prev_byte == Some(b'/') || next_byte == Some(b'/') {
            // If followed by `/`, this is a middle segment of a path (e.g. `/datum/clean/sub`), never our member.
            if next_byte == Some(b'/') {
                return false;
            }
            let mut p_start = abs_byte;
            while p_start > 0 && is_path_byte(bytes[p_start - 1]) {
                p_start -= 1;
            }
            let raw_path = &line[p_start..after_idx];

            // Reject local/parameter `var/.../name` declarations inside procs!
            if raw_path.starts_with("var/") || raw_path.contains("/var/") {
                if is_proc {
                    return false;
                }
                if enclosing_proc.is_some() && !raw_path.starts_with('/') {
                    // Local variable inside a proc body, not a type member!
                    return false;
                }
                let norm = normalize_dm_path(
                    raw_path.strip_prefix("var/").map_or(raw_path, |_| raw_path),
                    current_type,
                );
                let owner = split_member_path(&norm)
                    .map(|(o, _, _)| o)
                    .unwrap_or(current_type);
                if !include_declaration {
                    return false;
                }
                if let Some(tp) = explicit_type_prefix {
                    return Self::type_in_subtree(owner, tp);
                }
                if let Some(root) = declaring_root {
                    return Self::type_paths_compatible(owner, root);
                }
                return true;
            }

            // Handle relative `.proc/name` or `.verb/name`
            if p_start >= 1 && bytes[p_start - 1] == b'.' && (raw_path == "/proc/".to_owned() + name || raw_path.starts_with("proc/") || raw_path.starts_with("verb/")) {
                if !is_proc {
                    return false;
                }
                if let Some(tp) = explicit_type_prefix {
                    return Self::type_in_subtree(current_type, tp);
                }
                if let Some(root) = declaring_root {
                    return Self::type_paths_compatible(current_type, root);
                }
                return true;
            }

            let norm = normalize_dm_path(raw_path, current_type);
            if let Some((owner, marker, _)) = split_member_path(&norm) {
                let marker_is_proc = marker != "var";
                if marker_is_proc != is_proc {
                    return false;
                }
                if calls_only && is_proc {
                    // Skip proc header declarations at line start when calls_only is set.
                    let trimmed = line.trim_start();
                    if trimmed.starts_with('/') || trimmed.starts_with("proc/") || trimmed.starts_with("verb/") {
                        return false;
                    }
                }
                if !include_declaration {
                    let trimmed = line.trim_start();
                    if trimmed.starts_with('/') || trimmed.starts_with("proc/") || trimmed.starts_with("verb/") {
                        return false;
                    }
                }
                if let Some(tp) = explicit_type_prefix {
                    return Self::type_in_subtree(owner, tp);
                }
                if let Some(root) = declaring_root {
                    return Self::type_paths_compatible(owner, root);
                }
                return true;
            }

            // Reject pure type paths like `/datum/pet_command/clean`!
            if self.tree.find(&norm).is_some() && !is_call_syntax {
                return false;
            }

            // Shorthand proc override header `/type/name(...)` or typed param `type/name`
            if is_call_syntax && is_proc {
                let owner = norm.rsplit_once('/').map(|(o, _)| o).unwrap_or("");
                if calls_only || !include_declaration {
                    let trimmed = line.trim_start();
                    if trimmed.starts_with('/') && trimmed.starts_with(raw_path) {
                        return false;
                    }
                }
                if let Some(tp) = explicit_type_prefix {
                    return Self::type_in_subtree(owner, tp);
                }
                if let Some(root) = declaring_root {
                    return Self::type_paths_compatible(owner, root);
                }
                return true;
            }

            // Typed parameter `atom/movable/clean` or `list/clean` — NOT a member!
            return false;
        }

        // 3. Member access: `recv.name`, `recv?.name`, `recv:name`, `Type::name`, or unary global `::name`
        if matches!(prev_byte, Some(b'.' | b':')) {
            // Check `Type::name` static/proc scope access or unary global `::name`
            if prev_byte == Some(b':') && abs_byte >= 2 && bytes[abs_byte - 2] == b':' {
                let mut t_end = abs_byte - 2;
                while t_end > 0 && bytes[t_end - 1].is_ascii_whitespace() {
                    t_end -= 1;
                }
                let mut t_start = t_end;
                while t_start > 0 && is_path_byte(bytes[t_start - 1]) {
                    t_start -= 1;
                }
                let target = line[t_start..t_end].trim();
                if target.starts_with('/') {
                    if let Some(tp) = explicit_type_prefix {
                        return Self::type_in_subtree(target, tp);
                    }
                    if let Some(root) = declaring_root {
                        return Self::type_paths_compatible(target, root);
                    }
                    return true;
                }
                // Unary `::name(...)` is ALWAYS the global scope operator (`owner_type == ""`),
                // never a member call on the enclosing type!
                if target.is_empty() {
                    if is_proc && !is_call_syntax {
                        return false;
                    }
                    if explicit_type_prefix.is_some() {
                        return false;
                    }
                    return declaring_root.is_none_or(|r| r.is_empty());
                }
            }

            // Global procs/vars cannot be accessed via `obj.name` (except `world.name` for world vars)
            if declaring_root == Some("") {
                return false;
            }
            if is_proc && !is_call_syntax {
                return false;
            }
            if calls_only && !is_call_syntax {
                return false;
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
            if let Some(recv_ty) = self.resolve_receiver_type(receiver, current_type, enclosing_proc) {
                if let Some(tp) = explicit_type_prefix {
                    return Self::type_in_subtree(&recv_ty.path, tp);
                }
                if let Some(root) = declaring_root {
                    return Self::type_paths_compatible(&recv_ty.path, root);
                }
                return true;
            }
            // Untyped receiver: if strict_for_rename and declaring_root is a specific subtype,
            // only accept if we are inside a compatible type or the member name is unique to this family!
            if let Some(tp) = explicit_type_prefix {
                return Self::type_in_subtree(current_type, tp);
            }
            if strict_for_rename {
                if let Some(root) = declaring_root {
                    if !root.is_empty() && !Self::type_paths_compatible(current_type, root) {
                        // Allow untyped receiver outside the family ONLY if no other unrelated type declares this member.
                        let has_unrelated = self.tree.iter_types().any(|t| {
                            !t.is_root()
                                && !Self::type_paths_compatible(&t.path, root)
                                && if is_proc {
                                    t.procs.contains_key(name)
                                } else {
                                    t.vars.contains_key(name)
                                }
                        });
                        if has_unrelated {
                            return false;
                        }
                    }
                }
            }
            return true;
        }

        // 4. Bare identifier (not after `/`, `.`, `:`)
        // Reject associative list keys (`list(power = 1)`) and named proc arguments (`fn(power = 1)`)
        // so renaming a member/local var never corrupts string keys or named-arg labels!
        if is_named_arg_or_list_key(line, abs_byte, after_idx, enclosing_proc.is_some()) {
            return false;
        }
        // Reject proc parameter definitions like `proc/RemoveMember(atom/thing, clean = TRUE)`
        // and keyword argument names in calls when searching for a proc.
        if let Some(pr) = enclosing_proc {
            if pr.locals.iter().any(|l| l.name == name) {
                return false;
            }
        }
        // Reject bare parameter names inside a proc header line `foo(a, clean = TRUE)`
        if line[..abs_byte].contains('(') && !is_call_syntax {
            let trimmed_line = line.trim_start();
            if (trimmed_line.starts_with('/') || trimmed_line.starts_with("proc/") || trimmed_line.starts_with("verb/"))
                && !trimmed_line.contains('=')
                    || (next_non_ws == Some(b'=') && !line[after_idx..].trim_start().starts_with("=="))
            {
                if is_proc {
                    return false;
                }
            }
        }

        if is_proc {
            if !is_call_syntax {
                return false;
            }
            if calls_only {
                let trimmed = line.trim_start();
                if trimmed.starts_with(name) && !line[..abs_byte].contains('=') && enclosing_proc.is_none() {
                    return false;
                }
            }
        } else if calls_only {
            return false;
        }

        // Scope check against `declaring_root` / `explicit_type_prefix`.
        if let Some(tp) = explicit_type_prefix {
            if !Self::type_in_subtree(current_type, tp) {
                return false;
            }
        }
        if let Some(root) = declaring_root {
            if root.is_empty() {
                // Global proc/var: reject if enclosing type shadows it with a member of the same name.
                if !current_type.is_empty() {
                    if let Some(ty) = self.tree.find(current_type) {
                        if (is_proc && ty.get_proc(name).is_some())
                            || (!is_proc && (ty.get_var_declaration(name).is_some() || ty.get_value(name).is_some()))
                        {
                            return false;
                        }
                    }
                }
                return true;
            }
            if !Self::type_paths_compatible(current_type, root) {
                return false;
            }
        }

        if !include_declaration && enclosing_proc.is_none() {
            let trimmed = line.trim_start();
            if trimmed.starts_with(name) {
                return false;
            }
        }

        true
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
        let byte_col = char_col_to_byte(line_str, col0 as usize);
        let mut locs: Vec<Value> = Vec::new();

        if let Some((owner_type, proc_name)) =
            extract_proc_ref_target(line_str, byte_col, &current_type)
        {
            let base_ty = if owner_type.is_empty() {
                Some(self.tree.root())
            } else {
                self.tree.find(&owner_type)
            };
            if let Some(ty) = base_ty {
                self.collect_proc_overrides(ty, &proc_name, &mut locs);
                return Value::Array(locs);
            }
        }

        let Some(ctx) = analyze_cursor(line_str, col0 as usize) else {
            return json!([]);
        };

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
        // Scope implementations strictly to `base` and its descendant subtypes so inspecting
        // e.g. `/obj/machinery/door/airlock/tram/Initialize` does not explode into every
        // unrelated `/atom/Initialize` override in an SS13 codebase.
        let prefix = if base.is_root() {
            "/".to_owned()
        } else {
            format!("{}/", base.path)
        };
        for ty in self.tree.iter_types() {
            let matches_tree = ty.path == base.path || ty.path.starts_with(&prefix);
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

        // Handle `AddComponent(/datum/component/..., ...)` / `LoadComponent(...)` / `AddElement(...)`
        // by resolving the component's `Initialize` (or element's `Attach`) parameters directly
        // once the cursor is on argument 1+ (after the component type argument)!
        let bare_callee = callee_expr
            .rsplit(|c| c == '.' || c == ':')
            .next()
            .unwrap_or(&callee_expr);
        if active_param >= 1
            && matches!(
                bare_callee,
                "AddComponent" | "_AddComponent" | "LoadComponent" | "_LoadComponent" | "AddElement" | "_AddElement"
            )
        {
            if let Some(comp_ty_path) = extract_component_type_at_call(line_str, col0 as usize) {
                let init_name = if comp_ty_path.starts_with("/datum/element") {
                    "Attach"
                } else {
                    "Initialize"
                };
                if let Some(proc_ref) = self
                    .tree
                    .find(&comp_ty_path)
                    .and_then(|ty| ty.get_proc(init_name))
                {
                    return self.build_proc_signature_help(
                        proc_ref,
                        active_param.saturating_sub(1),
                        overlays,
                    );
                }
            }
        }

        // Handle `receiver.proc(` or `receiver:proc(`.
        if let Some((receiver, member)) = split_call_receiver(&callee_expr) {
            let recv_ty = self
                .resolve_receiver_type(receiver, &current_type, enclosing_proc)
                .or_else(|| self.resolve_overlay_local_type(&text, line0 as usize, receiver));
            if let Some(ty) = recv_ty {
                if let Some(proc_ref) = ty.get_proc(member) {
                    return self.build_proc_signature_help(proc_ref, active_param, overlays);
                }
                // Check unsaved proc definitions in the current open overlay on this type.
                if let Some(sig) = find_overlay_proc_signature(&text, Some(&ty.path), member, active_param) {
                    return sig;
                }
                // Receiver type IS known statically — never fall back to an unrelated type's proc!
                return Value::Null;
            }
            if let Some(sig) = find_overlay_proc_signature(&text, None, member, active_param) {
                return sig;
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

        // Handle enclosing type proc, then global/builtin proc, then unsaved overlay proc declarations.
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
        if !current_type.is_empty() {
            if let Some(sig) = find_overlay_proc_signature(&text, Some(&current_type), &callee_expr, active_param) {
                return sig;
            }
        }
        if let Some(sig) = find_overlay_proc_signature(&text, None, &callee_expr, active_param) {
            return sig;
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
        // Refuse renaming DM keywords or built-in root types.
        if is_dm_keyword(&ident)
            || matches!(
                ident.as_str(),
                "datum" | "atom" | "area" | "turf" | "obj" | "mob" | "client" | "list" | "alist"
            )
        {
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
        self.rename_filtered(
            path,
            line0,
            col0,
            new_name,
            &ReferenceFilter {
                strict_for_rename: true,
                ..Default::default()
            },
            overlays,
        )
    }

    pub fn rename_filtered(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        new_name: &str,
        filter: &ReferenceFilter,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        let new_name = new_name.trim();
        if new_name.is_empty()
            || is_dm_keyword(new_name)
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
        let mut rename_filter = filter.clone();
        rename_filter.strict_for_rename = true;
        // For type paths, rename ONLY the leaf identifier segment so `/obj/a/leaf`,
        // `var/obj/a/leaf/X`, and bare parameter `(obj/a/leaf/X)` all rename cleanly!
        let (locs, replacement, type_leaf_len) = match &sym {
            ResolvedSymbol::TypePath(tp) => {
                let Some((_parent, old_leaf)) = tp.rsplit_once('/') else {
                    return Value::Null;
                };
                (
                    self.find_symbol_occurrences(&sym, true, overlays, 500, &rename_filter),
                    new_name.to_owned(),
                    Some(old_leaf.len() as u64),
                )
            }
            _ => (
                self.find_symbol_occurrences(&sym, true, overlays, 500, &rename_filter),
                new_name.to_owned(),
                None,
            ),
        };

        let mut changes: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for loc in locs {
            let Some(uri) = loc.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(mut range) = loc.get("range").cloned() else {
                continue;
            };
            if let Some(leaf_len) = type_leaf_len {
                if let Some(end_char) = range.pointer("/end/character").and_then(Value::as_u64) {
                    if let Some(start_obj) = range.get_mut("start").and_then(Value::as_object_mut) {
                        start_obj.insert("character".to_owned(), json!(end_char.saturating_sub(leaf_len)));
                    }
                }
            }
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
        let mut scan_state = CodeScanState::default();
        let mut skip_pp_continuation = false;

        for (line_idx, line) in text.lines().enumerate() {
            let line0 = line_idx as u32;
            if skip_pp_continuation {
                skip_pp_continuation = line.trim_end_matches('\r').ends_with('\\');
                continue;
            }
            let was_in_multiline = scan_state.in_multiline_context();
            let code_spans = scan_code_spans_stateful(line, &mut scan_state);
            if code_spans.is_empty() {
                continue;
            }

            // Detect preprocessor directives at the start of the line so `#warn` / `#error` /
            // `#include` / `#pragma` message text is never painted as code symbols, and
            // `#if defined(...)` never paints `defined` as a method call.
            let mut min_code_byte = 0usize;
            let mut pp_macro_only = false;
            if !was_in_multiline {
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
            let candidate_in_file = !ty.is_root()
                && !ty.location.is_builtins()
                && (ty.location.file == file_id
                    || ty.vars.values().any(|tv| {
                        tv.declaration
                            .as_ref()
                            .map_or(tv.value.location.file, |d| d.location.file)
                            == file_id
                    }));
            if candidate_in_file {
                let type_loc = self.canonical_type_location(ty);
                if type_loc.file == file_id && !type_loc.is_builtins() {
                    let line0 = type_loc.line.saturating_sub(1);
                    let col0 = type_loc.column.saturating_sub(1) as u32;
                    let subtypes = ty.children().count();
                    if subtypes > 0 {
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

                    if ty.path.starts_with("/obj/")
                        || ty.path.starts_with("/turf/")
                        || ty.path.starts_with("/area/")
                        || ty.path.starts_with("/mob/")
                    {
                        lenses.push(json!({
                            "range": {
                                "start": { "line": line0, "character": col0 },
                                "end": { "line": line0, "character": col0 + ty.name().len() as u32 }
                            },
                            "command": {
                                "title": "Find in .dmm",
                                "command": "dmrun.findDmmPlacements",
                                "arguments": [ty.path]
                            }
                        }));
                    }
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
        self.resolve_type_icon_info_depth(ty, 0)
    }

    fn resolve_type_icon_info_depth(
        &self,
        ty: TypeRef<'_>,
        depth: u8,
    ) -> Option<(PathBuf, Option<String>)> {
        if depth > 4 {
            return None;
        }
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
                    } else if let Some(dm::ast::Expression::Base { term, follow }) =
                        tv.value.expression.as_ref()
                    {
                        // Resolve static `icon = /some/type::icon` initial-value expressions!
                        if let dm::ast::Term::Prefab(prefab) = &term.elem {
                            if follow.iter().any(|f| {
                                matches!(&f.elem, dm::ast::Follow::StaticField(name) if name.as_str() == "icon")
                            }) {
                                let target_path = format!(
                                    "/{}",
                                    prefab
                                        .path
                                        .iter()
                                        .map(|(_, s)| s.as_str())
                                        .collect::<Vec<_>>()
                                        .join("/")
                                );
                                if let Some(target_ty) = self.tree.find(&target_path) {
                                    if let Some((resolved_path, _)) =
                                        self.resolve_type_icon_info_depth(target_ty, depth + 1)
                                    {
                                        if icon_state.is_none() {
                                            icon_state = ty
                                                .get_value("icon_state")
                                                .and_then(|v| match v.constant.as_ref()? {
                                                    Constant::String(s) => Some(s.as_str().to_owned()),
                                                    _ => None,
                                                });
                                        }
                                        return Some((resolved_path, icon_state));
                                    }
                                }
                            }
                        }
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

    /// Validate `icon_state = "..."` declarations on user types against their resolved `.dmi` files,
    /// suppressing known SS13 dynamic-sprite patterns (GAGS `greyscale_config`, `post_init_icon_state`,
    /// `use_user_hud_icon`, `abstract_type`, placeholder empty DMIs, HUD `screen_*.dmi` skins, and
    /// dynamic prefix templates). Memoized per `WorkspaceIndex` so repeat calls take <1ms.
    pub fn dmi_diagnostics_map(&self) -> &BTreeMap<PathBuf, Vec<Value>> {
        self.dmi_diag_cache
            .get_or_init(|| self.compute_dmi_diagnostics_map())
    }

    fn compute_dmi_diagnostics_map(&self) -> BTreeMap<PathBuf, Vec<Value>> {
        let mut out: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
        let mut hud_sibling_states_cache: HashMap<PathBuf, HashSet<String>> = HashMap::new();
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
            if Self::type_uses_dynamic_sprites(ty) {
                continue;
            }
            let Some((dmi_path, _)) = self.resolve_type_icon_info(ty) else {
                continue;
            };
            let Ok(meta) = cached_inspect_dmi(&dmi_path) else {
                continue;
            };
            // Skip placeholder 1-empty-state DMIs (e.g. `icons/mob/simple/simple_human.dmi`) used by
            // mobs that build their human appearance dynamically in `Initialize()`.
            if meta.states.len() == 1 && meta.states[0].name.is_empty() {
                continue;
            }
            if meta.states.iter().any(|s| s.name == state_name) {
                continue;
            }
            // `/atom/movable/screen` HUD objects swap `icon` across `screen_*.dmi` skins at runtime
            // (e.g. `screen_midnight.dmi`, `screen_retro.dmi`). Check sibling `screen_*.dmi` sheets.
            let is_screen = ty
                .iter_parent_types()
                .any(|anc| !anc.is_root() && anc.path == "/atom/movable/screen");
            if is_screen {
                if let Some(dir) = dmi_path.parent() {
                    let states_set = hud_sibling_states_cache
                        .entry(dir.to_path_buf())
                        .or_insert_with(|| {
                            let mut set = HashSet::new();
                            if let Ok(entries) = std::fs::read_dir(dir) {
                                for ent in entries.flatten() {
                                    let p = ent.path();
                                    let fname = p
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("")
                                        .to_ascii_lowercase();
                                    if fname.starts_with("screen_") && fname.ends_with(".dmi") {
                                        if let Ok(m) = cached_inspect_dmi(&p) {
                                            for st in m.states {
                                                set.insert(st.name);
                                            }
                                        }
                                    }
                                }
                            }
                            set
                        });
                    if states_set.contains(state_name) {
                        continue;
                    }
                }
            }
            // Skip dynamic prefix conventions (e.g. `icon_state = "wall"` with `"wall-0"`, or
            // `icon_state = "foo_"` with `"foo_1"` / `"foo_open"`, or `pinon` -> `pinonclose`/`pinonfar`).
            if Self::state_is_dynamic_prefix(ty, state_name, &meta.states) {
                continue;
            }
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
        out
    }

    fn type_uses_dynamic_sprites(ty: TypeRef<'_>) -> bool {
        let is_truthy_const = |c: &Constant| -> bool {
            match c {
                Constant::Null(_) => false,
                Constant::Float(f) => *f != 0.0,
                Constant::String(s) => !s.is_empty(),
                _ => true,
            }
        };
        for anc in ty.iter_parent_types() {
            if anc.is_root() {
                break;
            }
            for var_name in [
                "greyscale_config",
                "greyscale_config_inhand_left",
                "greyscale_config_inhand_right",
                "greyscale_config_worn",
                "post_init_icon_state",
                "use_user_hud_icon",
                "icon_preview",
            ] {
                if let Some(tv) = anc.vars.get(var_name) {
                    if let Some(c) = &tv.value.constant {
                        if is_truthy_const(c) {
                            return true;
                        }
                    }
                }
            }
        }
        // Explicit SS13 abstract base classes (`abstract_type = /...` matching own type path).
        if let Some(tv) = ty.vars.get("abstract_type") {
            if let Some(Constant::Prefab(pop)) = &tv.value.constant {
                let abs_path = format!("/{}", pop.path.join("/"));
                if abs_path == ty.path {
                    return true;
                }
            }
        }
        // Abstract base classes whose `icon_state` is only a prefix/template for subtypes
        // (e.g. `/datum/bodypart_overlay/simple`, `/atom/movable/screen/fullscreen`).
        let p = ty.path.as_str();
        if p.starts_with("/datum/bodypart_overlay")
            || p.starts_with("/datum/sprite_accessory")
            || p.starts_with("/atom/movable/screen/fullscreen")
        {
            return true;
        }
        false
    }

    fn state_is_dynamic_prefix(
        ty: TypeRef<'_>,
        state_name: &str,
        states: &[dmrun_atelier::dmi_codec::DmiStateDto],
    ) -> bool {
        // Explicit trailing separator prefix (`foo_` / `foo-`) that matches real states in the DMI.
        if (state_name.ends_with('_') || state_name.ends_with('-'))
            && states.iter().any(|s| s.name.starts_with(state_name))
        {
            return true;
        }
        // Body markings & sprite accessories store a base prefix (e.g. `icon_state = "drakebone"`
        // for states `drakebone_chest`, `drakebone_l_hand`). Keep flagging markings with 0 prefix matches!
        let is_marking_or_accessory = ty.iter_parent_types().any(|anc| {
            !anc.is_root()
                && (anc.path == "/datum/body_marking"
                    || anc.path == "/datum/sprite_accessory"
                    || anc.vars.contains_key("affected_bodyparts"))
        });
        if is_marking_or_accessory {
            let prefix_u = format!("{state_name}_");
            let prefix_d = format!("{state_name}-");
            if states
                .iter()
                .any(|s| s.name.starts_with(&prefix_u) || s.name.starts_with(&prefix_d))
            {
                return true;
            }
        }
        // HUD alerts use numeric severity suffixes (`hot` -> `hot1`, `hot2`, `lowpressure1`).
        let is_hud_alert = ty
            .iter_parent_types()
            .any(|anc| !anc.is_root() && anc.path == "/atom/movable/screen/alert");
        if is_hud_alert {
            let s0 = format!("{state_name}0");
            let s1 = format!("{state_name}1");
            if states.iter().any(|s| s.name == s0 || s.name == s1) {
                return true;
            }
        }
        // Smoothed turfs/walls/tables (`smoothing_flags` / `smooth` / `base_icon_state`):
        // Check `state-0` / `state_0`, OR `base_icon_state-0` (for `MAP_SWITCH` turfs where
        // `icon_state` is the mapper-only state while the runtime icon sheet uses `base_icon_state-0`!).
        let has_nonzero_smoothing = ty
            .get_value("smoothing_flags")
            .and_then(|v| match v.constant.as_ref()? {
                Constant::Float(f) => Some(*f != 0.0),
                _ => None,
            })
            .unwrap_or(false);
        let base_icon_state = ty
            .get_value("base_icon_state")
            .and_then(|v| match v.constant.as_ref()? {
                Constant::String(s) if !s.is_empty() => Some(s.as_str().to_owned()),
                _ => None,
            });
        let has_smooth_or_base = has_nonzero_smoothing
            || base_icon_state.is_some()
            || ty.iter_parent_types().any(|anc| {
                !anc.is_root()
                    && (anc.vars.contains_key("smoothing_flags")
                        || anc.vars.contains_key("smooth")
                        || anc.vars.contains_key("base_icon_state"))
            });
        if has_smooth_or_base {
            let dash0 = format!("{state_name}-0");
            let under0 = format!("{state_name}_0");
            if states.iter().any(|s| s.name == dash0 || s.name == under0) {
                return true;
            }
            if let Some(ref base) = base_icon_state {
                let b_dash0 = format!("{base}-0");
                let b_under0 = format!("{base}_0");
                if states
                    .iter()
                    .any(|s| s.name == *base || s.name == b_dash0 || s.name == b_under0)
                {
                    return true;
                }
            }
            if has_nonzero_smoothing && states.iter().any(|s| s.name.ends_with("-0")) {
                return true;
            }
        }
        // Prefix-with-suffix convention when DMI has multiple `"{state_name}_*"` or `"{state_name}-*"` states
        // AND the type overrides `update_icon_state` / `update_overlays` / `Initialize`.
        let dash_prefix = format!("{state_name}-");
        let under_prefix = format!("{state_name}_");
        let matching_variants = states
            .iter()
            .filter(|s| s.name.starts_with(&dash_prefix) || s.name.starts_with(&under_prefix))
            .take(2)
            .count();
        if matching_variants >= 2
            && (ty.get_proc("update_icon_state").is_some()
                || ty.get_proc("update_icon").is_some())
        {
            return true;
        }
        // Unseparated dynamic prefix states (e.g. `pinon` -> `pinondirect`, `pinonclose`, `pinonmedium`, `pinonfar`, `pinonnull`).
        if state_name.len() >= 4 {
            let bare_variants = states
                .iter()
                .filter(|s| {
                    s.name.len() > state_name.len()
                        && s.name.starts_with(state_name)
                        && s.name.as_bytes()[state_name.len()].is_ascii_alphabetic()
                })
                .take(3)
                .count();
            if bare_variants >= 3 {
                return true;
            }
        }
        false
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

        // 1b. `..()` parent proc built-in hit
        if cursor_on_parent_call(line_str, byte_col) {
            if let Some(pr) = enclosing_proc {
                if let Some((owner_path, _, loc)) = self.resolve_parent_proc_info(pr) {
                    if loc.is_builtins() {
                        return engine.lookup_proc(&owner_path, &pr.proc_name);
                    }
                }
            }
            return None;
        }

        // 1c. Ignore component named arg identifiers so we don't confuse them with builtins.
        if extract_component_named_arg(line_str, byte_col).is_some() {
            return None;
        }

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
                // If this is a user macro wrapping `RUSTG_CALL` / `call_ext` (e.g. `rustg_iconforge_gags`),
                // unwrap the exported `rust_g` function name so engine source peek works directly on it!
                if let Some(m) = self.macros.get(&ident) {
                    if !m.is_builtin {
                        if let Some(rustg_fn) = extract_rustg_func_from_macro_body(&m.body) {
                            if let Some(hit) = engine.lookup_rustg(&rustg_fn) {
                                return Some(hit);
                            }
                        }
                        if m.body.contains("call_ext") {
                            if let Some(hit) = engine.lookup_proc("", "call_ext") {
                                return Some(hit);
                            }
                        }
                        return None;
                    }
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
// Text Scanning Helpers (Multiline-Aware DM Lexer)
// ---------------------------------------------------------------------------

/// Persistent cross-line lexical state for DM files:
/// tracks nested `/* /* */ */` block comments, `{" ... "}` / `@{" ... "}` multiline
/// strings, and `\`-continued `"..."` / `@"..."` strings.
#[derive(Debug, Default, Clone)]
pub(crate) struct CodeScanState {
    pub block_comment_depth: usize,
    pub in_multiline_string: bool,
    pub multiline_raw: bool,
    pub in_continued_string: bool,
    pub continued_raw: bool,
    pub skip_pp_continuation: bool,
}

impl CodeScanState {
    pub fn in_multiline_context(&self) -> bool {
        self.block_comment_depth > 0
            || self.in_multiline_string
            || self.in_continued_string
            || self.skip_pp_continuation
    }
}

/// Extract a `"rustg_func_name"` target from macro bodies such as `RUSTG_CALL(RUST_G, "iconforge_gags")`.
fn extract_rustg_func_from_macro_body(body: &str) -> Option<String> {
    if !body.contains("RUSTG") && !body.contains("rust_g") && !body.contains("call_ext") {
        return None;
    }
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut last_candidate = None;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i + 1;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    break;
                }
                i += 1;
            }
            if i < bytes.len() {
                let lit = &body[start..i];
                if lit.contains('_')
                    && lit != "rust_g"
                    && lit
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                {
                    last_candidate = Some(lit.to_owned());
                }
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    last_candidate
}

/// Scan a DM interpolation expression `[...]` starting immediately AFTER `[`, pushing
/// all live code spans inside it (excluding nested string literals `"..."`, `'...'`,
/// and `{"..."}`) and returning the byte index immediately after the matching `]`.
fn scan_interpolation_spans(
    bytes: &[u8],
    start: usize,
    spans: &mut Vec<(usize, usize)>,
) -> usize {
    let len = bytes.len();
    let mut i = start;
    let mut depth = 1usize;
    let mut seg_start = start;

    while i < len && depth > 0 {
        let b = bytes[i];
        // Nested single- or double-quoted string inside `[...]` (e.g. `[cond ? "forced" : "reset"]`)
        if b == b'"' || b == b'\'' {
            if seg_start < i {
                spans.push((seg_start, i));
            }
            let quote = b;
            let is_raw = i > start && bytes[i - 1] == b'@';
            i += 1;
            while i < len {
                if !is_raw && bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                // Recursively handle nested `[...]` inside an inner non-raw `"..."` string!
                if !is_raw && quote == b'"' && bytes[i] == b'[' {
                    i = scan_interpolation_spans(bytes, i + 1, spans);
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            seg_start = i;
            continue;
        }
        if b == b'[' {
            depth += 1;
            i += 1;
            continue;
        }
        if b == b']' {
            depth -= 1;
            if depth == 0 {
                if seg_start < i {
                    spans.push((seg_start, i));
                }
                return i + 1;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    if seg_start < len {
        spans.push((seg_start, len));
    }
    len
}

/// Return non-comment, non-string byte spans within `line`, tracking cross-line state in `state`.
pub(crate) fn scan_code_spans_stateful(
    line: &str,
    state: &mut CodeScanState,
) -> Vec<(usize, usize)> {
    let clean_line = line.trim_end_matches('\r');
    let bytes = clean_line.as_bytes();
    let len = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0usize;

    // Skip `#warn` / `#error` / `#include` / `#pragma` lines (and their `\` continuations)
    // so prose inside compiler messages is never treated as DM code.
    if state.skip_pp_continuation {
        state.skip_pp_continuation = clean_line.ends_with('\\');
        return spans;
    }
    if !state.in_multiline_context() {
        let trimmed = clean_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('#') {
            let dir = rest
                .trim_start()
                .split(|c: char| !c.is_ascii_alphabetic())
                .next()
                .unwrap_or("");
            if matches!(dir, "warn" | "error" | "include" | "pragma") {
                state.skip_pp_continuation = clean_line.ends_with('\\');
                return spans;
            }
        }
    }

    let mut span_start: Option<usize> = if state.block_comment_depth > 0
        || state.in_multiline_string
        || state.in_continued_string
    {
        None
    } else {
        Some(0)
    };

    while i < len {
        // 1. Inside nested `/* ... */` block comment
        if state.block_comment_depth > 0 {
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                state.block_comment_depth += 1;
                i += 2;
            } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                state.block_comment_depth -= 1;
                i += 2;
                if state.block_comment_depth == 0 {
                    span_start = Some(i);
                }
            } else {
                i += 1;
            }
            continue;
        }

        // 2. Inside `{" ... "}` or `@{" ... "}` multiline string
        if state.in_multiline_string {
            if !state.multiline_raw && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if !state.multiline_raw && bytes[i] == b'[' {
                i = scan_interpolation_spans(bytes, i + 1, &mut spans);
                continue;
            }
            if i + 1 < len && bytes[i] == b'"' && bytes[i + 1] == b'}' {
                state.in_multiline_string = false;
                state.multiline_raw = false;
                i += 2;
                span_start = Some(i);
                continue;
            }
            i += 1;
            continue;
        }

        // 3. Inside `\`-continued `"..."` or `@"..."` string from previous line
        if state.in_continued_string {
            if !state.continued_raw && bytes[i] == b'\\' {
                if i + 1 >= len {
                    // Continues onto next line as well!
                    break;
                }
                i += 2;
                continue;
            }
            if !state.continued_raw && bytes[i] == b'[' {
                i = scan_interpolation_spans(bytes, i + 1, &mut spans);
                continue;
            }
            if bytes[i] == b'"' {
                state.in_continued_string = false;
                state.continued_raw = false;
                i += 1;
                span_start = Some(i);
                continue;
            }
            i += 1;
            continue;
        }

        // 4. Normal DM code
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
            state.block_comment_depth = 1;
            i += 2;
            continue;
        }

        // Raw or cooked multiline string opener: `@{"` or `{"`
        if i + 1 < len && bytes[i] == b'{' && bytes[i + 1] == b'"' {
            let is_raw = i > 0 && bytes[i - 1] == b'@';
            if let Some(s) = span_start.take() {
                let end = if is_raw { i - 1 } else { i };
                if s < end {
                    spans.push((s, end));
                }
            }
            state.in_multiline_string = true;
            state.multiline_raw = is_raw;
            i += 2;
            continue;
        }

        // Single-line / line-continued string or resource literal: `@"..."`, `"..."`, `'...'`
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let is_raw = quote == b'"' && i > 0 && bytes[i - 1] == b'@';
            if let Some(s) = span_start.take() {
                let end = if is_raw { i - 1 } else { i };
                if s < end {
                    spans.push((s, end));
                }
            }
            i += 1;
            let mut closed = false;
            while i < len {
                if !is_raw && bytes[i] == b'\\' {
                    if i + 1 >= len && quote == b'"' {
                        // Trailing `\` continues the string onto the next line!
                        state.in_continued_string = true;
                        state.continued_raw = is_raw;
                        i = len;
                        break;
                    }
                    i += 2;
                    continue;
                }
                if !is_raw && quote == b'"' && bytes[i] == b'[' {
                    i = scan_interpolation_spans(bytes, i + 1, &mut spans);
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if closed {
                span_start = Some(i);
            } else if quote == b'"' && !state.in_continued_string {
                // Unclosed string without trailing `\` ends at EOL.
                span_start = None;
            }
            continue;
        }

        i += 1;
    }

    // If a continued string reached EOL without a trailing `\` (and didn't close), reset cleanly.
    if state.in_continued_string && !clean_line.ends_with('\\') {
        state.in_continued_string = false;
        state.continued_raw = false;
    }

    if let Some(s) = span_start {
        if s < len {
            spans.push((s, len));
        }
    }
    spans
}

/// Legacy single-bool wrapper kept for callers that only need block-comment tracking.
#[allow(dead_code)]
fn scan_code_spans(line: &str, in_block_comment: &mut bool) -> Vec<(usize, usize)> {
    let mut state = CodeScanState {
        block_comment_depth: usize::from(*in_block_comment),
        ..Default::default()
    };
    let spans = scan_code_spans_stateful(line, &mut state);
    *in_block_comment = state.block_comment_depth > 0;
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

impl WorkspaceIndex {
    /// Analyze an SS13 DCS signal (`COMSIG_*`), separating `SEND_SIGNAL` emitters,
    /// `RegisterSignal` / `connect_loc` listeners (with resolved handler signatures),
    /// and `UnregisterSignal` calls.
    pub fn signal_graph(
        &self,
        signal: &str,
        file_prefix: Option<&str>,
        limit: usize,
    ) -> Value {
        let signal = signal.trim();
        let overlays = HashMap::new();
        let fp_lc = file_prefix
            .map(|s| s.trim().replace('\\', "/").to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let def_info = self.macros.get(signal).map(|m| {
            let file_rel = m.path.as_ref().map(|p| {
                p.strip_prefix(&self.env_dir)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/")
            });
            let doc = self.doc_for_location_pub(m.location, &overlays);
            json!({
                "name": m.name,
                "signature": m.signature,
                "file": file_rel,
                "line": m.location.line,
                "doc": doc,
            })
        });

        let mut emitters = Vec::new();
        let mut listeners = Vec::new();
        let mut unregistrations = Vec::new();
        let mut other = Vec::new();
        let mut total_emitters = 0usize;
        let mut total_listeners = 0usize;
        let mut total_unreg = 0usize;

        for file in self.candidate_source_files(&overlays) {
            let rel = file
                .strip_prefix(&self.env_dir)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            if let Some(ref fp) = fp_lc {
                let low = rel.to_ascii_lowercase();
                if !low.starts_with(fp) && !low.contains(fp) {
                    continue;
                }
            }
            let Some(text) = self.read_text(&file, &overlays) else {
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
                let mut matched_on_line = false;
                for (s, e) in &code_spans {
                    if !find_ident_in_slice(&line[*s..*e], signal).is_empty() {
                        matched_on_line = true;
                        break;
                    }
                }
                if !matched_on_line {
                    continue;
                }

                let (enclosing_type, enclosing_proc) =
                    self.enclosing_type_at(&file, line0 + 1, &text);
                let proc_name = enclosing_proc.map(|p| p.proc_name.clone());

                // Walk backwards up to 18 lines tracking balanced parens to identify the enclosing
                // `SEND_SIGNAL`/`RegisterSignals`/`UnregisterSignal` call (handles long multi-line calls!).
                let enclosing_call = find_enclosing_signal_call(&lines, line_idx);

                if line.contains("SEND_SIGNAL")
                    || line.contains("SEND_GLOBAL_SIGNAL")
                    || line.contains("_SendSignal")
                    || matches!(
                        enclosing_call.as_ref().map(|(k, _)| k.as_str()),
                        Some("SEND_SIGNAL" | "SEND_GLOBAL_SIGNAL" | "_SendSignal")
                    )
                {
                    total_emitters += 1;
                    if emitters.len() < limit {
                        let call_start_l = enclosing_call
                            .as_ref()
                            .map(|(_, l)| *l)
                            .unwrap_or(line_idx);
                        let call_expr = extract_call_starting_at(&lines, call_start_l, "SEND_SIGNAL")
                            .or_else(|| extract_call_starting_at(&lines, call_start_l, "SEND_GLOBAL_SIGNAL"))
                            .or_else(|| extract_call_starting_at(&lines, call_start_l, "_SendSignal"))
                            .unwrap_or_else(|| trimmed.to_owned());
                        emitters.push(json!({
                            "file": rel,
                            "line": line0 + 1,
                            "enclosing_type": enclosing_type,
                            "enclosing_proc": proc_name,
                            "call": call_expr,
                        }));
                    }
                } else if line.contains("UnregisterSignal")
                    || matches!(
                        enclosing_call.as_ref().map(|(k, _)| k.as_str()),
                        Some("UnregisterSignal")
                    )
                {
                    total_unreg += 1;
                    if unregistrations.len() < limit {
                        unregistrations.push(json!({
                            "file": rel,
                            "line": line0 + 1,
                            "enclosing_type": enclosing_type,
                            "enclosing_proc": proc_name,
                            "preview": trimmed,
                        }));
                    }
                } else if line.contains("RegisterSignal")
                    || line.contains("RegisterSignals")
                    || line.contains("PROC_REF(")
                    || line.contains("TYPE_PROC_REF(")
                    || line.contains("GLOBAL_PROC_REF(")
                    || line.contains(".proc/")
                    || matches!(
                        enclosing_call.as_ref().map(|(k, _)| k.as_str()),
                        Some("RegisterSignal" | "RegisterSignals")
                    )
                {
                    total_listeners += 1;
                    if listeners.len() < limit {
                        let handler = extract_handler_from_window(
                            &lines,
                            line_idx,
                            &enclosing_type,
                            self,
                        );
                        listeners.push(json!({
                            "file": rel,
                            "line": line0 + 1,
                            "enclosing_type": enclosing_type,
                            "enclosing_proc": proc_name,
                            "handler": handler,
                            "preview": trimmed,
                        }));
                    }
                } else if other.len() < limit {
                    other.push(json!({
                        "file": rel,
                        "line": line0 + 1,
                        "enclosing_type": enclosing_type,
                        "enclosing_proc": proc_name,
                        "preview": trimmed,
                    }));
                }
            }
        }

        json!({
            "signal": signal,
            "definition": def_info,
            "total_emitters": total_emitters,
            "emitters": emitters,
            "total_listeners": total_listeners,
            "listeners": listeners,
            "total_unregistrations": total_unreg,
            "unregistrations": unregistrations,
            "other": other,
        })
    }

    /// Inspect `AddComponent` / `LoadComponent` / `AddElement` attachments for either
    /// a component/element type OR a host DM type, including named-argument validation
    /// against `Initialize` / `Attach`.
    pub fn component_graph(
        &self,
        raw_type_path: &str,
        file_prefix: Option<&str>,
        limit: usize,
    ) -> Value {
        let norm = if raw_type_path.trim().starts_with('/') {
            raw_type_path.trim().trim_end_matches('/').to_owned()
        } else {
            format!("/{}", raw_type_path.trim().trim_end_matches('/'))
        };
        let overlays = HashMap::new();
        let fp_lc = file_prefix
            .map(|s| s.trim().replace('\\', "/").to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let is_component_or_element =
            norm.starts_with("/datum/component") || norm.starts_with("/datum/element");

        if is_component_or_element {
            let init_proc_name = if norm.starts_with("/datum/element") {
                "Attach"
            } else {
                "Initialize"
            };
            let type_exists = self.tree.find(&norm).is_some();
            let init_params: Vec<String> = self
                .tree
                .find(&norm)
                .and_then(|ty| ty.get_proc(init_proc_name))
                .map(|p| p.get().parameters.iter().map(|pa| pa.name.clone()).collect())
                .unwrap_or_default();
            let init_sig = self
                .tree
                .find(&norm)
                .and_then(|ty| ty.get_proc(init_proc_name))
                .map(|p| {
                    format_proc_signature(&p.ty().path, p.name(), p.get_declaration(), p.get())
                });

            let mut attach_sites = Vec::new();
            let mut total = 0usize;
            for file in self.candidate_source_files(&overlays) {
                let rel = file
                    .strip_prefix(&self.env_dir)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .replace('\\', "/");
                if let Some(ref fp) = fp_lc {
                    let low = rel.to_ascii_lowercase();
                    if !low.starts_with(fp) && !low.contains(fp) {
                        continue;
                    }
                }
                let Some(text) = self.read_text(&file, &overlays) else {
                    continue;
                };
                if !text.contains(&norm) {
                    continue;
                }
                let lines: Vec<&str> = text.lines().collect();
                let mut scan_state = CodeScanState::default();
                for (line_idx, line) in lines.iter().enumerate() {
                    let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                    if !line.contains(&norm) {
                        continue;
                    }
                    let in_code = code_spans
                        .iter()
                        .any(|(s, e)| has_exact_typepath_in_slice(&line[*s..*e], &norm));
                    if !in_code {
                        continue;
                    }
                    // Find either a component/element call on this line OR enclosing multi-line call above.
                    let call_hit = find_component_call_on_line(line, &code_spans)
                        .map(|kw| (kw.to_owned(), line_idx))
                        .or_else(|| find_enclosing_component_call(&lines, line_idx));
                    let Some((call_kind, call_line_idx)) = call_hit else {
                        continue;
                    };
                    let Some(call_snip) = extract_call_starting_at(&lines, call_line_idx, &call_kind)
                    else {
                        continue;
                    };
                    // Ensure `norm` is actually inside the call's argument list (not just a LHS `var/datum/component/...` type!).
                    let Some(open_p) = call_snip.find('(') else {
                        continue;
                    };
                    if !has_exact_typepath_in_slice(&call_snip[open_p + 1..], &norm) {
                        continue;
                    }
                    total += 1;
                    if attach_sites.len() < limit {
                        let (enc_ty, enc_proc) =
                            self.enclosing_type_at(&file, call_line_idx as u32 + 1, &text);
                        let kwargs = extract_named_args_from_call(&call_snip);
                        let unknown_kwargs: Vec<String> = if init_params.is_empty()
                            || matches!(call_kind.as_str(), "GetComponent" | "RemoveElement")
                        {
                            Vec::new()
                        } else {
                            kwargs
                                .iter()
                                .filter(|k| !init_params.iter().any(|p| p == *k))
                                .cloned()
                                .collect()
                        };
                        attach_sites.push(json!({
                            "kind": call_kind,
                            "file": rel,
                            "line": call_line_idx + 1,
                            "host_type": enc_ty,
                            "enclosing_proc": enc_proc.map(|p| p.proc_name.clone()),
                            "call": call_snip,
                            "named_args": kwargs,
                            "unknown_named_args": unknown_kwargs,
                        }));
                    }
                }
            }
            let mut resp = json!({
                "mode": "component_or_element",
                "type_path": norm,
                "type_exists": type_exists,
                "entry_proc": init_proc_name,
                "entry_signature": init_sig,
                "entry_params": init_params,
                "total_sites": total,
                "sites": attach_sites,
            });
            if !type_exists {
                resp["warning"] = json!(format!("DM type '{norm}' was not found in the indexed workspace"));
            }
            return resp;
        }

        // Host type mode: inspect all AddComponent/LoadComponent/AddElement calls inside `norm` and its ancestors.
        let Some(ty) = self.tree.find(&norm) else {
            return json!({ "error": format!("DM type not found: {norm}") });
        };
        let ancestors: HashSet<String> = ty
            .iter_parent_types()
            .filter(|t| !t.is_root() && t.path != "/datum")
            .map(|t| t.path.clone())
            .collect();
        let mut attached = Vec::new();
        let mut candidate_files: HashSet<PathBuf> = HashSet::new();
        for anc in ty.iter_parent_types() {
            if anc.is_root() || anc.path == "/datum" {
                break;
            }
            for tp in anc.procs.values() {
                for pv in &tp.value {
                    if let Some(p) = self.location_path(pv.location) {
                        candidate_files.insert(p.clone());
                    }
                }
            }
        }
        let mut sorted_files: Vec<PathBuf> = candidate_files.into_iter().collect();
        sorted_files.sort();

        for file in sorted_files {
            if attached.len() >= limit {
                break;
            }
            let rel = file
                .strip_prefix(&self.env_dir)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            if let Some(ref fp) = fp_lc {
                let low = rel.to_ascii_lowercase();
                if !low.starts_with(fp) && !low.contains(fp) {
                    continue;
                }
            }
            let Some(text) = self.read_text(&file, &overlays) else {
                continue;
            };
            if !text.contains("AddComponent")
                && !text.contains("LoadComponent")
                && !text.contains("AddElement")
            {
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            let mut scan_state = CodeScanState::default();
            for (line_idx, line) in lines.iter().enumerate() {
                let line0 = line_idx as u32;
                let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                let trimmed = line.trim_start();
                // Never match proc declarations like `/datum/proc/_AddComponent(...)` or `/datum/proc/AddElementTrait(...)`.
                if trimmed.starts_with('/')
                    || trimmed.starts_with("proc/")
                    || trimmed.starts_with("verb/")
                    || trimmed.starts_with("#define")
                {
                    continue;
                }
                let Some(kw) = find_host_attach_call_on_line(line, &code_spans) else {
                    continue;
                };
                let (enc_ty, enc_proc) = self.enclosing_type_at(&file, line0 + 1, &text);
                if !ancestors.contains(&enc_ty) {
                    continue;
                }
                let call_snip = extract_call_starting_at(&lines, line_idx, kw)
                    .unwrap_or_else(|| line.trim().to_owned());
                let target_type = extract_first_typepath_arg(&call_snip);
                let init_sig = target_type.as_deref().and_then(|tp| {
                    let init_name = if tp.starts_with("/datum/element") {
                        "Attach"
                    } else {
                        "Initialize"
                    };
                    let t = self.tree.find(tp)?;
                    let p = t.get_proc(init_name)?;
                    Some(format_proc_signature(&p.ty().path, p.name(), p.get_declaration(), p.get()))
                });
                attached.push(json!({
                    "kind": kw,
                    "target_type": target_type,
                    "target_init_signature": init_sig,
                    "declared_on": enc_ty,
                    "enclosing_proc": enc_proc.map(|p| p.proc_name.clone()),
                    "file": rel,
                    "line": line0 + 1,
                    "call": call_snip,
                }));
                if attached.len() >= limit {
                    break;
                }
            }
        }

        json!({
            "mode": "host_type",
            "type_path": norm,
            "attached_count": attached.len(),
            "attachments": attached,
        })
    }

    /// Map a DM type (e.g. `/obj/machinery/power/apc`) OR TGUI interface name (e.g. `Apc`)
    /// bidirectionally between DM (`ui_interact`/`tgui_interact`, `ui_data`/`tgui_data`,
    /// `ui_static_data`/`tgui_static_data`, `ui_act`/`tgui_act`) and
    /// `tgui/packages/tgui/interfaces/{Name.{tsx,jsx},Name/index.{tsx,jsx}}`
    /// (including `act("...")` cross-validation).
    pub fn tgui_map(&self, query: &str, limit: usize) -> Value {
        let q = query.trim();
        let overlays = HashMap::new();
        let mut dm_types: Vec<String> = Vec::new();
        let mut interface_names: Vec<String> = Vec::new();

        if q.starts_with('/') {
            dm_types.push(q.trim_end_matches('/').to_owned());
        } else {
            let clean = q
                .strip_suffix(".tsx")
                .or_else(|| q.strip_suffix(".jsx"))
                .unwrap_or(q);
            interface_names.push(clean.to_owned());
        }

        let mut dm_bindings = Vec::new();

        // If queried by DM type path, inspect its TGUI hooks (both `ui_*` and `tgui_*`)
        // and discover interface name(s) + actions (including subtypes & helper procs!).
        for tp in &dm_types {
            let Some(ty) = self.tree.find(tp) else {
                continue;
            };
            let mut hooks = serde_json::Map::new();
            let mut dm_actions = Vec::new();
            let mut delegates_actions = false;
            // Check type-level interface name vars (e.g. `/obj/machinery/computer/cargo` sets `var/interface_type = "Cargo"`).
            for iface_var in ["interface_type", "tgui_interface", "ui_interface"] {
                if let Some(v) = ty.get_value(iface_var) {
                    if let Some(Constant::String(s)) = &v.constant {
                        let iv = s.as_str().trim();
                        if !iv.is_empty() && !interface_names.iter().any(|x| x.eq_ignore_ascii_case(iv)) {
                            interface_names.push(iv.to_owned());
                        }
                    }
                }
            }
            for hook_name in [
                "ui_interact",
                "tgui_interact",
                "ui_data",
                "tgui_data",
                "ui_static_data",
                "tgui_static_data",
                "ui_act",
                "tgui_act",
                "ui_state",
                "tgui_state",
                "ui_status",
                "tgui_status",
                "ui_assets",
                "tgui_assets",
            ] {
                if let Some(pr) = ty.get_proc(hook_name) {
                    if let Some(p) = self.location_path(pr.location) {
                        let rel = p
                            .strip_prefix(&self.env_dir)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .replace('\\', "/");
                        hooks.insert(
                            hook_name.to_owned(),
                            json!({
                                "owner": pr.ty().path,
                                "file": rel,
                                "line": pr.location.line,
                                "signature": format_proc_signature(&pr.ty().path, pr.name(), pr.get_declaration(), pr.get()),
                            }),
                        );
                        if hook_name == "ui_interact" || hook_name == "tgui_interact" {
                            if let Some(src) = self.read_proc_source_slice(p, pr.location.line, &overlays) {
                                for iface in extract_tgui_interfaces_from_dm(&src) {
                                    if !interface_names.iter().any(|x| x.eq_ignore_ascii_case(&iface)) {
                                        interface_names.push(iface);
                                    }
                                }
                            }
                        } else if hook_name == "ui_act" || hook_name == "tgui_act" {
                            if let Some(src) = self.read_proc_source_slice(p, pr.location.line, &overlays) {
                                if dm_ui_act_delegates_dynamically(&src) {
                                    delegates_actions = true;
                                }
                            }
                            for act in self.collect_dm_tgui_actions(ty, hook_name, &overlays) {
                                if !dm_actions.iter().any(|a| a == &act) {
                                    dm_actions.push(act);
                                }
                            }
                        }
                    }
                }
            }
            dm_bindings.push(json!({
                "type_path": tp,
                "hooks": hooks,
                "dm_ui_act_actions": dm_actions,
                "delegates_actions": delegates_actions,
            }));
        }

        // If queried by interface name, first check DM types declaring `var/interface_type = "<Interface>"`
        // (e.g. `/obj/machinery/computer/cargo` with `interface_type = "Cargo"`), then scan `ui_interact` calls.
        if dm_types.is_empty() && !interface_names.is_empty() {
            let want_iface = &interface_names[0];
            let mut bound_types: HashSet<String> = HashSet::new();
            for ty in self.tree.iter_types() {
                if ty.is_root() {
                    continue;
                }
                if dm_bindings.len() >= limit {
                    break;
                }
                let matches_var = ["interface_type", "tgui_interface", "ui_interface"]
                    .iter()
                    .any(|vn| {
                        ty.vars.get(*vn).is_some_and(|tv| {
                            matches!(&tv.value.constant, Some(Constant::String(s)) if s.as_str() == want_iface)
                        })
                    });
                if !matches_var
                    || (ty.get_proc("ui_interact").is_none() && ty.get_proc("tgui_interact").is_none())
                {
                    continue;
                }
                if !bound_types.insert(ty.path.clone()) {
                    continue;
                }
                let mut dm_actions = Vec::new();
                let mut delegates = false;
                for hook in ["ui_act", "tgui_act"] {
                    if let Some(pr) = ty.get_proc(hook) {
                        if let Some(p) = self.location_path(pr.location) {
                            if let Some(src) = self.read_proc_source_slice(p, pr.location.line, &overlays) {
                                if dm_ui_act_delegates_dynamically(&src) {
                                    delegates = true;
                                }
                            }
                        }
                    }
                    for act in self.collect_dm_tgui_actions(ty, hook, &overlays) {
                        if !dm_actions.iter().any(|a| a == &act) {
                            dm_actions.push(act);
                        }
                    }
                }
                let loc = self.canonical_type_location(ty);
                let rel = self
                    .location_path(loc)
                    .map(|p| {
                        p.strip_prefix(&self.env_dir)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .replace('\\', "/")
                    });
                dm_bindings.push(json!({
                    "type_path": ty.path,
                    "ui_interact_file": rel,
                    "ui_interact_line": loc.line,
                    "dm_ui_act_actions": dm_actions,
                    "delegates_actions": delegates,
                }));
            }

            let needle = format!("\"{}\"", want_iface);
            for file in self.candidate_source_files(&overlays) {
                if dm_bindings.len() >= limit {
                    break;
                }
                let Some(text) = self.read_text(&file, &overlays) else {
                    continue;
                };
                if !text.contains(&needle) {
                    continue;
                }
                let rel = file
                    .strip_prefix(&self.env_dir)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .replace('\\', "/");
                let mut scan_state = CodeScanState::default();
                for (line_idx, line) in text.lines().enumerate() {
                    let was_block_comment = scan_state.block_comment_depth > 0;
                    let code_spans = scan_code_spans_stateful(line, &mut scan_state);
                    // Skip commented-out lines (`//`, `///`, `/* ... */`)!
                    if was_block_comment || code_spans.is_empty() {
                        continue;
                    }
                    let code_before_line_comment = strip_line_comment_outside_strings(line);
                    if !code_before_line_comment.contains(&needle) {
                        continue;
                    }
                    // Exclude modal dialog helpers & icon maps (`tgui_input_list`, `tgui_alert`, `tgui_icons`).
                    if code_before_line_comment.contains("tgui_input_")
                        || code_before_line_comment.contains("tgui_alert")
                        || code_before_line_comment.contains("tgui_icons")
                    {
                        continue;
                    }
                    let (enc_ty, enc_proc) = self.enclosing_type_at(&file, line_idx as u32 + 1, &text);
                    if enc_ty.is_empty() && enc_proc.is_none() {
                        continue;
                    }
                    let is_ui_proc = enc_proc.is_some_and(|p| {
                        p.proc_name == "ui_interact" || p.proc_name == "tgui_interact"
                    });
                    if is_ui_proc
                        || code_before_line_comment.contains("ui = new")
                        || code_before_line_comment.contains("new(user")
                    {
                        if !enc_ty.is_empty() && !bound_types.insert(enc_ty.clone()) {
                            continue;
                        }
                        let mut dm_actions = Vec::new();
                        let mut delegates = false;
                        if let Some(t) = self.tree.find(&enc_ty) {
                            for hook in ["ui_act", "tgui_act"] {
                                if let Some(pr) = t.get_proc(hook) {
                                    if let Some(p) = self.location_path(pr.location) {
                                        if let Some(src) = self.read_proc_source_slice(p, pr.location.line, &overlays) {
                                            if dm_ui_act_delegates_dynamically(&src) {
                                                delegates = true;
                                            }
                                        }
                                    }
                                }
                                for act in self.collect_dm_tgui_actions(t, hook, &overlays) {
                                    if !dm_actions.iter().any(|a| a == &act) {
                                        dm_actions.push(act);
                                    }
                                }
                            }
                        }
                        dm_bindings.push(json!({
                            "type_path": enc_ty,
                            "ui_interact_file": rel,
                            "ui_interact_line": line_idx + 1,
                            "dm_ui_act_actions": dm_actions,
                            "delegates_actions": delegates,
                        }));
                        break;
                    }
                }
            }
        }

        // Locate matching TSX/JSX files under `tgui/packages/tgui/interfaces/`:
        // supports BOTH single files (`interfaces/Apc.jsx`) AND directory interfaces (`interfaces/AirAlarm/index.tsx` + subcomponents)!
        let mut frontend_files = Vec::new();
        let iface_dir = self.env_dir.join("tgui/packages/tgui/interfaces");
        if iface_dir.is_dir() && !interface_names.is_empty() {
            let mut all_tsx = Vec::new();
            collect_tsx_files(&iface_dir, &mut all_tsx);
            let dm_act_set: HashSet<String> = dm_bindings
                .iter()
                .filter_map(|b| b.get("dm_ui_act_actions").and_then(Value::as_array))
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();

            let any_delegates = dm_bindings
                .iter()
                .any(|b| b.get("delegates_actions").and_then(Value::as_bool) == Some(true));

            for want in &interface_names {
                let want_lc = want.to_ascii_lowercase();
                // 1. Check directory-based interface `interfaces/<Want>/...`
                let mut dir_matches: Vec<&PathBuf> = all_tsx
                    .iter()
                    .filter(|p| {
                        p.strip_prefix(&iface_dir)
                            .ok()
                            .and_then(|rel| rel.components().next())
                            .and_then(|c| c.as_os_str().to_str())
                            .is_some_and(|top| {
                                top.eq_ignore_ascii_case(&want_lc)
                                    && iface_dir.join(top).is_dir()
                            })
                    })
                    .collect();
                // Sort shallowest first so `interfaces/<Want>/index.tsx` always beats nested `Sub/index.tsx`!
                dir_matches.sort_by_key(|p| (p.components().count(), p.to_path_buf()));

                if !dir_matches.is_empty() {
                    let mut entry_file = dir_matches[0].clone();
                    for p in &dir_matches {
                        if p.file_stem()
                            .and_then(|s| s.to_str())
                            .is_some_and(|s| s.eq_ignore_ascii_case("index"))
                        {
                            entry_file = (*p).clone();
                            break;
                        }
                    }
                    let mut tsx_actions = Vec::new();
                    let mut dynamic_actions = Vec::new();
                    let mut subfiles = Vec::new();
                    for p in &dir_matches {
                        let rel = p
                            .strip_prefix(&self.env_dir)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .replace('\\', "/");
                        subfiles.push(rel);
                        let tsx_text = std::fs::read_to_string(p).unwrap_or_default();
                        let (statics, dynamics) = extract_tsx_act_calls_detailed(&tsx_text);
                        for a in statics {
                            if !tsx_actions.iter().any(|x| x == &a) {
                                tsx_actions.push(a);
                            }
                        }
                        for d in dynamics {
                            if !dynamic_actions.iter().any(|x| x == &d) {
                                dynamic_actions.push(d);
                            }
                        }
                    }
                    let rel_entry = entry_file
                        .strip_prefix(&self.env_dir)
                        .unwrap_or(&entry_file)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let missing_in_dm: Vec<String> = if dm_act_set.is_empty() || any_delegates {
                        Vec::new()
                    } else {
                        tsx_actions
                            .iter()
                            .filter(|a| !dm_act_set.contains(*a))
                            .cloned()
                            .collect()
                    };
                    frontend_files.push(json!({
                        "interface": want,
                        "file": rel_entry,
                        "files": subfiles,
                        "tsx_act_calls": tsx_actions,
                        "dynamic_act_calls": dynamic_actions,
                        "delegates_actions": any_delegates,
                        "unmatched_in_dm_ui_act": missing_in_dm,
                    }));
                    continue;
                }

                // 2. Single-file interface `interfaces/<Want>.{tsx,jsx}`
                for path in &all_tsx {
                    let is_top_level = path.parent() == Some(iface_dir.as_path());
                    if !is_top_level {
                        continue;
                    }
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if stem == want_lc {
                        let rel = path
                            .strip_prefix(&self.env_dir)
                            .unwrap_or(path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        let tsx_text = std::fs::read_to_string(path).unwrap_or_default();
                        let (tsx_actions, dynamic_actions) = extract_tsx_act_calls_detailed(&tsx_text);
                        let missing_in_dm: Vec<String> = if dm_act_set.is_empty() || any_delegates {
                            Vec::new()
                        } else {
                            tsx_actions
                                .iter()
                                .filter(|a| !dm_act_set.contains(*a))
                                .cloned()
                                .collect()
                        };
                        frontend_files.push(json!({
                            "interface": want,
                            "file": rel,
                            "tsx_act_calls": tsx_actions,
                            "dynamic_act_calls": dynamic_actions,
                            "delegates_actions": any_delegates,
                            "unmatched_in_dm_ui_act": missing_in_dm,
                        }));
                    }
                }
            }
        }

        json!({
            "query": q,
            "interfaces": interface_names,
            "dm_bindings": dm_bindings,
            "frontend_files": frontend_files,
        })
    }

    /// Collect all DM action strings handled by `hook_name` (`ui_act` / `tgui_act`) on `ty`,
    /// including subtypes overriding `hook_name` and 1-hop helper procs delegated from `hook_name`
    /// (e.g. `handle_ui_act(action, params)`).
    fn collect_dm_tgui_actions(
        &self,
        ty: TypeRef<'_>,
        hook_name: &str,
        overlays: &HashMap<PathBuf, String>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let mut scanned_procs: HashSet<(String, String)> = HashSet::new();

        let mut scan_proc_body = |owner_ty: TypeRef<'_>, pname: &str, out: &mut Vec<String>| {
            if !scanned_procs.insert((owner_ty.path.clone(), pname.to_owned())) {
                return None;
            }
            let pr = owner_ty.get_proc(pname)?;
            let p = self.location_path(pr.location)?;
            let src = self.read_proc_source_slice(p, pr.location.line, overlays)?;
            for act in extract_dm_ui_act_actions(&src) {
                if !out.iter().any(|x| x == &act) {
                    out.push(act);
                }
            }
            Some(src)
        };

        // 1. Scan `ty`'s own (or inherited) `ui_act`/`tgui_act` and any 1-hop helper proc receiving `action`.
        if let Some(src) = scan_proc_body(ty, hook_name, &mut out) {
            for helper in extract_delegated_action_helpers(&src) {
                let _ = scan_proc_body(ty, &helper, &mut out);
            }
        }

        // 2. Scan descendant subtypes that override `ui_act`/`tgui_act` (e.g. `SpaceHeater`, `Telecomms`).
        let prefix = format!("{}/", ty.path);
        for sub in self.tree.iter_types() {
            if sub.path.starts_with(&prefix) && sub.procs.contains_key(hook_name) {
                if let Some(src) = scan_proc_body(sub, hook_name, &mut out) {
                    for helper in extract_delegated_action_helpers(&src) {
                        let _ = scan_proc_body(sub, &helper, &mut out);
                    }
                }
            }
        }

        out
    }

    fn read_proc_source_slice(
        &self,
        path: &Path,
        start_line1: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<String> {
        let text = self.read_text(path, overlays)?;
        let pr = self.proc_at(path, start_line1)?;
        let lines: Vec<&str> = text.lines().collect();
        let start = (pr.start_line as usize).saturating_sub(1).min(lines.len());
        let end = (pr.end_line as usize).min(lines.len()).max((start + 1).min(lines.len()));
        Some(lines[start..end].join("\n"))
    }
}

fn is_dm_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "return"
            | "if"
            | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "var"
            | "proc"
            | "verb"
            | "new"
            | "del"
            | "in"
            | "to"
            | "as"
            | "set"
            | "try"
            | "catch"
            | "throw"
            | "break"
            | "continue"
            | "goto"
            | "spawn"
            | "sleep"
            | "const"
            | "static"
            | "tmp"
            | "global"
            | "final"
            | "src"
            | "usr"
            | "null"
            | "args"
            | "world"
            | "caller"
            | "callee"
            | "TRUE"
            | "FALSE"
    )
}

fn is_named_arg_or_list_key(
    line: &str,
    abs_byte: usize,
    after_idx: usize,
    in_proc: bool,
) -> bool {
    let after = line[after_idx..].trim_start();
    if !after.starts_with('=') || after.starts_with("==") {
        return false;
    }
    let before = line[..abs_byte].trim_end();
    if before.ends_with('(') || before.ends_with(',') {
        return true;
    }
    // Multi-line `list(\n\tpower = 1,\n)` or `foo(\n\tpower = 1,\n)` inside a proc body:
    // real assignment statements never end with a trailing comma or unmatched `)`.
    if in_proc && before.is_empty() {
        let trimmed = line.split("//").next().unwrap_or(line).trim_end();
        if trimmed.ends_with(',') || trimmed.ends_with(')') {
            return true;
        }
    }
    false
}

fn extract_component_type_at_call(line: &str, col0: usize) -> Option<String> {
    let pos = char_col_to_byte(line, col0).min(line.len());
    let bytes = line.as_bytes();
    let mut depth = 0i32;
    let mut i = pos;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                if depth == 0 {
                    let after = line[i + 1..].trim_start();
                    let after = after.strip_prefix("list(").unwrap_or(after).trim_start();
                    if after.starts_with('/') {
                        let end = after
                            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '/')
                            .unwrap_or(after.len());
                        let tp = after[..end].trim_end_matches('/');
                        if !tp.is_empty() {
                            return Some(tp.to_owned());
                        }
                    }
                    return None;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn is_dm_var_modifier_prefix(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    let end = bytes.len();
    if end == 0 {
        return false;
    }
    let mut start = end;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let word = &prefix[start..end];
    if !matches!(word, "var" | "const" | "static" | "tmp" | "global" | "list" | "alist") {
        return false;
    }
    start == 0 || !is_ident_byte(bytes[start - 1])
}

fn dm_ui_act_delegates_dynamically(src: &str) -> bool {
    for line in src.lines() {
        let code = strip_line_comment_outside_strings(line);
        if code.contains("middleware")
            || code.contains("action_handlers")
            || code.contains("tgui_act(")
            || code.contains(".ui_act(")
            || code.contains("call(")
        {
            return true;
        }
    }
    false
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

fn find_overlay_proc_signature(
    text: &str,
    owner_type: Option<&str>,
    proc_name: &str,
    active_param: usize,
) -> Option<Value> {
    let needle = format!("/{proc_name}(");
    for line in text.lines() {
        // NEVER match indented call statements like `\tto_chat(user, ...)` as proc headers!
        // Only match top-level proc declarations (column 0 `/` or `proc/`/`verb/`).
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let tr = strip_line_comment_outside_strings(line).trim();
        if tr.starts_with('#') || tr.is_empty() {
            continue;
        }
        let matches_header = if tr.starts_with('/') {
            let Some(pos) = tr.find(&needle) else {
                continue;
            };
            let prefix = &tr[..pos];
            let declared_owner = prefix
                .strip_suffix("/proc")
                .or_else(|| prefix.strip_suffix("/verb"))
                .unwrap_or(prefix);
            owner_type.is_none_or(|want| declared_owner == want || declared_owner.is_empty())
        } else if tr.starts_with("proc/") || tr.starts_with("verb/") {
            tr.contains(&needle)
        } else {
            false
        };
        if !matches_header {
            continue;
        }
        let open = tr.find('(')?;
        let close = tr.rfind(')')?;
        if close < open {
            continue;
        }
        let params_raw = tr[open + 1..close].trim();
        let params: Vec<Value> = if params_raw.is_empty() {
            Vec::new()
        } else {
            split_top_level_commas(params_raw)
                .into_iter()
                .map(|p| json!({ "label": p }))
                .collect()
        };
        let active = if params.is_empty() {
            0
        } else {
            active_param.min(params.len() - 1)
        };
        return Some(json!({
            "signatures": [{
                "label": tr[..=close],
                "parameters": params,
            }],
            "activeSignature": 0,
            "activeParameter": active
        }));
    }
    None
}

fn has_exact_typepath_in_slice(slice: &str, type_path: &str) -> bool {
    let bytes = slice.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = slice[from..].find(type_path) {
        let start = from + rel;
        let end = start + type_path.len();
        let left_ok = start == 0 || !is_path_byte(bytes[start - 1]);
        let right_ok = end >= bytes.len() || !is_path_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        from = start + 1;
    }
    false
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

fn find_component_call_on_line(line: &str, code_spans: &[(usize, usize)]) -> Option<&'static str> {
    for kw in [
        "AddComponent",
        "LoadComponent",
        "AddElement",
        "RemoveElement",
        "GetComponent",
    ] {
        if code_spans
            .iter()
            .any(|(s, e)| has_call_ident_in_slice(&line[*s..*e], kw))
        {
            return Some(kw);
        }
    }
    None
}

fn find_host_attach_call_on_line(line: &str, code_spans: &[(usize, usize)]) -> Option<&'static str> {
    for kw in ["AddComponent", "LoadComponent", "AddElement"] {
        if code_spans
            .iter()
            .any(|(s, e)| has_call_ident_in_slice(&line[*s..*e], kw))
        {
            return Some(kw);
        }
    }
    None
}

fn find_enclosing_call_matching(
    lines: &[&str],
    line_idx: usize,
    candidates: &[&str],
) -> Option<(String, usize)> {
    // Walk backwards up to 18 lines tracking unbalanced `(` depth.
    let start_l = line_idx.saturating_sub(18);
    let mut depth = 0i32;
    for l in (start_l..=line_idx).rev() {
        let clean = strip_line_comment_outside_strings(lines[l]);
        let bytes = clean.as_bytes();
        let mut i = bytes.len();
        while i > 0 {
            i -= 1;
            match bytes[i] {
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
                        // Enclosing outer paren wasn't a target call (e.g. `list(` inside `RegisterSignals(`);
                        // keep walking out to the outer enclosing call!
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

fn find_enclosing_signal_call(lines: &[&str], line_idx: usize) -> Option<(String, usize)> {
    find_enclosing_call_matching(
        lines,
        line_idx,
        &[
            "SEND_SIGNAL",
            "SEND_GLOBAL_SIGNAL",
            "_SendSignal",
            "RegisterSignal",
            "RegisterSignals",
            "UnregisterSignal",
        ],
    )
}

fn find_enclosing_component_call(lines: &[&str], line_idx: usize) -> Option<(String, usize)> {
    find_enclosing_call_matching(
        lines,
        line_idx,
        &[
            "AddComponent",
            "LoadComponent",
            "AddElement",
            "RemoveElement",
            "GetComponent",
        ],
    )
}

fn strip_line_comment_outside_strings(line: &str) -> &str {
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

/// Extract a full call expression starting ON `start_line_idx` (never looking backward into
/// previous lines, preventing adjacent calls within 2 lines from corrupting each other!).
fn extract_call_starting_at(lines: &[&str], start_line_idx: usize, call_name: &str) -> Option<String> {
    let end_l = (start_line_idx + 16).min(lines.len());
    let joined = lines[start_line_idx..end_l]
        .iter()
        .map(|l| {
            strip_line_comment_outside_strings(l)
                .trim()
                .trim_end_matches('\\')
                .trim()
        })
        .collect::<Vec<_>>()
        .join(" ");
    // Find exact word-boundary match of `call_name(`.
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

fn extract_handler_from_window(
    lines: &[&str],
    line_idx: usize,
    enclosing_type: &str,
    index: &WorkspaceIndex,
) -> Option<Value> {
    let end_l = (line_idx + 8).min(lines.len());
    for l in &lines[line_idx..end_l] {
        for needle in ["TYPE_PROC_REF(", "PROC_REF(", "GLOBAL_PROC_REF(", ".proc/"] {
            if let Some(pos) = l.find(needle) {
                let after = &l[pos + needle.len()..];
                let (owner_ty, proc_name) = match needle {
                    "TYPE_PROC_REF(" => {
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
                    "PROC_REF(" => {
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
                let ty_ref = if owner_ty.is_empty() {
                    Some(index.tree.root())
                } else {
                    index.tree.find(&owner_ty)
                };
                let sig = ty_ref.and_then(|t| t.get_proc(&proc_name)).map(|pr| {
                    format_proc_signature(&pr.ty().path, pr.name(), pr.get_declaration(), pr.get())
                });
                let loc = ty_ref
                    .and_then(|t| t.get_proc(&proc_name))
                    .and_then(|pr| {
                        let p = index.location_path(pr.location)?;
                        Some(format!(
                            "{}:{}",
                            p.strip_prefix(&index.env_dir)
                                .unwrap_or(p)
                                .to_string_lossy()
                                .replace('\\', "/"),
                            pr.location.line
                        ))
                    });
                return Some(json!({
                    "owner": owner_ty,
                    "proc": proc_name,
                    "signature": sig,
                    "location": loc,
                }));
            }
        }
    }
    None
}

fn extract_named_args_from_call(call: &str) -> Vec<String> {
    let Some(open) = call.find('(') else {
        return Vec::new();
    };
    let inner = call[open + 1..].trim_end_matches(')');
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut start = 0usize;
    let bytes = inner.as_bytes();
    let mut parts = Vec::new();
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
                parts.push(inner[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < inner.len() {
        parts.push(inner[start..].trim());
    }
    for part in parts.into_iter().skip(1) {
        if let Some((lhs, rhs)) = part.split_once('=') {
            if !rhs.starts_with('=') {
                let name = lhs.trim();
                if !name.is_empty()
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    out.push(name.to_owned());
                }
            }
        }
    }
    out
}

fn extract_first_typepath_arg(call: &str) -> Option<String> {
    let open = call.find('(')?;
    let first = call[open + 1..].split([',', ')']).next()?.trim();
    if first.starts_with('/') {
        let end = first
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '/')
            .unwrap_or(first.len());
        Some(first[..end].trim_end_matches('/').to_owned())
    } else {
        None
    }
}

fn extract_tgui_interfaces_from_dm(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in src.lines() {
        if !line.contains("new(") && !line.contains("tgui") {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                let start = i + 1;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                }
                if i < bytes.len() {
                    let s = &line[start..i];
                    if !s.is_empty()
                        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        && s.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                        && !out.iter().any(|x| x == s)
                    {
                        out.push(s.to_owned());
                    }
                }
            }
            i += 1;
        }
    }
    out
}

fn extract_dm_ui_act_actions(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in src.lines() {
        let code = strip_line_comment_outside_strings(line);
        let trimmed = code.trim();
        // Pattern 1: `switch(action)` cases: `if("foo")` or `if("foo", "bar")`
        if trimmed.starts_with("if(\"") || trimmed.starts_with("if (\"") {
            let mut rest = trimmed;
            while let Some(q1) = rest.find('"') {
                rest = &rest[q1 + 1..];
                let Some(q2) = rest.find('"') else {
                    break;
                };
                let act = &rest[..q2];
                if !act.is_empty() && !out.iter().any(|x| x == act) {
                    out.push(act.to_owned());
                }
                rest = &rest[q2 + 1..];
            }
        }
        // Pattern 2: `if(action == "foo")` / `else if(action == "bar")`
        if trimmed.contains("action") && trimmed.contains("==") {
            let mut search = trimmed;
            while let Some(eq_pos) = search.find("==") {
                let after = search[eq_pos + 2..].trim_start();
                if let Some(rest) = after.strip_prefix('"') {
                    if let Some(q2) = rest.find('"') {
                        let act = &rest[..q2];
                        if !act.is_empty() && !out.iter().any(|x| x == act) {
                            out.push(act.to_owned());
                        }
                    }
                }
                search = &search[eq_pos + 2..];
            }
        }
    }
    out
}

fn extract_delegated_action_helpers(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in src.lines() {
        let code = strip_line_comment_outside_strings(line);
        let bytes = code.as_bytes();
        let mut search = 0usize;
        while let Some(rel) = code[search..].find('(') {
            let open = search + rel;
            let after = &code[open + 1..];
            if after.trim_start().starts_with("action") {
                let mut end = open;
                while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                    end -= 1;
                }
                let mut start = end;
                while start > 0 && is_ident_byte(bytes[start - 1]) {
                    start -= 1;
                }
                let name = &code[start..end];
                if !name.is_empty()
                    && !matches!(name, "switch" | "if" | "else" | "list")
                    && !out.iter().any(|x| x == name)
                {
                    out.push(name.to_owned());
                }
            }
            search = open + 1;
        }
    }
    out
}

fn extract_tsx_act_calls_detailed(tsx: &str) -> (Vec<String>, Vec<String>) {
    let mut statics = Vec::new();
    let mut dynamics = Vec::new();
    let bytes = tsx.as_bytes();
    let mut search = 0usize;
    while let Some(rel) = tsx[search..].find("act(") {
        let pos = search + rel;
        let left_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
        search = pos + 4;
        if !left_ok {
            continue;
        }
        // Extract first argument of `act(...)` (up to 240 bytes to span multi-line ternaries)
        let rest = &tsx[pos + 4..];
        let mut depth = 0usize;
        let mut in_quote: Option<u8> = None;
        let mut end = rest.len().min(240);
        for (idx, &b) in rest.as_bytes().iter().enumerate().take(240) {
            if let Some(q) = in_quote {
                if b == q && (idx == 0 || rest.as_bytes()[idx - 1] != b'\\') {
                    in_quote = None;
                }
                continue;
            }
            match b {
                b'\'' | b'"' | b'`' => in_quote = Some(b),
                b'(' | b'[' | b'{' => depth += 1,
                b')' if depth == 0 => {
                    end = idx;
                    break;
                }
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    end = idx;
                    break;
                }
                _ => {}
            }
        }
        let arg0 = rest[..end].trim();
        if arg0.is_empty() {
            continue;
        }
        if (arg0.starts_with('\'') && arg0.ends_with('\''))
            || (arg0.starts_with('"') && arg0.ends_with('"'))
        {
            let inner = &arg0[1..arg0.len() - 1];
            if !inner.is_empty() && !statics.iter().any(|x| x == inner) {
                statics.push(inner.to_owned());
            }
        } else if let Some(q_idx) = arg0.find('?') {
            // Static ternary branches: `act(timing ? 'stop' : 'start')`
            let mut extracted_any = false;
            if let Some((b1, b2)) = arg0[q_idx + 1..].split_once(':') {
                for branch in [b1.trim(), b2.trim()] {
                    if (branch.starts_with('\'') && branch.ends_with('\''))
                        || (branch.starts_with('"') && branch.ends_with('"'))
                    {
                        let inner = &branch[1..branch.len() - 1];
                        if !inner.is_empty() && !statics.iter().any(|x| x == inner) {
                            statics.push(inner.to_owned());
                        }
                        extracted_any = true;
                    }
                }
            }
            if !extracted_any && !dynamics.iter().any(|x| x == arg0) {
                dynamics.push(arg0.to_owned());
            }
        } else if !dynamics.iter().any(|x| x == arg0) {
            dynamics.push(arg0.to_owned());
        }
    }
    (statics, dynamics)
}

fn collect_tsx_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_tsx_files(&p, out);
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "tsx" | "jsx" | "ts"))
        {
            out.push(p);
        }
    }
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

    #[test]
    fn multiline_strings_and_type_scoped_rename_never_corrupt_prose_or_unrelated_types() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("scoped_rename.dme");
        let source = concat!(
            "/datum/cleaner/proc/clean(target)\n",
            "    var/desc = {\"\n",
            "        You clean the floor cleanly.\n",
            "    \"}\n",
            "    var/cont = \"First line \\\n",
            "        still clean inside string\"\n",
            "    /* outer /* nested clean */ still comment clean */\n",
            "    var/interp = \"[target ? \"clean\" : clean(null)]\"\n",
            "    return \"[desc][cont][interp]\"\n",
            "/datum/cleaner/sub\n",
            "    parent_type = /datum/cleaner\n",
            "/datum/cleaner/sub/clean(target)\n",
            "    return ..()\n",
            "/obj/mop\n",
            "    var/clean = TRUE\n",
            "/obj/mop/proc/use_mop(datum/cleaner/C)\n",
            "    var/clean = 0\n",
            "    clean += 1\n",
            "    C.clean(src)\n",
            "    src.clean = FALSE\n",
        );
        fs::write(&dme, source).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();

        // Position at `/datum/cleaner/proc/clean` (line 0, col 20)
        let plan = idx.rename_filtered(
            &dme,
            0,
            20,
            "scrub",
            &ReferenceFilter {
                strict_for_rename: true,
                ..Default::default()
            },
            &HashMap::new(),
        );
        let edits = plan["changes"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .as_array()
            .unwrap();
        let edited_lines: Vec<u64> = edits
            .iter()
            .map(|e| e["range"]["start"]["line"].as_u64().unwrap())
            .collect();
        // Should edit:
        // - line 0: `/datum/cleaner/proc/clean`
        // - line 7: `clean(null)` inside interpolation (NOT the `"clean"` string literal!)
        // - line 11: `/datum/cleaner/sub/clean`
        // - line 18: `C.clean(src)`
        // Must NOT edit:
        // - line 2 (multiline `{"..."}` prose)
        // - line 5 (`\`-continued string prose)
        // - line 6 (nested block comment)
        // - line 14 (`/obj/mop/var/clean`)
        // - line 16/17 (local `var/clean`)
        // - line 19 (`src.clean` on `/obj/mop`)
        assert_eq!(edited_lines, vec![0, 7, 11, 18], "unexpected rename edits: {edits:#?}");
    }

    #[test]
    fn ss13_navigation_and_signal_component_tgui_graphs() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("ss13_nav.dme");
        let tsx_dir = dir.path().join("tgui/packages/tgui/interfaces");
        fs::create_dir_all(&tsx_dir).unwrap();
        fs::write(
            tsx_dir.join("PowerConsole.tsx"),
            r#"
export const PowerConsole = () => {
    const { data, act } = useBackend();
    return <Button onClick={() => { act('toggle_power'); act('ghost_action'); }}>{data.status}</Button>;
};
"#,
        )
        .unwrap();

        let source = concat!(
            "#define COMSIG_POWER_CHANGED \"power_changed\"\n",
            "#define PROC_REF(X) (.proc/##X)\n",
            "#define TYPE_PROC_REF(TYPE, X) (##TYPE.proc/##X)\n",
            "#define SEND_SIGNAL(target, sigtype, arguments...) target._SendSignal(sigtype, list(target, ##arguments))\n",
            "#define RegisterSignal(target, sigtype, proc_to_call) target._RegisterSignal(sigtype, proc_to_call)\n",
            "#define AddComponent(new_type, arguments...) _AddComponent(list(new_type, ##arguments))\n",
            "#define TEMP_LIMIT 42\n",
            "/datum/component/shield/proc/Initialize(cooldown_time = 10, max_hp = 100)\n",
            "    return cooldown_time + max_hp\n",
            "/obj/machinery/power_console\n",
            "/obj/machinery/power_console/proc/boot()\n",
            "    return TEMP_LIMIT\n",
            "#undef TEMP_LIMIT\n",
            "/obj/machinery/power_console/proc/setup(obj/machinery/power_console/who)\n",
            "    who.AddComponent(/datum/component/shield, cooldown_time = 25, bogus_arg = 1)\n",
            "    RegisterSignal(src, COMSIG_POWER_CHANGED, PROC_REF(on_power))\n",
            "    SEND_SIGNAL(src, COMSIG_POWER_CHANGED, 1)\n",
            "    var/p = TYPE_PROC_REF(/datum/component/shield, Initialize)\n",
            "    return p\n",
            "/obj/machinery/power_console/proc/on_power(datum/source, state)\n",
            "    return state\n",
            "/obj/machinery/power_console/proc/ui_interact(mob/user)\n",
            "    var/ui = new(user, src, \"PowerConsole\")\n",
            "    return ui\n",
            "/obj/machinery/power_console/proc/ui_data(mob/user)\n",
            "    return list(\"status\" = \"on\")\n",
            "/obj/machinery/power_console/proc/ui_act(action, list/params)\n",
            "    switch(action)\n",
            "        if(\"toggle_power\")\n",
            "            return TRUE\n",
            "/obj/machinery/power_console/sub\n",
            "    parent_type = /obj/machinery/power_console\n",
            "/obj/machinery/power_console/sub/boot()\n",
            "    return ..()\n",
        );
        fs::write(&dme, source).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();

        // 1. `#undef`-scoped macro `TEMP_LIMIT` still resolves on hover!
        let hover_undef = idx
            .hover(&dme, 11, 14, &HashMap::new())
            .expect("hover on #undef-scoped macro");
        let htxt = hover_undef["contents"]["value"].as_str().unwrap();
        assert!(htxt.contains("TEMP_LIMIT") && htxt.contains("42"), "hover: {htxt}");

        // 2. Dotted macro `who.AddComponent(...)` resolves to macro definition!
        let hover_dotted = idx
            .hover(&dme, 14, 12, &HashMap::new())
            .expect("hover on dotted AddComponent");
        assert!(
            hover_dotted["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("AddComponent"),
            "dotted hover: {hover_dotted}"
        );

        // 3. `AddComponent` named arg `cooldown_time` jumps to `/datum/component/shield/proc/Initialize`!
        let def_kwarg = idx
            .goto_definition(&dme, 14, 50, &HashMap::new())
            .expect("goto on AddComponent named arg");
        assert_eq!(def_kwarg["range"]["start"]["line"].as_u64(), Some(7));

        // 4. `TYPE_PROC_REF(/datum/component/shield, Initialize)` jumps to Initialize!
        let def_ref = idx
            .goto_definition(&dme, 17, 52, &HashMap::new())
            .expect("goto on TYPE_PROC_REF");
        assert_eq!(def_ref["range"]["start"]["line"].as_u64(), Some(7));

        // 5. `..()` jumps to parent `/obj/machinery/power_console/proc/boot`!
        let def_parent = idx
            .goto_definition(&dme, 33, 12, &HashMap::new())
            .expect("goto on ..()");
        assert_eq!(def_parent["range"]["start"]["line"].as_u64(), Some(10));

        // 6. Signal graph separates emitters & listeners!
        let sig = idx.signal_graph("COMSIG_POWER_CHANGED", None, 20);
        assert_eq!(sig["emitters"].as_array().unwrap().len(), 1, "sig: {sig}");
        assert_eq!(sig["listeners"].as_array().unwrap().len(), 1, "sig: {sig}");

        // 7. Component graph flags `bogus_arg` not in `Initialize` params!
        let comp = idx.component_graph("/datum/component/shield", None, 20);
        let sites = comp["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 1, "comp: {comp}");
        assert_eq!(
            sites[0]["unknown_named_args"],
            json!(["bogus_arg"]),
            "comp: {comp}"
        );

        // 8. TGUI map links PowerConsole.tsx and flags `ghost_action` unhandled in DM `ui_act`!
        let tgui = idx.tgui_map("/obj/machinery/power_console", 20);
        let frontends = tgui["frontend_files"].as_array().unwrap();
        assert_eq!(frontends.len(), 1, "tgui: {tgui}");
        assert_eq!(frontends[0]["unmatched_in_dm_ui_act"], json!(["ghost_action"]));
    }

    #[test]
    fn round2_trailing_multiline_rename_list_keys_unary_global_and_dir_tgui() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("r2_feat.dme");
        let tsx_dir = dir.path().join("tgui/packages/tgui/interfaces/AirAlarm");
        fs::create_dir_all(&tsx_dir).unwrap();
        fs::write(
            tsx_dir.join("index.tsx"),
            "export const AirAlarm = () => { const { act } = useBackend(); act('set_mode'); act('missing_act'); };\n",
        )
        .unwrap();

        let source = concat!(
            "#define PROC_REF(X) (.proc/##X)\n",                                  // 0
            "#define RegisterSignal(t, s, p) t._RegisterSignal(s, p)\n",          // 1
            "#define AddComponent(t, a...) _AddComponent(list(t, ##a))\n",        // 2
            "/proc/global_ping(x)\n",                                             // 3
            "    return x\n",                                                     // 4
            "/datum/component/beam/proc/Initialize(range = 5)\n",                 // 5
            "    return range\n",                                                 // 6
            "/datum/popup/proc/setup()\n",                                        // 7
            "    RegisterSignal(\n",                                              // 8
            "        src,\n",                                                     // 9
            "        \"sig_qdel\",\n",                                            // 10
            "        PROC_REF(delete_self),\n",                                   // 11
            "    )\n",                                                            // 12
            "/datum/popup/proc/delete_self()\n",                                  // 13
            "    var/list/L = list(delete_self = 1)\n",                           // 14
            "    ::global_ping(1)\n",                                             // 15
            "    return L\n",                                                     // 16
            "/obj/machinery/airalarm/proc/ui_interact(mob/user)\n",               // 17
            "    return new(user, src, \"AirAlarm\")\n",                          // 18
            "/obj/machinery/airalarm/proc/ui_act(action, list/params)\n",         // 19
            "    if(action == \"set_mode\")\n",                                   // 20
            "        return TRUE\n",                                              // 21
            "/obj/machinery/airalarm/proc/wire()\n",                              // 22
            "    AddComponent(/datum/component/beam, range = 9)\n",               // 23
            "    AddComponent(/datum/component/beam, range = 3, bad = 1)\n",      // 24
        );
        fs::write(&dme, source).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();

        // 1. Trailing multi-line RegisterSignal call in `setup()` is inside `setup()`'s range -> rename catches line 11
        //    AND never corrupts `list(delete_self = 1)` on line 14!
        let ws_edit = idx.rename(&dme, 13, 20, "destroy_self", &HashMap::new());
        let edits = ws_edit["changes"].as_object().unwrap().values().next().unwrap().as_array().unwrap();
        let lines: Vec<u64> = edits.iter().map(|e| e["range"]["start"]["line"].as_u64().unwrap()).collect();
        assert_eq!(lines, vec![11, 13], "expected rename on PROC_REF(11) & def(13) only (not list key 14): {edits:#?}");

        // 2. DM keyword `return` rejected both as rename target and as `new_name`!
        assert!(idx.prepare_rename(&dme, 16, 6, &HashMap::new()).is_null());
        assert!(idx.rename(&dme, 13, 20, "return", &HashMap::new()).is_null());

        // 3. Unary `::global_ping(1)` resolves to `/proc/global_ping` (line 3), NOT a member!
        let def_unary = idx.goto_definition(&dme, 15, 10, &HashMap::new()).expect("unary ::global_ping");
        assert_eq!(def_unary["range"]["start"]["line"].as_u64(), Some(3));

        // 4. Adjacent AddComponent calls on lines 23 & 24 don't corrupt each other!
        let comp = idx.component_graph("/datum/component/beam", None, 20);
        let sites = comp["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 2, "comp: {comp}");
        assert_eq!(sites[0]["unknown_named_args"], json!([]));
        assert_eq!(sites[1]["unknown_named_args"], json!(["bad"]));

        // 5. Directory-based TGUI `interfaces/AirAlarm/index.tsx` + `if(action == "set_mode")` detected!
        let tgui = idx.tgui_map("/obj/machinery/airalarm", 20);
        let frontends = tgui["frontend_files"].as_array().unwrap();
        assert_eq!(frontends.len(), 1, "dir tgui: {tgui}");
        assert_eq!(frontends[0]["unmatched_in_dm_ui_act"], json!(["missing_act"]));
    }

    #[test]
    fn round3_sighelp_var_vs_proc_hover_type_rename_and_cargo_tgui() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("r3_feat.dme");
        let tsx_dir = dir.path().join("tgui/packages/tgui/interfaces");
        fs::create_dir_all(&tsx_dir).unwrap();
        fs::write(
            tsx_dir.join("Cargo.tsx"),
            "export const Cargo = () => { const { act } = useBackend(); act('send'); };\n",
        )
        .unwrap();

        let source = concat!(
            "/proc/to_chat(target, html)\n",                                  // 0
            "    return target\n",                                            // 1
            "/datum/cell\n",                                                  // 2
            "    var/charge = 100\n",                                         // 3
            "/datum/cell/proc/charge(amount)\n",                              // 4
            "    charge += amount\n",                                         // 5
            "/obj/machinery/qbat\n",                                          // 6
            "    var/datum/cell/cell\n",                                      // 7
            "/obj/machinery/qbat/proc/tick(obj/machinery/qbat/other)\n",      // 8
            "    var/obj/machinery/qbat/self_ref = other\n",                  // 9
            "    var/x = cell.charge / 2\n",                                  // 10
            "    cell.charge(5)\n",                                           // 11
            "    to_chat(self_ref, \"hi\")\n",                                // 12
            "    return x\n",                                                 // 13
            "/obj/machinery/computer/cargo\n",                                // 14
            "    var/interface_type = \"Cargo\"\n",                           // 15
            "/obj/machinery/computer/cargo/proc/ui_interact(mob/user)\n",     // 16
            "    return new(user, src, interface_type)\n",                    // 17
            "/obj/machinery/computer/cargo/proc/ui_act(action, list/params)\n", // 18
            "    if(action == \"send\")\n",                                   // 19
            "        return TRUE\n",                                          // 20
            "/proc/tgui_input_list(u, t, list/items)\n",                      // 21
            "    return tgui_input_list(u, t, list(\"Cargo\"))\n",            // 22
        );
        fs::write(&dme, source).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();

        // 1. `signatureHelp` on completed global call `to_chat(self_ref, "hi")` returns `/proc/to_chat`, NOT the call line!
        let sig = idx.signature_help(&dme, 12, 14, &HashMap::new());
        let label = sig["signatures"][0]["label"].as_str().unwrap_or("");
        assert!(label.contains("/proc/to_chat(target, html)"), "garbled sigHelp: {sig}");

        // 2. `hover` & `definition` on `cell.charge` (line 10, no parens) -> `var/charge` (line 3),
        //    while `cell.charge(5)` (line 11, with parens) -> `proc/charge` (line 4)!
        let h_var = idx.hover(&dme, 10, 19, &HashMap::new()).unwrap();
        assert!(h_var["contents"]["value"].as_str().unwrap().contains("var/charge"), "expected var hover: {h_var}");
        let d_var = idx.goto_definition(&dme, 10, 19, &HashMap::new()).unwrap();
        assert_eq!(d_var["range"]["start"]["line"].as_u64(), Some(3), "expected var def: {d_var}");

        let h_proc = idx.hover(&dme, 11, 10, &HashMap::new()).unwrap();
        assert!(h_proc["contents"]["value"].as_str().unwrap().contains("/proc/charge("), "expected proc hover: {h_proc}");
        let d_proc = idx.goto_definition(&dme, 11, 10, &HashMap::new()).unwrap();
        assert_eq!(d_proc["range"]["start"]["line"].as_u64(), Some(4), "expected proc def: {d_proc}");

        // 3. Type-leaf rename on `/obj/machinery/qbat` updates line 6, 8 (proc def + bare param), AND line 9 (`var/obj/machinery/qbat/self_ref`)!
        let ren = idx.rename(&dme, 6, 16, "qcap", &HashMap::new());
        let edits = ren["changes"].as_object().unwrap().values().next().unwrap().as_array().unwrap();
        let edit_lines: Vec<u64> = edits.iter().map(|e| e["range"]["start"]["line"].as_u64().unwrap()).collect();
        assert!(edit_lines.contains(&6) && edit_lines.contains(&8) && edit_lines.contains(&9),
            "expected type rename to include var/obj/... (line 9) and bare param (line 8): {edits:#?}");
        assert!(edit_lines.iter().filter(|&&l| l == 8).count() == 2,
            "expected 2 edits on line 8 (proc owner + bare param): {edits:#?}");

        // 4. `tgui_map("Cargo")` finds `/obj/machinery/computer/cargo` via `var/interface_type = "Cargo"`
        //    and ignores `tgui_input_list(..., list("Cargo"))`, yielding 0 unmatched actions!
        let tgui = idx.tgui_map("Cargo", 20);
        let bindings = tgui["dm_bindings"].as_array().unwrap();
        assert_eq!(bindings.len(), 1, "expected 1 Cargo binding (no tgui_input_list FP): {tgui}");
        assert_eq!(bindings[0]["type_path"], json!("/obj/machinery/computer/cargo"));
        assert_eq!(tgui["frontend_files"][0]["unmatched_in_dm_ui_act"], json!([]));
    }
}
