//! DMRun Rust Engine Source Indexer for IDE Hover Previews & F12 Go-to-Definition.
//!
//! Indexes `server/src/natives/`, `server/src/interp/`, `server/src/appearance.rs`,
//! `server/src/icons.rs`, `server/src/savefile.rs`, `crates/dmrun-media/src/`, etc.
//! so hovering or pressing F12 on DM built-in procs, methods, types, vars, or `rust_g`
//! functions displays the live DMRun Rust implementation directly inside VS Code.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::workspace::{normalize_path, path_to_uri};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineSourcePeekMode {
    HoverAndGoto,
    GotoOnly,
    Off,
}

impl Default for EngineSourcePeekMode {
    fn default() -> Self {
        Self::HoverAndGoto
    }
}

impl EngineSourcePeekMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" | "false" => Self::Off,
            "gotoonly" | "goto_only" | "goto" => Self::GotoOnly,
            _ => Self::HoverAndGoto,
        }
    }

    pub fn allow_hover(self) -> bool {
        matches!(self, Self::HoverAndGoto)
    }

    pub fn allow_goto(self) -> bool {
        matches!(self, Self::HoverAndGoto | Self::GotoOnly)
    }
}

#[derive(Debug, Clone)]
pub struct EngineSourceHit {
    pub file: PathBuf,
    pub rel_path: String,
    /// 1-based line number of the start of the implementation.
    pub line: u32,
    pub snippet: String,
    pub label: String,
}

impl EngineSourceHit {
    pub fn to_lsp_location(&self) -> Option<Value> {
        let uri = path_to_uri(&self.file)?;
        let line0 = self.line.saturating_sub(1);
        Some(json!({
            "uri": uri,
            "range": {
                "start": { "line": line0, "character": 0 },
                "end": { "line": line0, "character": 0 }
            }
        }))
    }

    pub fn to_hover_markdown(&self, locale: &str) -> String {
        let uri = path_to_uri(&self.file).unwrap_or_default();
        let link = if uri.is_empty() {
            format!("`{}:{}`", self.rel_path, self.line)
        } else {
            format!("[`{}:{}`]({}#L{})", self.rel_path, self.line, uri, self.line)
        };
        let loc = locale.trim().to_ascii_lowercase();
        let title = if loc == "zh-tw" || loc == "zh-hk" || loc == "zh-hant" {
            "DMRun 引擎原始碼實作"
        } else if loc.starts_with("zh") {
            "DMRun 引擎源码实现"
        } else if loc.starts_with("ja") {
            "DMRun エンジン実装 (Rust)"
        } else if loc.starts_with("ko") {
            "DMRun 엔진 소스 구현"
        } else if loc.starts_with("ru") {
            "Реализация движка DMRun (Rust)"
        } else if loc.starts_with("es") {
            "Implementación del motor DMRun (Rust)"
        } else if loc.starts_with("pt") {
            "Implementação do motor DMRun (Rust)"
        } else {
            "DMRun Engine Implementation"
        };
        let header = format!("---\n\n**{title}** ({}) · {}", self.label, link);
        format!("{header}\n\n```rust\n{}\n```", self.snippet)
    }
}

#[derive(Debug, Clone)]
struct FnDef {
    file: PathBuf,
    rel_path: String,
    /// 0-based line index of `fn ...`
    line0: usize,
    /// 0-based start line including doc comments
    doc_start0: usize,
}

#[derive(Debug, Clone)]
struct MatchArmHit {
    file: PathBuf,
    rel_path: String,
    line0: usize,
    delegated_fn: Option<String>,
    priority: u8,
}

pub struct EngineSourceIndex {
    pub root: PathBuf,
    /// Cached file lines for fast snippet extraction.
    files: HashMap<PathBuf, Vec<String>>,
    /// All Rust `fn name(` definitions in indexed engine files.
    fn_defs: HashMap<String, FnDef>,
    /// Global DM built-in proc name -> Rust match arm / handler.
    global_procs: HashMap<String, MatchArmHit>,
    /// `(type_path_or_wildcard, method_name)` -> Rust match arm / handler.
    type_methods: HashMap<(String, String), MatchArmHit>,
    /// Built-in `rust_g` exported function name -> Rust match arm / handler.
    rustg_funcs: HashMap<String, MatchArmHit>,
    /// Built-in DM var name -> Rust property handler.
    builtin_vars: HashMap<String, MatchArmHit>,
    /// Built-in DM type path -> primary Rust implementation file & symbol.
    builtin_types: HashMap<String, (PathBuf, String, usize)>,
}

/// Auto-discover the DMRun engine source repository root.
pub fn discover_engine_source_root(
    explicit: Option<&Path>,
    workspace_root: Option<&Path>,
) -> Option<PathBuf> {
    let is_dmrun_root = |p: &Path| {
        p.join("server/src/natives/dispatch_global.rs").is_file()
            && p.join("server/src/interp/mod.rs").is_file()
    };

    if let Some(p) = explicit {
        if !p.as_os_str().is_empty() && is_dmrun_root(p) {
            return Some(normalize_path(p));
        }
    }
    if let Ok(env_root) = std::env::var("DMRUN_SOURCE_ROOT") {
        let p = PathBuf::from(env_root.trim());
        if is_dmrun_root(&p) {
            return Some(normalize_path(&p));
        }
    }
    if let Some(ws) = workspace_root {
        if is_dmrun_root(ws) {
            return Some(normalize_path(ws));
        }
        if let Some(parent) = ws.parent() {
            let sibling = parent.join("dmrun");
            if is_dmrun_root(&sibling) {
                return Some(normalize_path(&sibling));
            }
        }
    }
    // Compile-time fallback: this crate lives at `<dmrun_root>/tools/dm-lsp`.
    let compiled = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if is_dmrun_root(&compiled) {
        return Some(normalize_path(&compiled));
    }
    None
}

impl EngineSourceIndex {
    pub fn build(root: &Path) -> Self {
        let root = normalize_path(root);
        let mut idx = Self {
            root: root.clone(),
            files: HashMap::new(),
            fn_defs: HashMap::new(),
            global_procs: HashMap::new(),
            type_methods: HashMap::new(),
            rustg_funcs: HashMap::new(),
            builtin_vars: HashMap::new(),
            builtin_types: HashMap::new(),
        };

        // 1. Collect all relevant Rust source files in DMRun engine.
        let mut rs_files: Vec<PathBuf> = Vec::new();
        for rel_dir in [
            "server/src/natives",
            "server/src/interp",
            "server/src/world",
            "server/src/icons",
            "server/src/savefile",
            "crates/dmrun-media/src",
        ] {
            collect_rs_files(&root.join(rel_dir), &mut rs_files);
        }
        for rel_file in [
            "server/src/appearance.rs",
            "server/src/icons.rs",
            "server/src/savefile.rs",
            "server/src/pixloc.rs",
            "server/src/generator.rs",
            "server/src/gags.rs",
            "server/src/text.rs",
            "server/src/value.rs",
            "server/lang/src/builtins.rs",
        ] {
            let p = root.join(rel_file);
            if p.is_file() {
                rs_files.push(normalize_path(&p));
            }
        }

        // Load files and index `fn` definitions first.
        for file in &rs_files {
            let Ok(text) = fs::read_to_string(file) else {
                continue;
            };
            let lines: Vec<String> = text.lines().map(str::to_owned).collect();
            let rel = file
                .strip_prefix(&root)
                .unwrap_or(file)
                .to_string_lossy()
                .replace('\\', "/");

            idx.index_fn_defs(file, &rel, &lines);
            idx.files.insert(file.clone(), lines);
        }

        // Index match arms for globals, methods, rust_g exports, and built-in vars.
        for file in &rs_files {
            let Some(lines) = idx.files.get(file).cloned() else {
                continue;
            };
            let rel = file
                .strip_prefix(&root)
                .unwrap_or(file)
                .to_string_lossy()
                .replace('\\', "/");
            idx.index_file_arms(file, &rel, &lines);
        }

        idx.index_builtin_types();
        idx.index_special_forms_and_vars();
        idx
    }

    fn index_fn_defs(&mut self, file: &Path, rel: &str, lines: &[String]) {
        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if let Some(fn_name) = extract_rust_fn_name(trimmed) {
                let mut doc_start = i;
                while doc_start > 0 {
                    let prev = lines[doc_start - 1].trim_start();
                    if prev.starts_with("///") || prev.starts_with("#[") {
                        doc_start -= 1;
                    } else {
                        break;
                    }
                }
                // Prefer `natives/` and `interp/` implementations over generic helper names.
                let prefer = rel.starts_with("server/src/natives/")
                    || rel.starts_with("crates/dmrun-media/");
                if prefer || !self.fn_defs.contains_key(&fn_name) {
                    self.fn_defs.insert(
                        fn_name,
                        FnDef {
                            file: file.to_path_buf(),
                            rel_path: rel.to_owned(),
                            line0: i,
                            doc_start0: doc_start,
                        },
                    );
                }
            }
        }
    }

    fn index_file_arms(&mut self, file: &Path, rel: &str, lines: &[String]) {
        let is_natives = rel.starts_with("server/src/natives/");
        let is_rustg = rel.ends_with("rust_g.rs")
            || rel.ends_with("rustg_ext.rs")
            || rel.starts_with("crates/dmrun-media/");
        let is_method_file = rel.ends_with("dispatch_method.rs")
            || rel.ends_with("method_ext.rs")
            || rel.ends_with("matrix.rs")
            || rel.ends_with("vector.rs")
            || rel.ends_with("regex.rs")
            || rel.ends_with("lists.rs")
            || rel.ends_with("icons.rs")
            || rel.ends_with("savefile.rs")
            || rel.ends_with("client.rs");
        let is_var_file = rel.ends_with("appearance.rs")
            || rel.ends_with("objects.rs")
            || rel.ends_with("vars.rs")
            || rel.starts_with("server/src/world/");

        // Skip tables.rs (just string lists, not implementations).
        if rel.ends_with("tables.rs") {
            return;
        }

        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") || !trimmed.contains("=>") {
                continue;
            }
            let Some((lhs, rhs)) = trimmed.split_once("=>") else {
                continue;
            };
            let lhs = lhs.trim();
            let rhs = rhs.trim();
            let delegated = extract_arm_delegated_fn(rhs, lines, i);

            // 1. Tuple method arm: `("/world", "Export")` or `("/matrix", m @ ("Turn" | "Scale"))`
            if is_method_file && lhs.starts_with('(') {
                let strings = extract_quoted_strings(lhs);
                if strings.len() >= 2 && strings[0].starts_with('/') {
                    let ty_path = strings[0].clone();
                    for method_name in &strings[1..] {
                        let hit = MatchArmHit {
                            file: file.to_path_buf(),
                            rel_path: rel.to_owned(),
                            line0: i,
                            delegated_fn: delegated.clone(),
                            priority: 3,
                        };
                        self.insert_method((ty_path.clone(), method_name.clone()), hit);
                    }
                    continue;
                }
            }

            let quoted = extract_quoted_strings(lhs);
            if quoted.is_empty() {
                continue;
            }

            // 2. `rust_g` exported functions
            if is_rustg {
                for name in &quoted {
                    if name.contains('_') && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
                        let hit = MatchArmHit {
                            file: file.to_path_buf(),
                            rel_path: rel.to_owned(),
                            line0: i,
                            delegated_fn: delegated.clone(),
                            priority: if rel.ends_with("rust_g.rs") { 2 } else { 3 },
                        };
                        self.insert_rustg(name.clone(), hit.clone());
                        if let Some(stripped) = name.strip_prefix("rg_") {
                            self.insert_rustg(stripped.to_owned(), hit);
                        }
                    }
                }
            }

            // 3. Built-in type methods inside `dispatch_method.rs` / `icons.rs` / `lists.rs` / `regex.rs` / `savefile.rs`
            if is_method_file {
                // Skip `icon_method_params` tables (`"Blend" => &["icon", ...]`) and 1-line `sym::*` / `Self::*` lookup tables.
                if rhs.starts_with("&[") || rhs.starts_with("sym::") || rhs.starts_with("Self::") {
                    continue;
                }
                let inferred_ty = infer_method_type(rel, lhs, lines, i);
                if let Some(ty) = inferred_ty {
                    for name in &quoted {
                        if name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                            || matches!(name.as_str(), "file2list" | "cd" | "dir" | "eof")
                        {
                            let hit = MatchArmHit {
                                file: file.to_path_buf(),
                                rel_path: rel.to_owned(),
                                line0: i,
                                delegated_fn: delegated.clone(),
                                priority: if ty != "*" { 2 } else { 1 },
                            };
                            self.insert_method((ty.clone(), name.clone()), hit);
                        }
                    }
                }
            }

            // 4. Global built-in DM procs in `server/src/natives/`
            if is_natives && !is_rustg && !rel.ends_with("dispatch_method.rs") && !rel.ends_with("method_ext.rs") {
                // Ignore filter field tables (`"alpha" => &["type", ...]`)
                if rhs.starts_with("&[") {
                    continue;
                }
                let priority = if rel.ends_with("dispatch_global.rs") || rel.ends_with("dispatch_ext.rs") {
                    1
                } else {
                    2
                };
                for name in &quoted {
                    if !name.is_empty()
                        && !name.starts_with('/')
                        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        let hit = MatchArmHit {
                            file: file.to_path_buf(),
                            rel_path: rel.to_owned(),
                            line0: i,
                            delegated_fn: delegated.clone(),
                            priority,
                        };
                        self.insert_global(name.clone(), hit);
                    }
                }
            }

            // 5. Built-in DM vars in `appearance.rs` / `interp/objects.rs` / `interp/vars.rs` / `world/`
            if is_var_file {
                if rhs.starts_with("Self::") || rhs.starts_with("sym::") {
                    continue;
                }
                for name in &quoted {
                    if is_known_engine_var(name) {
                        let prio = if rel.ends_with("appearance.rs") || rel.ends_with("objects.rs") {
                            2
                        } else {
                            1
                        };
                        let hit = MatchArmHit {
                            file: file.to_path_buf(),
                            rel_path: rel.to_owned(),
                            line0: i,
                            delegated_fn: delegated.clone(),
                            priority: prio,
                        };
                        self.insert_var(name.clone(), hit);
                    }
                }
            }
        }
    }

    fn index_builtin_types(&mut self) {
        let mappings: &[(&str, &str, &str)] = &[
            ("/world", "server/src/world/mod.rs", "pub struct "),
            ("/client", "server/src/natives/client.rs", "impl Vm"),
            ("/atom", "server/src/appearance.rs", "pub const APPEARANCE_VARS"),
            ("/atom/movable", "server/src/natives/movement.rs", "impl Vm"),
            ("/mob", "server/src/natives/client.rs", "impl Vm"),
            ("/turf", "server/src/world/mod.rs", "pub struct "),
            ("/area", "server/src/world/mod.rs", "pub struct "),
            ("/datum", "server/src/interp/objects.rs", "impl Vm"),
            ("/image", "server/src/natives/appearance.rs", "fn native_image"),
            ("/mutable_appearance", "server/src/natives/appearance.rs", "fn native_image"),
            ("/icon", "server/src/icons.rs", "pub struct "),
            ("/matrix", "server/src/natives/matrix.rs", "fn native_matrix("),
            ("/vector", "server/src/natives/vector.rs", "fn native_vector"),
            ("/regex", "server/src/natives/regex.rs", "fn ext_regex"),
            ("/list", "server/src/natives/lists.rs", "impl Vm"),
            ("/alist", "server/src/interp/eval.rs", "if name == \"alist\""),
            ("/savefile", "server/src/savefile.rs", "pub struct "),
            ("/sound", "server/src/natives/sound.rs", "fn native_sound"),
            ("/pixloc", "server/src/pixloc.rs", "pub struct "),
            ("/generator", "server/src/generator.rs", "pub struct "),
        ];

        for (ty, rel, needle) in mappings {
            let full = normalize_path(&self.root.join(rel));
            if let Some(lines) = self.files.get(&full) {
                let line0 = lines
                    .iter()
                    .position(|l| l.contains(needle))
                    .unwrap_or(0);
                self.builtin_types
                    .insert((*ty).to_owned(), (full, (*rel).to_owned(), line0));
            }
        }
    }

    fn index_special_forms_and_vars(&mut self) {
        // Core DM special forms handled directly by the interpreter/bridge rather than dispatch_global.rs.
        let special_procs: &[(&str, &str, &str)] = &[
            ("call", "server/src/interp/bridge.rs", "pub(crate) fn dynamic_call("),
            ("call_ext", "server/src/natives/rust_g.rs", "pub fn call_ext("),
            ("arglist", "server/src/interp/eval.rs", "if name.as_str() == \"arglist\""),
            ("locate", "server/src/natives/lists.rs", "pub fn locate("),
            ("alist", "server/src/interp/eval.rs", "if name == \"alist\""),
            ("new", "server/src/interp/objects.rs", "pub fn instantiate("),
            ("del", "server/src/interp/objects.rs", "pub fn delete_obj("),
            ("initial", "server/src/interp/eval.rs", "name == \"initial\""),
        ];
        for (name, rel, needle) in special_procs {
            if self.global_procs.contains_key(*name) {
                continue;
            }
            let full = normalize_path(&self.root.join(rel));
            if let Some(lines) = self.files.get(&full) {
                if let Some(line0) = lines.iter().position(|l| l.contains(needle)) {
                    self.global_procs.insert(
                        (*name).to_owned(),
                        MatchArmHit {
                            file: full,
                            rel_path: (*rel).to_owned(),
                            line0,
                            delegated_fn: None,
                            priority: 3,
                        },
                    );
                }
            }
        }

        // Built-in DM vars stored in dedicated tables/proxies rather than string match arms.
        let special_vars: &[(&str, &str, &str)] = &[
            ("vis_contents", "server/src/interp/vars.rs", "sym::VIS_CONTENTS"),
            ("vis_locs", "server/src/interp/vars.rs", "sym::VIS_LOCS"),
            ("appearance_flags", "server/src/appearance.rs", "sym::APPEARANCE_FLAGS"),
            ("overlays", "server/src/appearance.rs", "sym::OVERLAYS"),
            ("underlays", "server/src/appearance.rs", "sym::UNDERLAYS"),
            ("filters", "server/src/appearance.rs", "sym::FILTERS"),
            ("transform", "server/src/appearance.rs", "sym::TRANSFORM"),
            ("render_target", "server/src/appearance.rs", "sym::RENDER_TARGET"),
            ("render_source", "server/src/appearance.rs", "sym::RENDER_SOURCE"),
            ("blend_mode", "server/src/appearance.rs", "sym::BLEND_MODE"),
            ("vis_flags", "server/src/appearance.rs", "sym::VIS_FLAGS"),
            ("plane", "server/src/appearance.rs", "sym::PLANE"),
            ("layer", "server/src/appearance.rs", "sym::LAYER"),
            ("color", "server/src/appearance.rs", "sym::COLOR"),
            ("alpha", "server/src/appearance.rs", "sym::ALPHA"),
            ("pixel_w", "server/src/appearance.rs", "sym::PIXEL_W"),
            ("pixel_z", "server/src/appearance.rs", "sym::PIXEL_Z"),
            ("glide_size", "server/src/appearance.rs", "sym::GLIDE_SIZE"),
        ];
        for (name, rel, needle) in special_vars {
            let full = normalize_path(&self.root.join(rel));
            if let Some(lines) = self.files.get(&full) {
                if let Some(line0) = lines.iter().position(|l| l.contains(needle)) {
                    self.insert_var(
                        (*name).to_owned(),
                        MatchArmHit {
                            file: full,
                            rel_path: (*rel).to_owned(),
                            line0,
                            delegated_fn: None,
                            priority: 3,
                        },
                    );
                }
            }
        }
    }

    fn insert_global(&mut self, name: String, hit: MatchArmHit) {
        match self.global_procs.get(&name) {
            Some(existing) if existing.priority > hit.priority => {}
            Some(existing)
                if existing.priority == hit.priority
                    && (existing.delegated_fn.is_some() || hit.delegated_fn.is_none()) => {}
            _ => {
                self.global_procs.insert(name, hit);
            }
        }
    }

    fn insert_method(&mut self, key: (String, String), hit: MatchArmHit) {
        match self.type_methods.get(&key) {
            Some(existing) if existing.priority > hit.priority => {}
            Some(existing)
                if existing.priority == hit.priority
                    && (existing.delegated_fn.is_some() || hit.delegated_fn.is_none()) => {}
            _ => {
                self.type_methods.insert(key, hit);
            }
        }
    }

    fn insert_rustg(&mut self, name: String, hit: MatchArmHit) {
        match self.rustg_funcs.get(&name) {
            Some(existing) if existing.priority > hit.priority => {}
            Some(existing)
                if existing.priority == hit.priority
                    && (existing.delegated_fn.is_some() || hit.delegated_fn.is_none()) => {}
            _ => {
                self.rustg_funcs.insert(name, hit);
            }
        }
    }

    fn insert_var(&mut self, name: String, hit: MatchArmHit) {
        match self.builtin_vars.get(&name) {
            Some(existing) if existing.priority >= hit.priority => {}
            _ => {
                self.builtin_vars.insert(name, hit);
            }
        }
    }

    /// Look up the DMRun Rust implementation for a built-in global proc or type method.
    pub fn lookup_proc(&self, owner_type_path: &str, proc_name: &str) -> Option<EngineSourceHit> {
        // Normalize slash-style method queries like `world/Export` or `/matrix/proc/Turn`.
        let (norm_owner, norm_name) = if owner_type_path.is_empty() && proc_name.contains('/') {
            let cleaned = proc_name
                .trim()
                .replace("/proc/", "/")
                .replace("/verb/", "/");
            let trimmed = cleaned.trim_end_matches('/');
            if let Some((ty_part, m_name)) = trimmed.rsplit_once('/') {
                let ty_norm = if ty_part.is_empty() {
                    String::new()
                } else if ty_part.starts_with('/') {
                    ty_part.to_owned()
                } else {
                    format!("/{ty_part}")
                };
                (ty_norm, m_name.to_owned())
            } else {
                (String::new(), proc_name.trim().to_owned())
            }
        } else {
            let ty_norm = if owner_type_path.is_empty() {
                String::new()
            } else if owner_type_path.starts_with('/') {
                owner_type_path.trim_end_matches('/').to_owned()
            } else {
                format!("/{}", owner_type_path.trim_end_matches('/'))
            };
            (ty_norm, proc_name.trim().to_owned())
        };
        let owner_type_path = norm_owner.as_str();
        let proc_name = norm_name.as_str();

        if owner_type_path.is_empty() {
            if let Some(arm) = self.global_procs.get(proc_name) {
                return Some(self.materialize_arm(arm, &format!("/proc/{proc_name}")));
            }
            // Fallback: check `native_<name>` fn directly.
            let direct = format!("native_{proc_name}");
            if let Some(fdef) = self.fn_defs.get(&direct) {
                return Some(self.materialize_fn(fdef, &format!("/proc/{proc_name}")));
            }
            return None;
        }

        // Exact type + method lookup, walking parent segments (`/atom/movable` -> `/atom` -> `*`).
        let mut cur = owner_type_path.to_owned();
        loop {
            if let Some(arm) = self.type_methods.get(&(cur.clone(), proc_name.to_owned())) {
                return Some(self.materialize_arm(arm, &format!("{owner_type_path}/proc/{proc_name}")));
            }
            if let Some((parent, _)) = cur.rsplit_once('/') {
                if parent.is_empty() {
                    break;
                }
                cur = parent.to_owned();
            } else {
                break;
            }
        }
        if let Some(arm) = self.type_methods.get(&("*".to_owned(), proc_name.to_owned())) {
            return Some(self.materialize_arm(arm, &format!("{owner_type_path}/proc/{proc_name}")));
        }
        None
    }

    /// Look up the DMRun Rust implementation for a built-in `rust_g` exported function.
    pub fn lookup_rustg(&self, func_name: &str) -> Option<EngineSourceHit> {
        let raw = func_name.trim();
        let stripped = raw
            .strip_prefix("rust_g::")
            .or_else(|| raw.strip_prefix("rustg_"))
            .or_else(|| raw.strip_prefix("rg_"))
            .unwrap_or(raw);
        let arm = self
            .rustg_funcs
            .get(raw)
            .or_else(|| self.rustg_funcs.get(stripped))
            .or_else(|| self.rustg_funcs.get(&format!("rg_{stripped}")))?;
        Some(self.materialize_arm(arm, &format!("rust_g::{stripped}")))
    }

    /// Look up the DMRun Rust handler for a built-in DM var (e.g. `overlays`, `transform`).
    pub fn lookup_var(&self, var_name: &str) -> Option<EngineSourceHit> {
        let arm = self.builtin_vars.get(var_name.trim())?;
        Some(self.materialize_arm(arm, &format!("var/{}", var_name.trim())))
    }

    /// Look up the primary Rust implementation module/struct for a built-in DM type.
    pub fn lookup_type(&self, type_path: &str) -> Option<EngineSourceHit> {
        let t = type_path.trim().trim_end_matches('/');
        let norm = if t.starts_with('/') {
            t.to_owned()
        } else {
            format!("/{t}")
        };
        let (file, rel, line0) = self.builtin_types.get(&norm)?;
        let snippet = self.extract_block_snippet(file, *line0, 16);
        Some(EngineSourceHit {
            file: file.clone(),
            rel_path: rel.clone(),
            line: (*line0 as u32) + 1,
            snippet,
            label: norm,
        })
    }

    /// Suggest up to 5 closest indexed symbols when a lookup misses.
    pub fn suggest(&self, kind: &str, query: &str) -> Vec<String> {
        let q = query
            .trim()
            .trim_start_matches("rust_g::")
            .trim_start_matches("rustg_")
            .trim_start_matches("rg_")
            .to_ascii_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let candidates: Vec<String> = match kind {
            "rustg" | "rust_g" => self.rustg_funcs.keys().cloned().collect(),
            "var" => self.builtin_vars.keys().cloned().collect(),
            "type" => self.builtin_types.keys().cloned().collect(),
            "method" => self
                .type_methods
                .keys()
                .map(|(ty, m)| format!("{ty}/{m}"))
                .collect(),
            _ => self.global_procs.keys().cloned().collect(),
        };
        let mut scored: Vec<(usize, String)> = candidates
            .into_iter()
            .filter_map(|cand| {
                let cl = cand.to_ascii_lowercase();
                let score = if cl == q {
                    0
                } else if cl.starts_with(&q) || cl.contains(&q) {
                    1
                } else {
                    // Token overlap (e.g. `toml_decode` -> `toml_file_to_json`, `toml_encode`).
                    let q_parts: Vec<&str> = q.split(['_', '/']).filter(|s| s.len() >= 2).collect();
                    let hits = q_parts.iter().filter(|p| cl.contains(*p)).count();
                    if hits > 0 {
                        10usize.saturating_sub(hits)
                    } else {
                        return None;
                    }
                };
                Some((score, cand))
            })
            .collect();
        scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        scored.dedup_by(|a, b| a.1 == b.1);
        scored.into_iter().take(5).map(|(_, s)| s).collect()
    }

    /// Re-extract a snippet for an existing hit with a custom `max_lines` limit.
    pub fn snippet_for_hit(&self, hit: &EngineSourceHit, max_lines: usize) -> String {
        let start0 = (hit.line as usize).saturating_sub(1);
        self.extract_block_snippet(&hit.file, start0, max_lines.clamp(5, 200))
    }

    fn materialize_arm(&self, arm: &MatchArmHit, label: &str) -> EngineSourceHit {
        // Automatically unwrap thin single-call delegations like `"animate" => self.native_animate(f, args)`,
        // while keeping multi-statement inline match arms anchored at their real arm implementation.
        if let Some(ref fn_name) = arm.delegated_fn {
            if !is_generic_helper_fn(fn_name) {
                if let Some(fdef) = self.fn_defs.get(fn_name) {
                    return self.materialize_fn(fdef, label);
                }
            }
        }
        let snippet = self.extract_block_snippet(&arm.file, arm.line0, 24);
        EngineSourceHit {
            file: arm.file.clone(),
            rel_path: arm.rel_path.clone(),
            line: (arm.line0 as u32) + 1,
            snippet,
            label: label.to_owned(),
        }
    }

    fn materialize_fn(&self, fdef: &FnDef, label: &str) -> EngineSourceHit {
        let snippet = self.extract_block_snippet(&fdef.file, fdef.doc_start0, 24);
        EngineSourceHit {
            file: fdef.file.clone(),
            rel_path: fdef.rel_path.clone(),
            line: (fdef.line0 as u32) + 1,
            snippet,
            label: label.to_owned(),
        }
    }

    fn extract_block_snippet(&self, file: &Path, start0: usize, max_lines: usize) -> String {
        let Some(lines) = self.files.get(file) else {
            return String::new();
        };
        if start0 >= lines.len() {
            return String::new();
        }

        let mut collected: Vec<&str> = Vec::new();
        let mut brace_depth = 0i32;
        let mut paren_depth = 0i32;
        let mut saw_open_brace = false;
        let mut truncated = false;
        let is_fn_like = lines[start0].contains("fn ") || lines[start0].contains("struct ");

        for (offset, line) in lines[start0..].iter().enumerate() {
            if offset >= max_lines {
                truncated = true;
                break;
            }
            collected.push(line.as_str());
            for ch in line.chars() {
                match ch {
                    '{' => {
                        brace_depth += 1;
                        saw_open_brace = true;
                    }
                    '}' => brace_depth -= 1,
                    '(' => paren_depth += 1,
                    ')' => paren_depth -= 1,
                    _ => {}
                }
            }
            // Stop cleanly once the top-level arm/function block finishes.
            if saw_open_brace && brace_depth <= 0 {
                break;
            }
            // Single-expression match arm ends with `,` only when outside parens and not inside a `fn` header.
            if !saw_open_brace && !is_fn_like && paren_depth <= 0 && line.trim_end().ends_with(',') {
                break;
            }
        }

        // Dedent common leading whitespace for crisp Hover rendering.
        let min_indent = collected
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.len() - l.trim_start().len())
            .min()
            .unwrap_or(0);

        let mut out: Vec<String> = collected
            .into_iter()
            .map(|l| {
                if l.len() >= min_indent {
                    l[min_indent..].to_owned()
                } else {
                    l.trim_start().to_owned()
                }
            })
            .collect();
        if truncated {
            out.push("    // ...".to_owned());
        }
        out.join("\n")
    }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_rs_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(normalize_path(&p));
        }
    }
}

fn extract_rust_fn_name(trimmed: &str) -> Option<String> {
    let idx = trimmed.find("fn ")?;
    let prefix = &trimmed[..idx];
    // Allow `fn`, `pub fn`, `pub(crate) fn`, `pub(super) fn`, `async fn`, etc.
    if !prefix.is_empty()
        && !prefix
            .split_whitespace()
            .all(|w| w.starts_with("pub") || matches!(w, "async" | "unsafe" | "const"))
    {
        return None;
    }
    let rest = &trimmed[idx + 3..];
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_owned())
}

fn extract_quoted_strings(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;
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
                out.push(s[start..i].to_owned());
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn is_generic_helper_fn(name: &str) -> bool {
    name.starts_with("parse_")
        || matches!(
            name,
            "flat"
                | "to_text"
                | "arg"
                | "num"
                | "ext_ui"
                | "ext_url"
                | "ext_conversion"
                | "ext_text"
                | "ext_math"
                | "ext_crypto"
                | "ext_json"
                | "ext_file"
                | "ext_db"
                | "ext_spatial"
                | "ext_time"
                | "ext_misc"
                | "icon_state_names"
                | "obj"
                | "obj_mut"
                | "kind"
                | "err"
                | "value"
                | "root_pos_args"
                | "root_args"
                | "root_val"
                | "root_slice"
                | "overload"
                | "icon_mut"
                | "icon_ref"
                | "icon_src_of"
                | "bad_icon_operation"
                | "color_matrix_args"
                | "snapshot_file_icons"
                | "start_rustg_job"
                | "start_rustg_job_with_output"
                | "resolve_standby_write"
                | "regex_id"
                | "intern"
                | "find_type"
                | "is_subtype"
                | "get_var"
                | "set_var"
        )
}

fn extract_delegated_fn(rhs: &str) -> Option<String> {
    // Match patterns like `self.native_animate(`, `return self.world_export(`, `Ok(self.native_rgb(`,
    // `rustg_ext::something(`, `crate::icons::...`, `dmrun_media::...`, `self.ext_...(`.
    for marker in [
        "self.",
        "rustg_ext::",
        "dmrun_media::",
        "crate::icons::",
        "gags::",
        "super::",
    ] {
        let mut cursor = rhs;
        while let Some(pos) = cursor.find(marker) {
            let rest = &cursor[pos + marker.len()..];
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            if end > 0 && rest[end..].starts_with('(') {
                let name = &rest[..end];
                if !is_generic_helper_fn(name) {
                    return Some(name.to_owned());
                }
            }
            cursor = &rest[end..];
        }
    }
    // Also unwrap thin 1-line module-free helper calls like `Value::str(&hash(...))` or `Ok(mat_turn(...))`
    // when the whole RHS is a single-line call expression wrapping a known engine fn.
    let clean = rhs.trim().trim_end_matches(',');
    if !clean.starts_with('{') && !clean.contains(';') {
        for candidate_prefix in ["Ok(Value::str(&", "Value::str(&", "Ok(self.", "Ok("] {
            if let Some(after) = clean.strip_prefix(candidate_prefix) {
                let end = after
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .unwrap_or(after.len());
                if end > 0 && after[end..].starts_with('(') {
                    let name = &after[..end];
                    if !is_generic_helper_fn(name)
                        && name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                    {
                        return Some(name.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn extract_arm_delegated_fn(rhs: &str, lines: &[String], line_idx: usize) -> Option<String> {
    // Direct single-expression arm (e.g. `"animate" => self.native_animate(f, a),`).
    if !rhs.starts_with('{') {
        return extract_delegated_fn(rhs);
    }
    // Only unwrap a `{ ... }` block if it is a tiny thin wrapper (at most 6 lines) whose sole
    // purpose is rooting args and forwarding to a single `native_*` / `ext_*` / `global_*` / `world_*` fn.
    // Multi-statement inline implementations (like `/icon/Blend`, `rust_g::iconforge_gags`, `regex`)
    // MUST stay anchored at their match arm rather than jumping to an unrelated helper!
    let mut depth: i32 = 0;
    let mut body_lines: Vec<&str> = Vec::new();
    let after_brace = rhs.trim_start_matches('{').trim();
    if !after_brace.is_empty() && after_brace != "}" {
        body_lines.push(after_brace);
    }
    for ch in rhs.chars() {
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
        }
    }
    let limit = lines.len().min(line_idx + 8);
    let mut closed = depth <= 0;
    for line in &lines[(line_idx + 1)..limit] {
        if depth <= 0 {
            closed = true;
            break;
        }
        let t = line.trim();
        if !t.is_empty() && !t.starts_with("//") && t != "}" && t != "}," {
            body_lines.push(t);
        }
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
            }
        }
        if depth <= 0 {
            closed = true;
            break;
        }
    }
    if !closed || body_lines.len() > 5 {
        return None;
    }
    // Only treat as thin wrapper if all non-final statements are `let roots = ...` / `drop(roots)` / simple forwarding.
    let mut delegated = None;
    for bl in &body_lines {
        if bl.starts_with("let roots")
            || bl.starts_with("let _roots")
            || bl.starts_with("drop(roots")
            || bl.starts_with("drop(_roots")
            || *bl == "res"
        {
            continue;
        }
        if let Some(fn_name) = extract_delegated_fn(bl) {
            let is_dispatcher = fn_name.starts_with("native_")
                || fn_name.starts_with("ext_")
                || fn_name.starts_with("global_")
                || fn_name.starts_with("world_")
                || fn_name.starts_with("client_")
                || fn_name.starts_with("mat_");
            if is_dispatcher && delegated.is_none() {
                delegated = Some(fn_name);
                continue;
            }
        }
        // Any other inline logic means this block IS the implementation.
        return None;
    }
    delegated
}

fn infer_method_type(rel: &str, lhs: &str, lines: &[String], line_idx: usize) -> Option<String> {
    if lhs.contains("Kind::Client") {
        return Some("/client".to_owned());
    }
    if lhs.contains("Kind::World") || lhs.contains("self.world") {
        return Some("/world".to_owned());
    }
    if rel.ends_with("matrix.rs") {
        return Some("/matrix".to_owned());
    }
    if rel.ends_with("vector.rs") {
        return Some("/vector".to_owned());
    }
    if rel.ends_with("regex.rs") {
        return Some("/regex".to_owned());
    }
    if rel.ends_with("lists.rs") {
        return Some("/list".to_owned());
    }
    if rel.ends_with("icons.rs") {
        return Some("/icon".to_owned());
    }
    if rel.ends_with("savefile.rs") {
        return Some("/savefile".to_owned());
    }
    if rel.ends_with("client.rs") {
        return Some("/client".to_owned());
    }
    if rel.ends_with("dispatch_method.rs") {
        // Look backward up to 40 lines for context hints (icon / list / world / client / atom).
        let start = line_idx.saturating_sub(40);
        for prev in lines[start..line_idx].iter().rev() {
            if prev.contains("ty_icon") || prev.contains("Icon") {
                return Some("/icon".to_owned());
            }
            if prev.contains("Value::List") {
                return Some("/list".to_owned());
            }
            if prev.contains("self.world") {
                return Some("/world".to_owned());
            }
        }
        return Some("*".to_owned());
    }
    None
}

fn is_known_engine_var(name: &str) -> bool {
    matches!(
        name,
        "icon"
            | "icon_state"
            | "dir"
            | "overlays"
            | "underlays"
            | "vis_contents"
            | "vis_locs"
            | "vis_flags"
            | "appearance"
            | "appearance_flags"
            | "transform"
            | "filters"
            | "color"
            | "alpha"
            | "blend_mode"
            | "layer"
            | "plane"
            | "glide_size"
            | "pixel_x"
            | "pixel_y"
            | "pixel_w"
            | "pixel_z"
            | "step_x"
            | "step_y"
            | "bound_x"
            | "bound_y"
            | "bound_width"
            | "bound_height"
            | "render_source"
            | "render_target"
            | "maptext"
            | "maptext_width"
            | "maptext_height"
            | "maptext_x"
            | "maptext_y"
            | "invisibility"
            | "see_invisible"
            | "sight"
            | "density"
            | "opacity"
            | "luminosity"
            | "loc"
            | "contents"
            | "x"
            | "y"
            | "z"
            | "tick_lag"
            | "fps"
            | "time"
            | "timeofday"
            | "realtime"
            | "cpu"
            | "eye"
            | "view"
            | "screen"
            | "images"
            | "statpanel"
            | "statobj"
            | "key"
            | "ckey"
            | "mob"
            | "client"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_icon_methods_rustg_special_forms_vars_and_types() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let idx = EngineSourceIndex::build(&root);

        // Icon methods must resolve into server/src/natives/icons.rs (never an unrelated helper).
        for method in ["Blend", "Insert", "Scale", "MapColors"] {
            let hit = idx
                .lookup_proc("/icon", method)
                .unwrap_or_else(|| panic!("missing /icon/{method}"));
            assert!(
                hit.rel_path.ends_with("icons.rs"),
                "/icon/{method} resolved to wrong file: {} ({})",
                hit.rel_path,
                hit.label
            );
            assert!(
                hit.snippet.contains(&format!("\"{method}\"")) || hit.snippet.contains(method),
                "/icon/{method} snippet should show its implementation, got: {}",
                hit.snippet
            );
        }

        // rust_g functions must resolve to their real handler arms/functions, not unwrap a helper call.
        for func in ["iconforge_gags", "http_request_blocking", "sql_query_blocking"] {
            let hit = idx
                .lookup_rustg(func)
                .unwrap_or_else(|| panic!("missing rust_g::{func}"));
            assert!(
                hit.rel_path.contains("rust_g") || hit.rel_path.contains("rustg"),
                "rust_g::{func} resolved outside rust_g: {}",
                hit.rel_path
            );
            assert!(
                !hit.label.contains("json_error"),
                "rust_g::{func} wrongly unwrapped to helper: {}",
                hit.label
            );
        }

        // Special forms, built-in vars, and built-in types.
        for proc_name in ["call", "call_ext", "arglist", "locate", "regex"] {
            assert!(
                idx.lookup_proc("", proc_name).is_some(),
                "missing proc/special-form `{proc_name}`"
            );
        }
        for var_name in ["vis_contents", "appearance_flags", "overlays"] {
            assert!(
                idx.lookup_var(var_name).is_some(),
                "missing var `{var_name}`"
            );
        }
        for ty_name in ["/alist", "/atom", "/mutable_appearance"] {
            assert!(
                idx.lookup_type(ty_name).is_some(),
                "missing type `{ty_name}`"
            );
        }
    }
}
