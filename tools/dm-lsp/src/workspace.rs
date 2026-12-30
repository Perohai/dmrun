//! Workspace indexing, symbol resolution, hover, completion and diagnostics
//! backed directly by `dmrun-lang`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;
use dm::ast::{
    Expression, InputType, Parameter, ProcDeclKind, Spanned, Statement, Term, VarType, VarTypeFlags,
};
use dm::constants::{ConstFn, Constant};
use dm::objtree::{ObjectTree, ProcDeclaration, ProcRef, ProcReturnType, ProcValue, TypeRef, TypeVar};
use dm::preprocessor::Define;
use dm::{FileId, FileList, Location, Severity};
use serde::Serialize;
use serde_json::{json, Value};
use url::Url;

/// Strip Windows extended-length verbatim prefixes (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share` -> `\\server\share`) and uppercase ASCII drive letters
/// so paths from `fs::canonicalize` always match VS Code `file://` URIs.
pub fn strip_windows_verbatim(raw: &str) -> String {
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    };
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_lowercase() && bytes[1] == b':' {
        let mut chars = stripped.chars();
        if let Some(drive) = chars.next() {
            return format!("{}{}", drive.to_ascii_uppercase(), chars.as_str());
        }
    }
    stripped
}

/// Canonicalize a path if it exists on disk, otherwise return an absolute path.
/// On Windows, strips `\\?\` verbatim prefixes and normalizes drive letter case.
pub fn normalize_path(path: &Path) -> PathBuf {
    let base = if let Ok(canon) = path.canonicalize() {
        canon
    } else if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    if let Some(s) = base.to_str() {
        let clean = strip_windows_verbatim(s);
        if clean != s {
            return PathBuf::from(clean);
        }
    }
    base
}

/// Convert a filesystem path to a `file://` URI string.
pub fn path_to_uri(path: &Path) -> Option<String> {
    let abs = normalize_path(path);
    Url::from_file_path(abs).ok().map(|u| u.to_string())
}

/// Convert a `file://` URI string to a normalized `PathBuf`.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let url = Url::parse(uri).ok()?;
    let path = url.to_file_path().ok()?;
    Some(normalize_path(&path))
}

/// Auto-discover the primary `.dme` environment file under `root`.
pub fn discover_dme(root: &Path) -> Option<PathBuf> {
    let root = normalize_path(root);
    if root.is_file() && root.extension().is_some_and(|e| e.eq_ignore_ascii_case("dme")) {
        return Some(root);
    }
    let preferred_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| format!("{s}.dme"));

    let pick_from = |dir: &Path| -> Option<PathBuf> {
        let entries = fs::read_dir(dir).ok()?;
        let mut dmes: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dme")))
            .collect();
        if dmes.is_empty() {
            return None;
        }
        dmes.sort();
        if let Some(pref) = &preferred_name {
            if let Some(found) = dmes
                .iter()
                .find(|p| p.file_name().and_then(|s| s.to_str()) == Some(pref.as_str()))
            {
                return Some(normalize_path(found));
            }
        }
        if let Some(found) = dmes
            .iter()
            .find(|p| p.file_name().and_then(|s| s.to_str()) == Some("tgstation.dme"))
        {
            return Some(normalize_path(found));
        }
        Some(normalize_path(&dmes[0]))
    };

    if let Some(found) = pick_from(&root) {
        return Some(found);
    }

    // Fall back to one directory level deep (skipping build/VCS dirs).
    let entries = fs::read_dir(&root).ok()?;
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && !matches!(
                    p.file_name().and_then(|s| s.to_str()),
                    Some("target" | ".git" | "node_modules" | "data")
                )
        })
        .collect();
    subdirs.sort();
    for subdir in subdirs {
        if let Some(found) = pick_from(&subdir) {
            return Some(found);
        }
    }
    None
}

/// Detect whether a `.dme` project is a TGStation / SS13-derived codebase that
/// expects `-D CBT` ("Compile By Tool") during parsing and execution.
pub fn detects_ss13_cbt(dme_path: &Path) -> bool {
    const KNOWN_CBT_DMES: &[&str] = &[
        "tgstation.dme",
        "novasector.dme",
        "monkestation.dme",
        "beestation.dme",
        "yogstation.dme",
        "fulpstation.dme",
        "skyrat.dme",
        "shiptest.dme",
        "tianguan13.dme",
        "tg13.dme",
    ];
    if let Some(name) = dme_path.file_name().and_then(|s| s.to_str()) {
        if KNOWN_CBT_DMES.iter().any(|k| name.eq_ignore_ascii_case(k)) {
            return true;
        }
    }
    let Some(dir) = dme_path.parent() else {
        return false;
    };
    let probes = [
        dme_path.to_path_buf(),
        dir.join("code/_compile_options.dm"),
        dir.join("code/__DEFINES/_compile_options.dm"),
        dir.join("code/__DEFINES/compile_options.dm"),
    ];
    for probe in probes {
        let Ok(bytes) = fs::read(&probe) else {
            continue;
        };
        let slice = &bytes[..bytes.len().min(65_536)];
        let text = String::from_utf8_lossy(slice);
        if text.contains("defined(CBT)")
            || text.contains("#ifndef CBT")
            || text.contains("#ifdef CBT")
        {
            return true;
        }
    }
    false
}

/// Read `"defines"` from `dmrun.json` alongside the `.dme` if present.
pub fn load_dmrun_defines(dme_dir: &Path) -> Vec<(String, String)> {
    let config_path = dme_dir.join("dmrun.json");
    let Ok(text) = fs::read_to_string(&config_path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(arr) = json.get("defines").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(parse_define_arg)
        .collect()
}

/// Parse a `NAME` or `NAME=VALUE` define string.
pub fn parse_define_arg(spec: &str) -> (String, String) {
    match spec.split_once('=') {
        Some((name, value)) => (name.trim().to_owned(), value.to_owned()),
        None => (spec.trim().to_owned(), String::new()),
    }
}

/// Summary statistics from indexing a DM environment.
#[derive(Debug, Clone, Serialize)]
pub struct IndexStats {
    pub dme_path: String,
    pub files: usize,
    pub types: usize,
    pub procs: usize,
    pub vars: usize,
    pub macros: usize,
    pub user_macros: usize,
    pub symbols: usize,
    pub diagnostics: usize,
    pub errors: usize,
    pub warnings: usize,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone)]
pub struct DiagnosticNoteEntry {
    pub path: Option<PathBuf>,
    pub line: u32,
    pub column: u32,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct DiagnosticEntry {
    pub path: PathBuf,
    pub line: u32,
    pub column: u32,
    pub severity: Severity,
    pub message: String,
    pub notes: Vec<DiagnosticNoteEntry>,
}

#[derive(Debug, Clone)]
pub struct MacroInfo {
    pub name: String,
    pub location: Location,
    pub path: Option<PathBuf>,
    pub signature: String,
    pub body: String,
    pub params: Vec<String>,
    pub variadic: bool,
    pub is_builtin: bool,
    pub is_function: bool,
    pub is_undef_scoped: bool,
}

#[derive(Debug, Clone)]
pub struct LocalVarInfo {
    pub name: String,
    pub type_path: Vec<String>,
    pub location: Location,
    pub is_param: bool,
    pub input_type: Option<InputType>,
}

#[derive(Debug, Clone)]
pub struct ProcRange {
    pub type_path: String,
    pub proc_name: String,
    pub kind: ProcDeclKind,
    pub is_override: bool,
    pub start_line: u32,
    pub start_col: u16,
    pub end_line: u32,
    pub params: Vec<String>,
    pub locals: Vec<LocalVarInfo>,
}

impl ProcRange {
    pub fn qualified_name(&self) -> String {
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

    pub fn trace_pattern(&self) -> String {
        if self.type_path.is_empty() {
            format!("/{}", self.proc_name)
        } else {
            format!("{}/{}", self.type_path, self.proc_name)
        }
    }
}

/// LSP `SymbolKind` integer values.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum SymbolKind {
    Class = 5,
    Method = 6,
    Field = 8,
    Function = 12,
    Variable = 13,
    Constant = 14,
}

#[derive(Debug, Clone)]
pub struct IndexedSymbol {
    pub name: String,
    pub detail: String,
    pub kind: SymbolKind,
    pub container: String,
    pub path: PathBuf,
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

/// Complete indexed view of a DM environment.
pub struct WorkspaceIndex {
    pub dme_path: PathBuf,
    pub env_dir: PathBuf,
    pub active_defines: Vec<(String, String)>,
    pub tree: ObjectTree,
    pub files: FileList,
    pub file_paths: HashMap<FileId, PathBuf>,
    pub path_to_file_id: HashMap<PathBuf, FileId>,
    pub diagnostics: HashMap<PathBuf, Vec<DiagnosticEntry>>,
    pub macros: HashMap<String, MacroInfo>,
    pub file_symbols: HashMap<PathBuf, Vec<IndexedSymbol>>,
    pub all_symbols: Vec<IndexedSymbol>,
    pub proc_ranges_by_file: HashMap<PathBuf, Vec<ProcRange>>,
    pub included_files: Vec<PathBuf>,
    pub stats: IndexStats,
    pub(crate) semantic_cache: std::sync::OnceLock<crate::checker::SemanticPrecompute>,
    pub(crate) dmi_diag_cache: std::sync::OnceLock<BTreeMap<PathBuf, Vec<Value>>>,
}

impl WorkspaceIndex {
    /// Parse and index `dme_path` with optional preprocessor defines and
    /// in-memory unsaved buffer overlays.
    pub fn build(
        dme_path: &Path,
        defines: &[(String, String)],
        overlays: &HashMap<PathBuf, String>,
    ) -> Result<Self> {
        let start = Instant::now();
        let dme_path = normalize_path(dme_path);
        let env_dir = dme_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        let ctx = dm::Context::default();
        let byte_overlays: HashMap<PathBuf, Vec<u8>> = overlays
            .iter()
            .map(|(p, text)| (p.clone(), text.as_bytes().to_vec()))
            .collect();

        let mut pp = dm::preprocessor::Preprocessor::with_overlays(
            &ctx,
            dme_path.clone(),
            true,
            byte_overlays,
        )
        .map_err(|e| anyhow::anyhow!("failed to open {}: {}", dme_path.display(), e.description()))?;
        pp.record_history();

        // Apply explicit CLI/LSP defines, dmrun.json defines, and engine capability defines.
        let mut seen_defs = HashSet::new();
        let mut active_defines: Vec<(String, String)> = Vec::new();
        for (name, val) in defines {
            if seen_defs.insert(name.clone()) {
                pp.define(name, val);
                active_defines.push((name.clone(), val.clone()));
            }
        }
        for (name, val) in load_dmrun_defines(&env_dir) {
            if seen_defs.insert(name.clone()) {
                pp.define(&name, &val);
                active_defines.push((name, val));
            }
        }
        if !seen_defs.contains("CBT") && detects_ss13_cbt(&dme_path) {
            seen_defs.insert("CBT".to_owned());
            pp.define("CBT", "");
            active_defines.push(("CBT".to_owned(), String::new()));
        }
        if seen_defs.insert("DMRUN_CAP_MOVEMENT_TRACE".to_owned()) {
            pp.define("DMRUN_CAP_MOVEMENT_TRACE", "");
            active_defines.push(("DMRUN_CAP_MOVEMENT_TRACE".to_owned(), String::new()));
        }

        let tree = dm::parser::parse(&ctx, dm::indents::IndentProcessor::new(&ctx, pp.by_ref()));
        let files = ctx.clone_file_list();
        let raw_errors = ctx.take_errors();
        let deps = pp.take_dependencies();
        let macro_history = pp.take_history();

        let mut file_paths = HashMap::new();
        let mut path_to_file_id = HashMap::new();
        for (id, registered) in files.iter_with_ids() {
            let abs = if registered.is_absolute() {
                normalize_path(registered)
            } else {
                normalize_path(&env_dir.join(registered))
            };
            path_to_file_id.insert(abs.clone(), id);
            file_paths.insert(id, abs);
        }

        let included_files: Vec<PathBuf> = deps
            .as_ref()
            .map(|d| d.included_files().map(normalize_path).collect())
            .unwrap_or_else(|| file_paths.values().cloned().collect());

        // Diagnostics grouped by canonical file path.
        let mut diagnostics: HashMap<PathBuf, Vec<DiagnosticEntry>> = HashMap::new();
        let mut error_count = 0usize;
        let mut warning_count = 0usize;
        let mut total_diagnostics = raw_errors.len();
        for err in raw_errors {
            match err.severity() {
                Severity::Error => error_count += 1,
                Severity::Warning => warning_count += 1,
                Severity::Info | Severity::Hint => {}
            }
            let loc = err.location();
            let path = file_paths
                .get(&loc.file)
                .cloned()
                .unwrap_or_else(|| dme_path.clone());
            let notes = err
                .notes()
                .iter()
                .map(|note| DiagnosticNoteEntry {
                    path: file_paths.get(&note.location.file).cloned(),
                    line: note.location.line.saturating_sub(1),
                    column: note.location.column.saturating_sub(1) as u32,
                    message: note.description.clone(),
                })
                .collect();
            diagnostics.entry(path.clone()).or_default().push(DiagnosticEntry {
                path,
                line: loc.line.saturating_sub(1),
                column: loc.column.saturating_sub(1) as u32,
                severity: err.severity(),
                message: err.description().to_owned(),
                notes,
            });
        }

        // Macros from the preprocessor.
        let mut macros = HashMap::new();
        let mut file_symbols: HashMap<PathBuf, Vec<IndexedSymbol>> = HashMap::new();
        let mut all_symbols: Vec<IndexedSymbol> = Vec::new();
        let mut user_macros = 0usize;

        for (name, (loc, def)) in pp.defines().iter() {
            let is_builtin = loc.is_builtins();
            let path = file_paths.get(&loc.file).cloned();
            let signature = def.display_with_name(name).to_string();
            let (body, params, variadic, is_function) = macro_parts(def);
            if !is_builtin {
                user_macros += 1;
                if let Some(p) = &path {
                    let line0 = loc.line.saturating_sub(1);
                    let col0 = loc.column.saturating_sub(1) as u32;
                    let sym = IndexedSymbol {
                        name: name.to_owned(),
                        detail: signature.clone(),
                        kind: SymbolKind::Constant,
                        container: "(macro)".to_owned(),
                        path: p.clone(),
                        start_line: line0,
                        start_col: col0,
                        end_line: line0,
                        end_col: col0 + name.len() as u32,
                    };
                    file_symbols.entry(p.clone()).or_default().push(sym.clone());
                    all_symbols.push(sym);
                }
            }
            macros.insert(
                name.to_owned(),
                MacroInfo {
                    name: name.to_owned(),
                    location: *loc,
                    path,
                    signature,
                    body,
                    params,
                    variadic,
                    is_builtin,
                    is_function,
                    is_undef_scoped: false,
                },
            );
        }
        // Preserve file-scoped `#define` + `#undef` macros (e.g. LINDA_turf_tile.dm helpers)
        // so hover, goto_definition, and search still find them instead of vanishing.
        if let Some(ref hist) = macro_history {
            for (name, loc, def) in hist.iter_defines() {
                if macros.contains_key(name) || loc.is_builtins() {
                    continue;
                }
                let path = file_paths.get(&loc.file).cloned();
                let signature = def.display_with_name(name).to_string();
                let (body, params, variadic, is_function) = macro_parts(def);
                user_macros += 1;
                if let Some(p) = &path {
                    let line0 = loc.line.saturating_sub(1);
                    let col0 = loc.column.saturating_sub(1) as u32;
                    let sym = IndexedSymbol {
                        name: name.to_owned(),
                        detail: signature.clone(),
                        kind: SymbolKind::Constant,
                        container: "(file-macro)".to_owned(),
                        path: p.clone(),
                        start_line: line0,
                        start_col: col0,
                        end_line: line0,
                        end_col: col0 + name.len() as u32,
                    };
                    file_symbols.entry(p.clone()).or_default().push(sym.clone());
                    all_symbols.push(sym);
                }
                macros.insert(
                    name.to_owned(),
                    MacroInfo {
                        name: name.to_owned(),
                        location: loc,
                        path,
                        signature,
                        body,
                        params,
                        variadic,
                        is_builtin: false,
                        is_function,
                        is_undef_scoped: true,
                    },
                );
            }
        }

        // Walk the ObjectTree to index types, vars, procs, and proc line ranges.
        let mut types_count = 0usize;
        let mut procs_count = 0usize;
        let mut vars_count = 0usize;
        let mut proc_ranges_by_file: HashMap<PathBuf, Vec<ProcRange>> = HashMap::new();

        for ty in tree.iter_types() {
            if !ty.is_root() {
                types_count += 1;
                if !ty.location.is_builtins() {
                    if let Some(p) = file_paths.get(&ty.location.file) {
                        let line0 = ty.location.line.saturating_sub(1);
                        let col0 = ty.location.column.saturating_sub(1) as u32;
                        let sym = IndexedSymbol {
                            name: ty.path.clone(),
                            detail: ty
                                .parent_type_without_root()
                                .map(|parent| format!("extends {}", parent.path))
                                .unwrap_or_default(),
                            kind: SymbolKind::Class,
                            container: ty.parent_path_str().to_owned(),
                            path: p.clone(),
                            start_line: line0,
                            start_col: col0,
                            end_line: line0,
                            end_col: col0 + ty.name().len() as u32,
                        };
                        file_symbols.entry(p.clone()).or_default().push(sym.clone());
                        all_symbols.push(sym);
                    }
                }
            }

            let container = if ty.is_root() {
                "(global)".to_owned()
            } else {
                ty.path.clone()
            };

            for (var_name, var) in ty.vars.iter() {
                vars_count += 1;
                let loc = var
                    .declaration
                    .as_ref()
                    .map(|d| d.location)
                    .unwrap_or(var.value.location);
                if loc.is_builtins() {
                    continue;
                }
                if let Some(p) = file_paths.get(&loc.file) {
                    let line0 = loc.line.saturating_sub(1);
                    let col0 = loc.column.saturating_sub(1) as u32;
                    let is_const = var
                        .declaration
                        .as_ref()
                        .is_some_and(|d| d.var_type.flags.is_const());
                    let kind = if is_const {
                        SymbolKind::Constant
                    } else if ty.is_root() {
                        SymbolKind::Variable
                    } else {
                        SymbolKind::Field
                    };
                    let detail = format_var_detail(var_name, var);
                    let sym = IndexedSymbol {
                        name: var_name.clone(),
                        detail,
                        kind,
                        container: container.clone(),
                        path: p.clone(),
                        start_line: line0,
                        start_col: col0,
                        end_line: line0,
                        end_col: col0 + var_name.len() as u32,
                    };
                    file_symbols.entry(p.clone()).or_default().push(sym.clone());
                    all_symbols.push(sym);
                }
            }

            for (proc_name, type_proc) in ty.procs.iter() {
                let decl = type_proc
                    .declaration
                    .as_deref()
                    .or_else(|| ty.get_proc_declaration(proc_name));
                let kind = decl.map(|d| d.kind).unwrap_or(ProcDeclKind::Proc);
                let mut first_def_by_file: HashMap<PathBuf, u32> = HashMap::new();
                for (val_idx, proc_val) in type_proc.value.iter().enumerate() {
                    procs_count += 1;
                    if proc_val.location.is_builtins() {
                        continue;
                    }
                    let Some(p) = file_paths.get(&proc_val.location.file) else {
                        continue;
                    };
                    // Flag accidental same-file duplicate proc definitions (merge/copy-paste bugs),
                    // while permitting intentional DM same-file `..()` override chains,
                    // `CAN_BE_REDEFINED(TRUE)`, and macro-generated helpers (`GLOBAL_PROTECT` -> `InitGlobal*`).
                    if let Some(&first_line1) = first_def_by_file.get(p) {
                        let is_macro_generated = proc_name.starts_with("InitGlobal")
                            || proc_name.starts_with("__");
                        let chains_to_parent = proc_val
                            .code
                            .as_deref()
                            .is_some_and(block_calls_parent);
                        let can_be_redefined = type_proc.value.iter().any(|pv| {
                            pv.code.as_deref().is_some_and(|blk| {
                                blk.iter().any(|st| {
                                    matches!(
                                        &st.elem,
                                        dm::ast::Statement::Setting { name, value, .. }
                                            if name == "SpacemanDMM_can_be_redefined"
                                                && !matches!(value.as_term(), Some(dm::ast::Term::Int(0)) | Some(dm::ast::Term::Null))
                                    )
                                })
                            })
                        });
                        if first_line1 != proc_val.location.line
                            && !is_macro_generated
                            && !chains_to_parent
                            && !can_be_redefined
                        {
                            warning_count += 1;
                            total_diagnostics += 1;
                            let qualified = if ty.is_root() {
                                format!("/proc/{proc_name}")
                            } else {
                                format!("{}/{proc_name}", ty.path)
                            };
                            diagnostics.entry(p.clone()).or_default().push(DiagnosticEntry {
                                path: p.clone(),
                                line: proc_val.location.line.saturating_sub(1),
                                column: proc_val.location.column.saturating_sub(1) as u32,
                                severity: Severity::Warning,
                                message: format!(
                                    "duplicate proc definition '{qualified}' in same file without calling ..() (first defined on line {first_line1})"
                                ),
                                notes: vec![DiagnosticNoteEntry {
                                    path: Some(p.clone()),
                                    line: first_line1.saturating_sub(1),
                                    column: 0,
                                    message: format!("first definition of '{qualified}'"),
                                }],
                            });
                        }
                    } else {
                        first_def_by_file.insert(p.clone(), proc_val.location.line);
                    }
                    let mut end_line = proc_val.location.line;
                    let mut locals = Vec::new();
                    for param in proc_val.parameters.iter() {
                        locals.push(LocalVarInfo {
                            name: param.name.clone(),
                            type_path: param.var_type.type_path.to_vec(),
                            location: param.location,
                            is_param: true,
                            input_type: param.input_type,
                        });
                    }
                    if let Some(block) = proc_val.code.as_deref() {
                        inspect_block(block, proc_val.location.file, &mut end_line, &mut locals);
                    }
                    let is_override = type_proc.declaration.is_none() || val_idx > 0;
                    let sig = format_proc_signature(&ty.path, proc_name, decl, proc_val);

                    let start_line0 = proc_val.location.line.saturating_sub(1);
                    let start_col0 = proc_val.location.column.saturating_sub(1) as u32;
                    let end_line0 = end_line.saturating_sub(1).max(start_line0);
                    let sym = IndexedSymbol {
                        name: proc_name.clone(),
                        detail: sig,
                        kind: if ty.is_root() {
                            SymbolKind::Function
                        } else {
                            SymbolKind::Method
                        },
                        container: container.clone(),
                        path: p.clone(),
                        start_line: start_line0,
                        start_col: start_col0,
                        end_line: end_line0,
                        end_col: if end_line0 == start_line0 {
                            start_col0 + proc_name.len() as u32
                        } else {
                            0
                        },
                    };
                    file_symbols.entry(p.clone()).or_default().push(sym.clone());
                    all_symbols.push(sym);

                    proc_ranges_by_file.entry(p.clone()).or_default().push(ProcRange {
                        type_path: ty.path.clone(),
                        proc_name: proc_name.clone(),
                        kind,
                        is_override,
                        start_line: proc_val.location.line,
                        start_col: proc_val.location.column,
                        end_line,
                        params: proc_val.parameters.iter().map(|p| p.name.clone()).collect(),
                        locals,
                    });
                }
            }
        }

        for ranges in proc_ranges_by_file.values_mut() {
            ranges.sort_by_key(|r| (r.start_line, r.start_col));
        }

        // Extend every proc's `end_line` through trailing multi-line statements / paren calls
        // (e.g. a trailing multi-line `RegisterSignals(\n...\n)` whose AST node location only
        // records its opening line). Uses the OS page cache from preprocessing; very fast.
        for (file_path, ranges) in proc_ranges_by_file.iter_mut() {
            if ranges.is_empty() {
                continue;
            }
            let text_opt = overlays
                .get(file_path)
                .cloned()
                .or_else(|| fs::read_to_string(file_path).ok());
            let Some(text) = text_opt else {
                continue;
            };
            let lines: Vec<&str> = text.lines().collect();
            let n_lines = lines.len();
            let len = ranges.len();
            for idx in 0..len {
                let start1 = ranges[idx].start_line as usize;
                if start1 == 0 || start1 > n_lines {
                    continue;
                }
                let next_proc_start1 = if idx + 1 < len {
                    (ranges[idx + 1].start_line as usize).saturating_sub(1)
                } else {
                    n_lines
                };
                let header_indent = leading_indent(lines[start1 - 1]);
                let mut cur_end1 = (ranges[idx].end_line as usize).max(start1).min(next_proc_start1);
                // Track open parens/brackets/braces and `\` line continuations from `start1`.
                let mut paren_depth: i32 = 0;
                let mut prev_continued = false;
                for l1 in start1..=cur_end1 {
                    let line = lines[l1 - 1];
                    update_delim_balance(line, &mut paren_depth);
                    prev_continued = line.trim_end().ends_with('\\');
                }
                let mut last_code_line1 = cur_end1;
                for l1 in (cur_end1 + 1)..=next_proc_start1 {
                    let line = lines[l1 - 1];
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if trimmed.starts_with("//") || trimmed.starts_with('#') {
                        if paren_depth > 0 || prev_continued {
                            last_code_line1 = l1;
                        }
                        continue;
                    }
                    let indent = leading_indent(line);
                    if paren_depth > 0 || prev_continued || indent > header_indent {
                        update_delim_balance(line, &mut paren_depth);
                        prev_continued = line.trim_end().ends_with('\\');
                        last_code_line1 = l1;
                    } else {
                        break;
                    }
                }
                cur_end1 = last_code_line1;
                ranges[idx].end_line = cur_end1 as u32;
            }
        }

        for syms in file_symbols.values_mut() {
            syms.sort_by_key(|s| (s.start_line, s.start_col, s.name.clone()));
        }

        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let stats = IndexStats {
            dme_path: dme_path.display().to_string(),
            files: files.len(),
            types: types_count,
            procs: procs_count,
            vars: vars_count,
            macros: macros.len(),
            user_macros,
            symbols: all_symbols.len(),
            diagnostics: total_diagnostics,
            errors: error_count,
            warnings: warning_count,
            elapsed_ms,
        };

        Ok(Self {
            dme_path,
            env_dir,
            active_defines,
            tree,
            files,
            file_paths,
            path_to_file_id,
            diagnostics,
            macros,
            file_symbols,
            all_symbols,
            proc_ranges_by_file,
            included_files,
            stats,
            semantic_cache: std::sync::OnceLock::new(),
            dmi_diag_cache: std::sync::OnceLock::new(),
        })
    }

    /// Resolve a `dm::Location` into an absolute canonical `PathBuf`.
    pub fn location_path(&self, loc: Location) -> Option<&PathBuf> {
        if loc.is_builtins() {
            return None;
        }
        self.file_paths.get(&loc.file)
    }

    /// Convert a `dm::Location` into an LSP `Location` JSON object.
    pub fn to_lsp_location(&self, loc: Location, ident_len: usize) -> Option<Value> {
        let path = self.location_path(loc)?;
        let uri = path_to_uri(path)?;
        let line = loc.line.saturating_sub(1);
        let col = loc.column.saturating_sub(1) as u32;
        Some(json!({
            "uri": uri,
            "range": {
                "start": { "line": line, "character": col },
                "end": { "line": line, "character": col + ident_len as u32 }
            }
        }))
    }

    /// Find the enclosing `ProcRange` covering 1-based `line` in `path`.
    pub fn proc_at(&self, path: &Path, line_1based: u32) -> Option<&ProcRange> {
        let key = normalize_path(path);
        let ranges = self.proc_ranges_by_file.get(&key)?;
        // Pick the tightest matching range (largest start_line <= line <= end_line).
        ranges
            .iter()
            .filter(|r| line_1based >= r.start_line && line_1based <= r.end_line)
            .max_by_key(|r| r.start_line)
    }

    /// Find the first `ProcRange` matching a type/proc pattern (for DAP stack resolution).
    pub fn find_proc_location(&self, pattern: &str) -> Option<(PathBuf, &ProcRange)> {
        let normalized = pattern.trim();
        let (want_type, want_name) = match normalized.rsplit_once('/') {
            Some((t, n)) => (t, n),
            None => ("", normalized),
        };
        let want_type = want_type
            .strip_suffix("/proc")
            .or_else(|| want_type.strip_suffix("/verb"))
            .unwrap_or(want_type);

        for (path, ranges) in &self.proc_ranges_by_file {
            for r in ranges {
                if r.proc_name == want_name && r.type_path == want_type {
                    return Some((path.clone(), r));
                }
            }
        }
        // Fallback: match by proc name suffix.
        for (path, ranges) in &self.proc_ranges_by_file {
            for r in ranges {
                if r.proc_name == want_name {
                    return Some((path.clone(), r));
                }
            }
        }
        None
    }

    /// Read text for a file, preferring active editor overlays over disk.
    pub fn read_text(&self, path: &Path, overlays: &HashMap<PathBuf, String>) -> Option<String> {
        let norm = normalize_path(path);
        if let Some(text) = overlays.get(&norm) {
            return Some(text.clone());
        }
        fs::read_to_string(&norm).ok()
    }

    /// Infer the enclosing DM type path at `(path, line_1based)`.
    pub fn enclosing_type_at(
        &self,
        path: &Path,
        line_1based: u32,
        text: &str,
    ) -> (String, Option<&ProcRange>) {
        if let Some(proc_range) = self.proc_at(path, line_1based) {
            return (proc_range.type_path.clone(), Some(proc_range));
        }
        // Scan backwards through indentation levels to infer the active type header.
        let lines: Vec<&str> = text.lines().collect();
        let idx = (line_1based as usize)
            .saturating_sub(1)
            .min(lines.len().saturating_sub(1));
        if lines.is_empty() {
            return (String::new(), None);
        }
        let mut target_indent = leading_indent(lines[idx]);
        let mut segments: Vec<String> = Vec::new();
        for i in (0..=idx).rev() {
            let line = lines[i];
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
                continue;
            }
            let ind = leading_indent(line);
            if i == idx && trimmed.starts_with('/') && !trimmed.contains('(') && !trimmed.contains('=') {
                if let Some(path_part) = extract_header_type_path(trimmed) {
                    if self.tree.find(&path_part).is_some() {
                        return (path_part, None);
                    }
                }
            }
            if ind < target_indent || (i < idx && ind == 0 && target_indent == 0 && trimmed.starts_with('/')) {
                if let Some(header) = extract_header_type_path(trimmed) {
                    if header.starts_with('/') {
                        let mut full = header.clone();
                        for seg in segments.iter().rev() {
                            if !matches!(seg.as_str(), "var" | "proc" | "verb") {
                                full.push('/');
                                full.push_str(seg);
                            }
                        }
                        if self.tree.find(&full).is_some() {
                            return (full, None);
                        }
                        if self.tree.find(&header).is_some() {
                            return (header, None);
                        }
                        break;
                    } else {
                        segments.push(header);
                    }
                }
                if ind == 0 {
                    break;
                }
                target_indent = ind;
            }
        }
        (String::new(), None)
    }

    /// Resolve `textDocument/definition` at `(path, line_0based, col_0based)`.
    pub fn goto_definition(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<Value> {
        let text = self.read_text(path, overlays)?;
        let line_str = text.lines().nth(line0 as usize)?;

        // Special case: `#include "path/to/file.dm"`
        if let Some(inc_target) = extract_include_path(line_str, col0 as usize) {
            let base = path.parent().unwrap_or(&self.env_dir);
            let candidates = [base.join(&inc_target), self.env_dir.join(&inc_target)];
            for cand in candidates {
                if cand.is_file() {
                    if let Some(uri) = path_to_uri(&cand) {
                        return Some(json!({
                            "uri": uri,
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 0 }
                            }
                        }));
                    }
                }
            }
        }

        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);
        let byte_col = char_col_to_byte(line_str, col0 as usize);

        // Special case: `..()` parent proc call
        if cursor_on_parent_call(line_str, byte_col) {
            if let Some(pr) = enclosing_proc {
                if let Some((_, _, loc)) = self.resolve_parent_proc_info(pr) {
                    if !loc.is_builtins() {
                        return self.to_lsp_location(loc, pr.proc_name.len());
                    }
                }
            }
            return None;
        }

        // Special case: `TYPE_PROC_REF(/type, proc)` / `PROC_REF(proc)` / `GLOBAL_PROC_REF(proc)`
        if let Some((owner_type, proc_name)) =
            extract_proc_ref_target(line_str, byte_col, &current_type)
        {
            let owner_ty = if owner_type.is_empty() {
                Some(self.tree.root())
            } else {
                self.tree.find(&owner_type)
            };
            if let Some(ty) = owner_ty {
                if let Some(proc_ref) = ty.get_proc(&proc_name) {
                    if !proc_ref.location.is_builtins() {
                        return self.to_lsp_location(proc_ref.location, proc_name.len());
                    }
                }
            }
        }

        // Special case: named argument in `AddComponent(/datum/component/foo, kw = val)` / `AddElement(...)`
        // (supports both single-line and multi-line `\` / paren calls).
        let all_lines: Vec<&str> = text.lines().collect();
        if let Some((comp_type, arg_name)) =
            extract_component_named_arg_multiline(&all_lines, line0 as usize, byte_col)
        {
            if let Some((loc, _)) = self.resolve_component_init_param(&comp_type, &arg_name) {
                if !loc.is_builtins() {
                    return self.to_lsp_location(loc, arg_name.len());
                }
            }
        }

        // Special case: non-`src` receiver field macro (`COOLDOWN_START(vim_mecha, sound_cooldown, ...)`,
        // `VARSET_CALLBACK(SSticker, force_ending, ...)`, `NAMEOF(target, var)`).
        if let Some((recv_expr, field_name)) =
            extract_macro_receiver_field(&all_lines, line0 as usize, byte_col)
        {
            if let Some(recv_ty) = self.resolve_receiver_type(&recv_expr, &current_type, enclosing_proc) {
                if let Some(loc) = self.resolve_member_definition(recv_ty, &field_name, false) {
                    return Some(loc);
                }
            }
        }

        let ctx = analyze_cursor(line_str, col0 as usize)?;
        let prefer_proc = cursor_ident_followed_by_open_paren(line_str, col0 as usize);

        match ctx {
            CursorTarget::Path { prefix, full } => {
                // Try prefix first (if user clicked on `/obj/toy` inside `/obj/toy/mech`),
                // then full path.
                for candidate in [&prefix, &full] {
                    if let Some(loc) = self.resolve_path_definition(candidate, &current_type, prefer_proc) {
                        return Some(loc);
                    }
                }
                // Fallback for `var/<name>` or `var/<type>/<name>` declarations where
                // `analyze_cursor` stripped `var/` into `/<...>/<name>`.
                if let Some(leaf) = prefix.rsplit('/').next().filter(|s| !s.is_empty()) {
                    if let Some(pr) = enclosing_proc {
                        if let Some(local) = pr.locals.iter().find(|l| l.name == leaf) {
                            if !local.location.is_builtins() {
                                return self.to_lsp_location(local.location, leaf.len());
                            }
                        }
                    }
                    if !current_type.is_empty() {
                        if let Some(ty) = self.tree.find(&current_type) {
                            if let Some(loc) = self.resolve_member_definition(ty, leaf, prefer_proc) {
                                return Some(loc);
                            }
                        }
                    }
                }
                None
            }
            CursorTarget::Member { receiver, member } => {
                let recv_ty = self
                    .resolve_receiver_type(&receiver, &current_type, enclosing_proc)
                    .or_else(|| self.resolve_overlay_local_type(&text, line0 as usize, &receiver));
                if let Some(recv_ty) = recv_ty {
                    if let Some(loc) = self.resolve_member_definition(recv_ty, &member, prefer_proc) {
                        return Some(loc);
                    }
                }
                // Dotted macro calls like `who.AddComponent(...)` expand macros before member lookup.
                if let Some(m) = self.macros.get(&member) {
                    if !m.is_builtin {
                        return self.to_lsp_location(m.location, member.len());
                    }
                }
                self.fallback_symbol_definition(&member)
            }
            CursorTarget::Ident(ident) => {
                // 1. Macro definition
                if let Some(m) = self.macros.get(&ident) {
                    if !m.is_builtin {
                        return self.to_lsp_location(m.location, ident.len());
                    }
                }
                // 2. Local variable / parameter inside enclosing proc
                if let Some(pr) = enclosing_proc {
                    if let Some(local) = pr.locals.iter().find(|l| l.name == ident) {
                        if !local.location.is_builtins() {
                            return self.to_lsp_location(local.location, ident.len());
                        }
                    }
                }
                // 3. Member proc or var on enclosing type
                if !current_type.is_empty() {
                    if let Some(ty) = self.tree.find(&current_type) {
                        if let Some(loc) = self.resolve_member_definition(ty, &ident, prefer_proc) {
                            return Some(loc);
                        }
                    }
                }
                // 4. Global proc or var on root
                if let Some(loc) = self.resolve_member_definition(self.tree.root(), &ident, prefer_proc) {
                    return Some(loc);
                }
                // 5. Top-level type name (e.g. `mob`, `turf`)
                let as_abs = format!("/{ident}");
                if let Some(ty) = self.tree.find(&as_abs) {
                    if !ty.location.is_builtins() {
                        return self.to_lsp_location(ty.location, ident.len());
                    }
                }
                // 6. Workspace fallback for untyped calls
                self.fallback_symbol_definition(&ident)
            }
        }
    }

    fn resolve_path_definition(
        &self,
        raw_path: &str,
        current_type: &str,
        prefer_proc: bool,
    ) -> Option<Value> {
        let norm = normalize_dm_path(raw_path, current_type);
        // Check explicit `/type/proc/name`, `/type/verb/name`, `/type/var/name`
        if let Some((owner, marker, name)) = split_member_path(&norm) {
            let ty = if owner.is_empty() {
                self.tree.root()
            } else {
                self.tree.find(owner)?
            };
            return match marker {
                "proc" | "verb" => {
                    let proc_ref = ty.get_proc(name)?;
                    if !proc_ref.location.is_builtins() {
                        self.to_lsp_location(proc_ref.location, name.len())
                    } else {
                        None
                    }
                }
                "var" => {
                    let loc = ty
                        .get_var_declaration(name)
                        .map(|d| d.location)
                        .or_else(|| ty.get_value(name).map(|v| v.location))?;
                    if !loc.is_builtins() {
                        self.to_lsp_location(loc, name.len())
                    } else {
                        None
                    }
                }
                _ => None,
            };
        }
        // Check direct type path `/a/b/c`
        if let Some(ty) = self.tree.find(&norm) {
            if !ty.location.is_builtins() {
                return self.to_lsp_location(ty.location, ty.name().len());
            }
        }
        // Check shorthand proc/var path like `/mob/player/Login` or `/obj/toy/Click`
        if let Some((owner, name)) = norm.rsplit_once('/') {
            let ty = if owner.is_empty() {
                self.tree.root()
            } else {
                self.tree.find(owner)?
            };
            if let Some(loc) = self.resolve_member_definition(ty, name, prefer_proc) {
                return Some(loc);
            }
        }
        None
    }

    fn resolve_member_definition(
        &self,
        ty: TypeRef<'_>,
        name: &str,
        prefer_proc: bool,
    ) -> Option<Value> {
        let lookup_proc = || {
            ty.get_proc(name)
                .filter(|p| !p.location.is_builtins())
                .and_then(|p| self.to_lsp_location(p.location, name.len()))
        };
        let lookup_var = || {
            ty.get_var_declaration(name)
                .filter(|d| !d.location.is_builtins())
                .and_then(|d| self.to_lsp_location(d.location, name.len()))
                .or_else(|| {
                    ty.get_value(name)
                        .filter(|v| !v.location.is_builtins())
                        .and_then(|v| self.to_lsp_location(v.location, name.len()))
                })
        };
        if prefer_proc {
            lookup_proc().or_else(lookup_var)
        } else {
            lookup_var().or_else(lookup_proc)
        }
    }

    fn fallback_symbol_definition(&self, ident: &str) -> Option<Value> {
        let sym = self.all_symbols.iter().find(|s| s.name == ident)?;
        let uri = path_to_uri(&sym.path)?;
        Some(json!({
            "uri": uri,
            "range": {
                "start": { "line": sym.start_line, "character": sym.start_col },
                "end": { "line": sym.start_line, "character": sym.start_col + sym.name.len() as u32 }
            }
        }))
    }

    /// Resolve `textDocument/hover` at `(path, line_0based, col_0based)`.
    pub fn hover(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<Value> {
        // Check DMI resource literal (`'icons/foo.dmi'`) or `icon_state = "bar"` first.
        if let Some(icon_md) = self.hover_icon_literal(path, line0, col0, overlays) {
            return Some(json!({
                "contents": {
                    "kind": "markdown",
                    "value": icon_md
                }
            }));
        }
        let text = self.read_text(path, overlays)?;
        let line_str = text.lines().nth(line0 as usize)?;
        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);
        let byte_col = char_col_to_byte(line_str, col0 as usize);

        // Special case: `..()` parent proc call hover
        if cursor_on_parent_call(line_str, byte_col) {
            if let Some(pr) = enclosing_proc {
                if let Some((owner_path, sig, loc)) = self.resolve_parent_proc_info(pr) {
                    let mut lines = vec![format!("```dm\n{sig}\n```")];
                    lines.push(format!("Parent proc invoked by `..()` (from `{}`)", if owner_path.is_empty() { "(global)" } else { &owner_path }));
                    if let Some(doc) = self.doc_for_location(loc, overlays) {
                        lines.push(doc);
                    }
                    if let Some(where_str) = self.format_loc_brief(loc) {
                        lines.push(format!("Defined at `{where_str}`"));
                    } else if loc.is_builtins() {
                        lines.push("Built-in DM proc".to_owned());
                    }
                    return Some(json!({
                        "contents": { "kind": "markdown", "value": lines.join("\n\n") }
                    }));
                }
            }
            return None;
        }

        // Special case: `TYPE_PROC_REF(/type, proc)` / `PROC_REF(proc)` / `GLOBAL_PROC_REF(proc)`
        if let Some((owner_type, proc_name)) =
            extract_proc_ref_target(line_str, byte_col, &current_type)
        {
            let owner_ty = if owner_type.is_empty() {
                Some(self.tree.root())
            } else {
                self.tree.find(&owner_type)
            };
            if let Some(proc_ref) = owner_ty.and_then(|ty| ty.get_proc(&proc_name)) {
                return Some(json!({
                    "contents": {
                        "kind": "markdown",
                        "value": self.format_proc_hover(proc_ref, overlays)
                    }
                }));
            }
        }

        // Special case: named argument in `AddComponent(/datum/component/foo, kw = val)` / `AddElement(...)`
        // (supports both single-line and multi-line `\` / paren calls).
        let all_lines: Vec<&str> = text.lines().collect();
        if let Some((comp_type, arg_name)) =
            extract_component_named_arg_multiline(&all_lines, line0 as usize, byte_col)
        {
            if let Some((loc, param_sig)) = self.resolve_component_init_param(&comp_type, &arg_name) {
                let mut lines = vec![format!("```dm\n{param_sig}\n```")];
                let init_name = if comp_type.starts_with("/datum/element") { "Attach" } else { "Initialize" };
                lines.push(format!("Named parameter of `{comp_type}/proc/{init_name}`"));
                if let Some(where_str) = self.format_loc_brief(loc) {
                    lines.push(format!("Defined at `{where_str}`"));
                }
                return Some(json!({
                    "contents": { "kind": "markdown", "value": lines.join("\n\n") }
                }));
            }
        }

        // Special case: non-`src` receiver field macro (`COOLDOWN_START(vim_mecha, sound_cooldown, ...)`,
        // `VARSET_CALLBACK(SSticker, force_ending, ...)`, `NAMEOF(target, var)`).
        if let Some((recv_expr, field_name)) =
            extract_macro_receiver_field(&all_lines, line0 as usize, byte_col)
        {
            if let Some(recv_ty) = self.resolve_receiver_type(&recv_expr, &current_type, enclosing_proc) {
                if let Some(md) = self.hover_member(recv_ty, &field_name, false, overlays) {
                    return Some(json!({
                        "contents": { "kind": "markdown", "value": md }
                    }));
                }
            }
        }

        let ctx = analyze_cursor(line_str, col0 as usize)?;
        let prefer_proc = cursor_ident_followed_by_open_paren(line_str, col0 as usize);

        let markdown = match ctx {
            CursorTarget::Path { prefix, full } => self
                .hover_path(&prefix, &current_type, prefer_proc, overlays)
                .or_else(|| self.hover_path(&full, &current_type, prefer_proc, overlays))
                .or_else(|| {
                    let leaf = prefix.rsplit('/').next().filter(|s| !s.is_empty())?;
                    if let Some(local) =
                        enclosing_proc.and_then(|pr| pr.locals.iter().find(|l| l.name == leaf))
                    {
                        return Some(self.format_local_hover(local, enclosing_proc.unwrap()));
                    }
                    (!current_type.is_empty())
                        .then(|| self.tree.find(&current_type))
                        .flatten()
                        .and_then(|ty| self.hover_member(ty, leaf, prefer_proc, overlays))
                })?,
            CursorTarget::Member { receiver, member } => {
                let recv_ty = self
                    .resolve_receiver_type(&receiver, &current_type, enclosing_proc)
                    .or_else(|| self.resolve_overlay_local_type(&text, line0 as usize, &receiver));
                if let Some(recv_ty) = recv_ty {
                    if let Some(md) = self.hover_member(recv_ty, &member, prefer_proc, overlays) {
                        md
                    } else if let Some(m) = self.macros.get(&member) {
                        self.format_macro_hover_at(m, line_str, byte_col, overlays)
                    } else {
                        return None;
                    }
                } else if let Some(m) = self.macros.get(&member) {
                    self.format_macro_hover_at(m, line_str, byte_col, overlays)
                } else {
                    return None;
                }
            }
            CursorTarget::Ident(ident) => {
                if let Some(m) = self.macros.get(&ident) {
                    self.format_macro_hover_at(m, line_str, byte_col, overlays)
                } else if let Some(local) = enclosing_proc.and_then(|pr| pr.locals.iter().find(|l| l.name == ident)) {
                    self.format_local_hover(local, enclosing_proc.unwrap())
                } else if let Some(md) = (!current_type.is_empty())
                    .then(|| self.tree.find(&current_type))
                    .flatten()
                    .and_then(|ty| self.hover_member(ty, &ident, prefer_proc, overlays))
                {
                    md
                } else if let Some(md) = self.hover_member(self.tree.root(), &ident, prefer_proc, overlays) {
                    md
                } else if let Some(ty) = self.tree.find(&format!("/{ident}")) {
                    self.format_type_hover(ty, overlays)
                } else {
                    return None;
                }
            }
        };

        Some(json!({
            "contents": {
                "kind": "markdown",
                "value": markdown
            }
        }))
    }

    fn hover_path(
        &self,
        raw_path: &str,
        current_type: &str,
        prefer_proc: bool,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<String> {
        let norm = normalize_dm_path(raw_path, current_type);
        if let Some((owner, marker, name)) = split_member_path(&norm) {
            let ty = if owner.is_empty() {
                self.tree.root()
            } else {
                self.tree.find(owner)?
            };
            return match marker {
                "proc" | "verb" => ty.get_proc(name).map(|p| self.format_proc_hover(p, overlays)),
                "var" => self.hover_var(ty, name, overlays),
                _ => None,
            };
        }
        if let Some(ty) = self.tree.find(&norm) {
            return Some(self.format_type_hover(ty, overlays));
        }
        if let Some((owner, name)) = norm.rsplit_once('/') {
            let ty = if owner.is_empty() {
                self.tree.root()
            } else {
                self.tree.find(owner)?
            };
            return self.hover_member(ty, name, prefer_proc, overlays);
        }
        None
    }

    fn hover_member(
        &self,
        ty: TypeRef<'_>,
        name: &str,
        prefer_proc: bool,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<String> {
        if prefer_proc {
            if let Some(proc_ref) = ty.get_proc(name) {
                return Some(self.format_proc_hover(proc_ref, overlays));
            }
            self.hover_var(ty, name, overlays)
        } else {
            if let Some(v) = self.hover_var(ty, name, overlays) {
                return Some(v);
            }
            ty.get_proc(name).map(|p| self.format_proc_hover(p, overlays))
        }
    }

    fn hover_var(
        &self,
        ty: TypeRef<'_>,
        name: &str,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<String> {
        let mut defining_ty = None;
        let mut owner_ty = None;
        let mut var_val = None;
        for parent in ty.iter_parent_types() {
            if let Some(tv) = parent.get().vars.get(name) {
                if owner_ty.is_none() {
                    owner_ty = Some(parent);
                    var_val = Some(&tv.value);
                }
                if tv.declaration.is_some() {
                    defining_ty = Some((parent, tv.declaration.as_deref().unwrap()));
                    break;
                }
            }
        }
        let val = var_val?;
        let owner = owner_ty?;
        let decl = defining_ty.map(|(_, d)| d);
        let mut header = String::from("var");
        if let Some(d) = decl {
            let vt = format_var_type(&d.var_type);
            if !vt.is_empty() {
                header.push('/');
                header.push_str(&vt);
            }
        }
        header.push('/');
        header.push_str(name);
        if let Some(constant) = &val.constant {
            header.push_str(" = ");
            header.push_str(&format_constant(constant));
        }

        let mut lines = vec![format!("```dm\n{header}\n```")];
        if !owner.is_root() {
            lines.push(format!("Member of `{}`", owner.path));
        } else {
            lines.push("Global variable".to_owned());
        }
        if let Some((def_ty, d)) = defining_ty {
            if def_ty.path != owner.path && !def_ty.is_root() {
                lines.push(format!("Declared on `{}`", def_ty.path));
            }
            if let Some(doc) = self.doc_for_location(d.location, overlays) {
                lines.push(doc);
            }
            if let Some(where_str) = self.format_loc_brief(d.location) {
                lines.push(format!("Defined at `{where_str}`"));
            }
        } else if let Some(where_str) = self.format_loc_brief(val.location) {
            lines.push(format!("Set at `{where_str}`"));
        }
        Some(lines.join("\n\n"))
    }

    fn format_type_hover(&self, ty: TypeRef<'_>, overlays: &HashMap<PathBuf, String>) -> String {
        let mut lines = vec![format!("```dm\n{}\n```", ty.pretty_path())];
        let chain: Vec<&str> = ty
            .iter_parent_types()
            .filter(|t| !t.is_root())
            .map(|t| t.get().path.as_str())
            .collect();
        if chain.len() > 1 {
            lines.push(format!("**Hierarchy:** `{}`", chain.join("` → `")));
        }
        let subtypes = ty.children().count();
        lines.push(format!(
            "Direct members: **{}** vars, **{}** procs, **{}** subtypes",
            ty.vars.len(),
            ty.procs.len(),
            subtypes
        ));
        if let Some(icon_md) = self.format_type_icon_markdown(ty) {
            lines.push(icon_md);
        }
        if let Some(doc) = self.doc_for_location(ty.location, overlays) {
            lines.push(doc);
        }
        if let Some(where_str) = self.format_loc_brief(ty.location) {
            lines.push(format!("Defined at `{where_str}`"));
        } else if ty.location.is_builtins() {
            lines.push("Built-in DM type".to_owned());
        }
        lines.join("\n\n")
    }

    fn format_proc_hover(&self, proc_ref: ProcRef<'_>, overlays: &HashMap<PathBuf, String>) -> String {
        let decl = proc_ref.get_declaration();
        let sig = format_proc_signature(&proc_ref.ty().path, proc_ref.name(), decl, proc_ref.get());
        let mut lines = vec![format!("```dm\n{sig}\n```")];

        let mut overrides = Vec::new();
        let mut cur = proc_ref.parent_proc();
        while let Some(parent) = cur {
            let p_path = if parent.ty().is_root() {
                format!("/proc/{}", parent.name())
            } else {
                format!("{}/proc/{}", parent.ty().path, parent.name())
            };
            overrides.push(p_path);
            cur = parent.parent_proc();
        }
        if !overrides.is_empty() {
            lines.push(format!("**Overrides:** `{}`", overrides.join("` → `")));
        }

        if let Some(doc) = self.doc_for_location(proc_ref.location, overlays) {
            lines.push(doc);
        }
        if let Some(where_str) = self.format_loc_brief(proc_ref.location) {
            lines.push(format!("Defined at `{where_str}`"));
        } else if proc_ref.is_builtin() {
            lines.push("Built-in DM proc".to_owned());
        }
        lines.join("\n\n")
    }

    fn format_local_hover(&self, local: &LocalVarInfo, proc_range: &ProcRange) -> String {
        let kind = if local.is_param { "parameter" } else { "local var" };
        let mut sig = String::from("var");
        if !local.type_path.is_empty() {
            sig.push('/');
            sig.push_str(&local.type_path.join("/"));
        }
        sig.push('/');
        sig.push_str(&local.name);
        if let Some(input) = local.input_type {
            let it = format_input_type(input);
            if !it.is_empty() {
                sig.push_str(" as ");
                sig.push_str(&it);
            }
        }
        format!(
            "```dm\n{sig}\n```\n\n{kind} in `{}`",
            proc_range.qualified_name()
        )
    }

    fn format_macro_hover_at(
        &self,
        m: &MacroInfo,
        line_str: &str,
        byte_col: usize,
        overlays: &HashMap<PathBuf, String>,
    ) -> String {
        let mut lines = vec![format!("```dm\n{}\n```", m.signature)];
        if let Some(expanded) = self.expand_macro_at_site(m, line_str, byte_col) {
            if expanded != m.body && !expanded.is_empty() {
                lines.push(format!("**Expanded at call site:**\n```dm\n{expanded}\n```"));
            }
        }
        if m.is_builtin {
            lines.push("Built-in preprocessor macro".to_owned());
        } else {
            if m.is_undef_scoped {
                lines.push("File-scoped macro (`#undef`'d later in compilation)".to_owned());
            }
            if let Some(doc) = self.doc_for_location(m.location, overlays) {
                lines.push(doc);
            }
            if let Some(where_str) = self.format_loc_brief(m.location) {
                lines.push(format!("Defined at `{where_str}`"));
            }
        }
        lines.join("\n\n")
    }

    /// Best-effort call-site macro expansion preview (up to 3 recursive levels).
    pub fn expand_macro_at_site(
        &self,
        m: &MacroInfo,
        line_str: &str,
        byte_col: usize,
    ) -> Option<String> {
        let initial = if m.is_function {
            let args = extract_macro_call_args_at(line_str, byte_col, &m.name)?;
            substitute_macro_body(m, &args)
        } else {
            m.body.clone()
        };
        if initial.is_empty() {
            return None;
        }
        let mut current = initial;
        for _ in 0..3 {
            let next = self.expand_nested_macros_once(&current);
            if next == current {
                break;
            }
            current = next;
        }
        Some(current)
    }

    /// Expand known user macros inside an arbitrary expression string (used by DAP `evaluate`
    /// so macros like `COOLDOWN_TIMELEFT(src, rad_cooldown)` evaluate live inside the VM).
    pub fn expand_expression_macros(&self, expr: &str) -> String {
        let mut current = expr.to_owned();
        for _ in 0..4 {
            let next = self.expand_nested_macros_once(&current);
            if next == current {
                break;
            }
            current = next;
        }
        current
    }

    fn expand_nested_macros_once(&self, text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut i = 0usize;
        let mut in_quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = in_quote {
                out.push(b as char);
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    out.push(bytes[i] as char);
                } else if b == q {
                    in_quote = None;
                }
                i += 1;
                continue;
            }
            if b == b'"' || b == b'\'' {
                in_quote = Some(b);
                out.push(b as char);
                i += 1;
                continue;
            }
            // Skip block comments `/* ... */` without letting prose apostrophes toggle `in_quote`.
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                let start = i;
                i += 2;
                let mut depth = 1usize;
                while i + 1 < bytes.len() && depth > 0 {
                    if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                out.push_str(&text[start..i.min(bytes.len())]);
                continue;
            }
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                i += 1;
                while i < bytes.len() && is_ident_byte(bytes[i]) {
                    i += 1;
                }
                let ident = &text[start..i];
                if let Some(m) = self.macros.get(ident).filter(|m| !m.is_builtin && !m.body.is_empty()) {
                    if m.is_function {
                        if let Some((args, end_pos)) = parse_paren_call_args(text, i) {
                            out.push_str(&substitute_macro_body(m, &args));
                            i = end_pos;
                            continue;
                        }
                    } else {
                        out.push_str(&m.body);
                        continue;
                    }
                }
                out.push_str(ident);
            } else {
                let ch = text[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        out
    }

    /// Resolve parent proc info for `..()` inside `pr`, supporting both same-type
    /// multi-definition override chains and inherited parent procs.
    pub(crate) fn resolve_parent_proc_info(
        &self,
        pr: &ProcRange,
    ) -> Option<(String, String, Location)> {
        let owner_ty = if pr.type_path.is_empty() {
            self.tree.root()
        } else {
            self.tree.find(&pr.type_path)?
        };
        if let Some(tp) = owner_ty.procs.get(&pr.proc_name) {
            // Check if there is an earlier definition on the same type (same-file or cross-file chain).
            let mut prev_pv = None;
            for pv in &tp.value {
                if pv.location.line == pr.start_line
                    && self
                        .location_path(pv.location)
                        .is_some()
                {
                    if let Some(prev) = prev_pv {
                        let sig = format_proc_signature(
                            &owner_ty.path,
                            &pr.proc_name,
                            tp.declaration.as_deref(),
                            prev,
                        );
                        return Some((owner_ty.path.clone(), sig, prev.location));
                    }
                }
                prev_pv = Some(pv);
            }
        }
        let proc_ref = owner_ty.get_proc(&pr.proc_name)?;
        let parent = proc_ref.parent_proc()?;
        let sig = format_proc_signature(
            &parent.ty().path,
            parent.name(),
            parent.get_declaration(),
            parent.get(),
        );
        Some((parent.ty().path.clone(), sig, parent.location))
    }

    /// Resolve a named parameter of a `/datum/component` (`Initialize`) or `/datum/element` (`Attach`).
    pub(crate) fn resolve_component_init_param(
        &self,
        type_path: &str,
        arg_name: &str,
    ) -> Option<(Location, String)> {
        let ty = self.tree.find(type_path)?;
        let init_name = if type_path.starts_with("/datum/element") {
            "Attach"
        } else {
            "Initialize"
        };
        let proc_ref = ty.get_proc(init_name)?;
        let param = proc_ref
            .get()
            .parameters
            .iter()
            .find(|p| p.name == arg_name)?;
        let loc = if param.location.is_builtins() {
            proc_ref.location
        } else {
            param.location
        };
        Some((loc, format_parameter(param)))
    }

    /// Pick the most canonical declaration location for a DM type (preferring the file that
    /// declares the bulk of its direct vars or matches its leaf name, rather than an unrelated
    /// file that happened to mention a subtype or proc override earlier in `.dme` order).
    pub fn canonical_type_location(&self, ty: TypeRef<'_>) -> Location {
        if ty.is_root() || ty.location.is_builtins() {
            return ty.location;
        }
        // Count direct var declarations per file to locate the primary definition block.
        let mut counts: HashMap<FileId, (usize, u32, Location)> = HashMap::new();
        for tv in ty.vars.values() {
            let loc = tv
                .declaration
                .as_ref()
                .map(|d| d.location)
                .unwrap_or(tv.value.location);
            if loc.is_builtins() {
                continue;
            }
            let entry = counts.entry(loc.file).or_insert((0, loc.line, loc));
            entry.0 += 1;
            if loc.line < entry.1 {
                entry.1 = loc.line;
                entry.2 = loc;
            }
        }
        // Also check direct proc definitions when var declarations live in macro-expanded files
        // (e.g. `/datum/controller/global_vars` declared in `code/controllers/globals.dm`).
        for tp in ty.procs.values() {
            for pv in &tp.value {
                let loc = pv.location;
                if loc.is_builtins() {
                    continue;
                }
                let entry = counts.entry(loc.file).or_insert((0, loc.line, loc));
                entry.0 += 1;
                if loc.line < entry.1 {
                    entry.1 = loc.line;
                    entry.2 = loc;
                }
            }
        }
        if counts.is_empty() {
            return ty.location;
        }
        let orig_count = counts.get(&ty.location.file).map(|c| c.0).unwrap_or(0);
        let leaf = ty.name().to_ascii_lowercase();
        let best = counts.into_iter().max_by_key(|(fid, (cnt, line, _))| {
            let p_opt = self.file_paths.get(fid);
            let stem_match = p_opt
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case(&leaf));
            let not_modular = p_opt
                .and_then(|p| p.strip_prefix(&self.env_dir).ok())
                .is_some_and(|rel| {
                    let s = rel.to_string_lossy().replace('\\', "/");
                    !s.starts_with("modular_")
                });
            let has_explicit_header = p_opt
                .and_then(|p| fs::read_to_string(p).ok())
                .is_some_and(|txt| {
                    txt.lines().any(|l| {
                        let tr = l.trim();
                        tr == ty.path
                            || tr.starts_with(&format!("{} ", ty.path))
                            || tr.starts_with(&format!("{}\t", ty.path))
                    })
                });
            (
                usize::from(has_explicit_header && not_modular) * 5000
                    + usize::from(not_modular && stem_match) * 1000
                    + *cnt,
                usize::from(*fid == ty.location.file),
                std::cmp::Reverse(*line),
            )
        });
        if let Some((best_fid, (best_cnt, _, best_loc))) = best {
            let prefer_best = best_fid != ty.location.file
                && (best_cnt >= orig_count.saturating_add(2)
                    || self
                        .file_paths
                        .get(&best_fid)
                        .and_then(|p| fs::read_to_string(p).ok())
                        .is_some_and(|txt| {
                            txt.lines().any(|l| l.trim() == ty.path)
                        }));
            if prefer_best {
                // Find the header line immediately above `best_loc` if possible.
                if let Some(p) = self.file_paths.get(&best_fid) {
                    if let Ok(text) = fs::read_to_string(p) {
                        let lines: Vec<&str> = text.lines().collect();
                        let start = (best_loc.line as usize).saturating_sub(1).min(lines.len());
                        for idx in (0..start).rev() {
                            let tr = lines[idx].trim();
                            if tr == ty.path
                                || tr.starts_with(&format!("{} ", ty.path))
                                || tr.starts_with(&format!("{}\t", ty.path))
                                || tr.starts_with(&format!("{}/", ty.path))
                            {
                                return Location {
                                    file: best_fid,
                                    line: (idx + 1) as u32,
                                    column: 1,
                                };
                            }
                            if !tr.is_empty() && !tr.starts_with("//") && leading_indent(lines[idx]) == 0 {
                                break;
                            }
                        }
                    }
                }
                return best_loc;
            }
        }
        ty.location
    }

    pub(crate) fn doc_for_location_pub(
        &self,
        loc: Location,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<String> {
        self.doc_for_location(loc, overlays)
    }

    fn doc_for_location(
        &self,
        loc: Location,
        overlays: &HashMap<PathBuf, String>,
    ) -> Option<String> {
        let path = self.location_path(loc)?;
        let text = self.read_text(path, overlays)?;
        extract_preceding_comment(&text, loc.line)
    }

    fn format_loc_brief(&self, loc: Location) -> Option<String> {
        let path = self.location_path(loc)?;
        let rel = path.strip_prefix(&self.env_dir).unwrap_or(path);
        Some(format!("{}:{}", rel.display(), loc.line))
    }

    /// Context-aware `textDocument/completion` at `(path, line_0based, col_0based)`.
    pub fn completion(
        &self,
        path: &Path,
        line0: u32,
        col0: u32,
        overlays: &HashMap<PathBuf, String>,
    ) -> Value {
        if let Some(icon_items) = self.complete_icon_or_state(path, line0, col0, overlays) {
            return json!({
                "isIncomplete": false,
                "items": icon_items
            });
        }
        let Some(text) = self.read_text(path, overlays) else {
            return json!({
                "isIncomplete": false,
                "items": []
            });
        };
        let line_str = text.lines().nth(line0 as usize).unwrap_or("");
        let (current_type, enclosing_proc) = self.enclosing_type_at(path, line0 + 1, &text);
        let ctx = completion_context(line_str, col0 as usize);

        let mut items: Vec<Value> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        match ctx {
            CompletionContext::TypePath { base, prefix } => {
                let prefix_lc = prefix.to_ascii_lowercase();
                // Handle `/type/proc/<prefix>` or `/type/verb/<prefix>` or `/type/var/<prefix>`
                if let Some((owner, marker)) = split_trailing_marker(&base) {
                    let owner_ty = if owner.is_empty() {
                        Some(self.tree.root())
                    } else {
                        self.tree.find(owner)
                    };
                    if let Some(ty) = owner_ty {
                        match marker {
                            "proc" | "verb" => {
                                let want_verb = marker == "verb";
                                for (name, tp) in ty.procs.iter() {
                                    let is_verb = tp
                                        .declaration
                                        .as_ref()
                                        .is_some_and(|d| d.kind == ProcDeclKind::Verb);
                                    if want_verb != is_verb {
                                        continue;
                                    }
                                    if matches_prefix(name, &prefix_lc) && seen.insert(name.clone()) {
                                        let detail = tp
                                            .value
                                            .last()
                                            .map(|v| format_proc_signature(&ty.path, name, tp.declaration.as_deref(), v))
                                            .unwrap_or_default();
                                        items.push(json!({
                                            "label": name,
                                            "kind": 2, // Method
                                            "detail": detail,
                                        }));
                                    }
                                }
                            }
                            "var" => {
                                for (name, tv) in ty.vars.iter() {
                                    if matches_prefix(name, &prefix_lc) && seen.insert(name.clone()) {
                                        items.push(json!({
                                            "label": name,
                                            "kind": 5, // Field
                                            "detail": format_var_detail(name, tv),
                                        }));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    let parent = if base.is_empty() {
                        Some(self.tree.root())
                    } else {
                        self.tree.find(&base)
                    };
                    if let Some(parent_ty) = parent {
                        for child in parent_ty.children() {
                            let name = child.name();
                            if matches_prefix(name, &prefix_lc) && seen.insert(name.to_owned()) {
                                items.push(json!({
                                    "label": name,
                                    "kind": 7, // Class
                                    "detail": child.path,
                                }));
                            }
                        }
                        for kw in ["proc", "verb", "var"] {
                            if matches_prefix(kw, &prefix_lc) && seen.insert(kw.to_owned()) {
                                items.push(json!({
                                    "label": kw,
                                    "kind": 14, // Keyword
                                    "detail": format!("{}/{kw}", parent_ty.path),
                                }));
                            }
                        }
                        // Only suggest proc overrides as `/type/ProcName` when at line-start declaration position
                        // (not in value expressions like `var/T = /obj/machinery/power/`).
                        let before_path = line_str[..char_col_to_byte(line_str, col0 as usize)]
                            .trim_start();
                        let is_decl_pos = before_path.starts_with('/');
                        if is_decl_pos {
                            for (name, tp) in parent_ty.procs.iter() {
                                if matches_prefix(name, &prefix_lc) && seen.insert(name.clone()) {
                                    let detail = tp
                                        .value
                                        .last()
                                        .map(|v| format_proc_signature(&parent_ty.path, name, tp.declaration.as_deref(), v))
                                        .unwrap_or_default();
                                    items.push(json!({
                                        "label": name,
                                        "kind": 2, // Method
                                        "detail": detail,
                                        "sortText": format!("20_{}", name.to_ascii_lowercase()),
                                    }));
                                }
                            }
                        }
                    }
                }
            }
            CompletionContext::Member { receiver, prefix } => {
                let prefix_lc = prefix.to_ascii_lowercase();
                if receiver == "global" {
                    for (name, tv) in self.tree.root().vars.iter() {
                        if matches_prefix(name, &prefix_lc) && seen.insert(name.clone()) {
                            items.push(json!({
                                "label": name,
                                "kind": 6,
                                "detail": format_var_detail(name, tv),
                                "sortText": format!("00_{}", name.to_ascii_lowercase()),
                            }));
                        }
                    }
                    for (name, tp) in self.tree.root().procs.iter() {
                        if matches_prefix(name, &prefix_lc) && seen.insert(name.clone()) {
                            let detail = tp
                                .value
                                .last()
                                .map(|v| format_proc_signature("", name, tp.declaration.as_deref(), v))
                                .unwrap_or_default();
                            items.push(json!({
                                "label": name,
                                "kind": 3,
                                "detail": detail,
                                "sortText": format!("01_{}", name.to_ascii_lowercase()),
                            }));
                        }
                    }
                } else {
                    let recv_ty = self
                        .resolve_receiver_type(&receiver, &current_type, enclosing_proc)
                        .or_else(|| self.resolve_overlay_local_type(&text, line0 as usize, &receiver));
                    if let Some(ty) = recv_ty {
                        self.collect_type_member_completions(ty, &prefix_lc, &mut seen, &mut items);
                    }
                }
            }
            CompletionContext::Identifier { prefix } => {
                let prefix_lc = prefix.to_ascii_lowercase();
                // Check static `Type::prefix` context to avoid leaking local variables after `::`.
                let byte_col = char_col_to_byte(line_str, col0 as usize);
                let before_prefix = &line_str[..byte_col.saturating_sub(prefix.len())];
                let is_static_scope = before_prefix.trim_end().ends_with("::");
                if is_static_scope {
                    let lhs = before_prefix.trim_end().trim_end_matches("::").trim_end();
                    let ty_start = lhs
                        .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '/')
                        .map(|i| i + 1)
                        .unwrap_or(0);
                    let ty_path = &lhs[ty_start..];
                    if ty_path.starts_with('/') {
                        if let Some(ty) = self.tree.find(ty_path) {
                            self.collect_type_member_completions(ty, &prefix_lc, &mut seen, &mut items);
                        }
                    } else {
                        // Unary `::prefix` -> global procs/vars only!
                        for (name, tp) in self.tree.root().procs.iter() {
                            if matches_prefix(name, &prefix_lc) && seen.insert(name.clone()) {
                                let detail = tp
                                    .value
                                    .last()
                                    .map(|v| format_proc_signature("", name, tp.declaration.as_deref(), v))
                                    .unwrap_or_default();
                                items.push(json!({
                                    "label": name,
                                    "kind": 3,
                                    "detail": detail,
                                    "sortText": format!("00_{}", name.to_ascii_lowercase()),
                                }));
                            }
                        }
                    }
                } else {
                    // 1. Locals & params (including unsaved overlay locals)
                    if let Some(pr) = enclosing_proc {
                        for local in &pr.locals {
                            if matches_prefix(&local.name, &prefix_lc) && seen.insert(local.name.clone()) {
                                let detail = if local.type_path.is_empty() {
                                    if local.is_param { "parameter".to_owned() } else { "local var".to_owned() }
                                } else {
                                    format!("/{}", local.type_path.join("/"))
                                };
                                items.push(json!({
                                    "label": local.name,
                                    "kind": 6, // Variable
                                    "detail": detail,
                                    "sortText": format!("00_{}", local.name.to_ascii_lowercase()),
                                }));
                            }
                        }
                    }
                    // 2. Enclosing type members (ranked by inheritance distance)
                    if !current_type.is_empty() {
                        if let Some(ty) = self.tree.find(&current_type) {
                            self.collect_type_member_completions(ty, &prefix_lc, &mut seen, &mut items);
                        }
                    }
                    // 3. Global procs and vars/constants (rank before uppercase macros!)
                    for (name, tp) in self.tree.root().procs.iter() {
                        if matches_prefix(name, &prefix_lc) && seen.insert(name.clone()) {
                            let detail = tp
                                .value
                                .last()
                                .map(|v| format_proc_signature("", name, tp.declaration.as_deref(), v))
                                .unwrap_or_default();
                            items.push(json!({
                                "label": name,
                                "kind": 3, // Function
                                "detail": detail,
                                "sortText": format!("40_{}", name.to_ascii_lowercase()),
                            }));
                        }
                    }
                    for (name, tv) in self.tree.root().vars.iter() {
                        if matches_prefix(name, &prefix_lc) && seen.insert(name.clone()) {
                            let is_const = tv.declaration.as_ref().is_some_and(|d| d.var_type.flags.is_const());
                            items.push(json!({
                                "label": name,
                                "kind": if is_const { 21 } else { 6 },
                                "detail": format_var_detail(name, tv),
                                "sortText": format!("45_{}", name.to_ascii_lowercase()),
                            }));
                        }
                    }
                    // 4. Macros
                    for (name, m) in &self.macros {
                        if matches_prefix(name, &prefix_lc) && seen.insert(name.clone()) {
                            items.push(json!({
                                "label": name,
                                "kind": 21, // Constant
                                "detail": m.signature,
                                "sortText": format!("60_{}", name.to_ascii_lowercase()),
                            }));
                        }
                    }
                    // 5. DM keywords
                    for kw in DM_KEYWORDS {
                        if matches_prefix(kw, &prefix_lc) && seen.insert((*kw).to_owned()) {
                            items.push(json!({
                                "label": kw,
                                "kind": 14, // Keyword
                                "detail": "DM keyword",
                                "sortText": format!("70_{}", kw.to_ascii_lowercase()),
                            }));
                        }
                    }
                }
            }
        }

        items.sort_by(|a, b| {
            let sa = a["sortText"]
                .as_str()
                .or_else(|| a["label"].as_str())
                .unwrap_or("");
            let sb = b["sortText"]
                .as_str()
                .or_else(|| b["label"].as_str())
                .unwrap_or("");
            sa.cmp(sb).then_with(|| {
                a["label"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["label"].as_str().unwrap_or(""))
            })
        });
        let total = items.len();
        let max_items = 200usize;
        let is_incomplete = total > max_items;
        items.truncate(max_items);
        json!({
            "isIncomplete": is_incomplete,
            "items": items
        })
    }

    fn collect_type_member_completions(
        &self,
        ty: TypeRef<'_>,
        prefix_lc: &str,
        seen: &mut HashSet<String>,
        items: &mut Vec<Value>,
    ) {
        for (depth, cur) in ty.iter_parent_types().enumerate() {
            if cur.is_root() {
                break;
            }
            let d = depth.min(29);
            for (name, tv) in cur.vars.iter() {
                if matches_prefix(name, prefix_lc) && seen.insert(name.clone()) {
                    items.push(json!({
                        "label": name,
                        "kind": 5, // Field
                        "detail": format!("{} ({})", format_var_detail(name, tv), cur.path),
                        "sortText": format!("{d:02}_0_{}", name.to_ascii_lowercase()),
                    }));
                }
            }
            for (name, tp) in cur.procs.iter() {
                if matches_prefix(name, prefix_lc) && seen.insert(name.clone()) {
                    let detail = tp
                        .value
                        .last()
                        .map(|v| format_proc_signature(&cur.path, name, tp.declaration.as_deref(), v))
                        .unwrap_or_default();
                    items.push(json!({
                        "label": name,
                        "kind": 2, // Method
                        "detail": detail,
                        "sortText": format!("{d:02}_1_{}", name.to_ascii_lowercase()),
                    }));
                }
            }
        }
    }

    /// Scan lines above `line0` in an unsaved open buffer for `var/<type>/<ident>` declarations
    /// (enables instant completion & signatureHelp without re-parsing the whole workspace on keystrokes).
    pub(crate) fn resolve_overlay_local_type<'a>(
        &'a self,
        text: &str,
        line0: usize,
        ident: &str,
    ) -> Option<TypeRef<'a>> {
        let lines: Vec<&str> = text.lines().collect();
        let start = line0.min(lines.len().saturating_sub(1));
        for idx in (0..=start).rev() {
            let line = lines[idx];
            let tr = line.trim();
            // Stop at proc header boundary (indent 0 line starting with `/`).
            if idx < start && leading_indent(line) == 0 && tr.starts_with('/') {
                // Check typed parameters inside the proc header `foo(obj/machinery/power/apc/P)`.
                if let Some(open) = tr.find('(') {
                    if let Some(close) = tr.rfind(')') {
                        for param in tr[open + 1..close].split(',') {
                            let clean = param.split('=').next().unwrap_or("").trim();
                            let clean = clean.strip_prefix("var/").unwrap_or(clean);
                            if let Some((ty_part, pname)) = clean.rsplit_once('/') {
                                if pname.trim() == ident {
                                    let norm = format!("/{}", ty_part.trim_start_matches('/'));
                                    if let Some(t) = self.tree.find(&norm) {
                                        return Some(t);
                                    }
                                }
                            }
                        }
                    }
                }
                break;
            }
            // Match `var/matrix/M` or `var/obj/machinery/power/apc/A = ...`
            if let Some(after_var) = tr.strip_prefix("var/") {
                let lhs = after_var.split('=').next().unwrap_or("").trim();
                let lhs = lhs
                    .strip_prefix("static/")
                    .or_else(|| lhs.strip_prefix("tmp/"))
                    .or_else(|| lhs.strip_prefix("const/"))
                    .unwrap_or(lhs);
                if let Some((ty_part, vname)) = lhs.rsplit_once('/') {
                    if vname.trim() == ident {
                        let norm = format!("/{}", ty_part.trim_start_matches('/'));
                        if let Some(t) = self.tree.find(&norm) {
                            return Some(t);
                        }
                    }
                }
            }
        }
        None
    }

    /// Resolve the DM `TypeRef` of a receiver expression like `world`, `src`,
    /// `usr`, `C`, or `old.loc`.
    pub(crate) fn resolve_receiver_type<'a>(
        &'a self,
        receiver: &str,
        current_type: &str,
        enclosing_proc: Option<&ProcRange>,
    ) -> Option<TypeRef<'a>> {
        let mut parts = receiver.split('.').map(str::trim).filter(|s| !s.is_empty());
        let first = parts.next()?;
        let mut cur = self.resolve_ident_type(first, current_type, enclosing_proc)?;
        for field in parts {
            let decl = cur.get_var_declaration(field)?;
            if decl.var_type.type_path.is_empty() {
                return None;
            }
            let path = format!("/{}", decl.var_type.type_path.join("/"));
            cur = self.tree.find(&path)?;
        }
        Some(cur)
    }

    pub(crate) fn resolve_ident_type<'a>(
        &'a self,
        ident: &str,
        current_type: &str,
        enclosing_proc: Option<&ProcRange>,
    ) -> Option<TypeRef<'a>> {
        match ident {
            "world" => return self.tree.find("/world"),
            "usr" => return self.tree.find("/mob"),
            "client" => return self.tree.find("/client"),
            "src" => {
                return if current_type.is_empty() {
                    self.tree.find("/datum")
                } else {
                    self.tree.find(current_type)
                };
            }
            _ => {}
        }
        if let Some(pr) = enclosing_proc {
            if let Some(local) = pr.locals.iter().find(|l| l.name == ident) {
                if !local.type_path.is_empty() {
                    let path = format!("/{}", local.type_path.join("/"));
                    if let Some(ty) = self.tree.find(&path) {
                        return Some(ty);
                    }
                }
            }
        }
        if !current_type.is_empty() {
            if let Some(ty) = self.tree.find(current_type) {
                if let Some(decl) = ty.get_var_declaration(ident) {
                    if !decl.var_type.type_path.is_empty() {
                        let path = format!("/{}", decl.var_type.type_path.join("/"));
                        if let Some(target) = self.tree.find(&path) {
                            return Some(target);
                        }
                    }
                }
            }
        }
        if let Some(decl) = self.tree.root().get_var_declaration(ident) {
            if !decl.var_type.type_path.is_empty() {
                let path = format!("/{}", decl.var_type.type_path.join("/"));
                if let Some(target) = self.tree.find(&path) {
                    return Some(target);
                }
            }
        }
        None
    }

    /// Return LSP `DocumentSymbol[]` for a single file.
    pub fn document_symbols(&self, path: &Path) -> Value {
        let norm = normalize_path(path);
        let Some(syms) = self.file_symbols.get(&norm) else {
            return json!([]);
        };
        let list: Vec<Value> = syms
            .iter()
            .map(|s| {
                let sel_end_col = s.start_col + s.name.len() as u32;
                let range_end_line = s.end_line.max(s.start_line);
                let range_end_col = if range_end_line == s.start_line {
                    s.end_col.max(sel_end_col)
                } else {
                    s.end_col
                };
                json!({
                    "name": s.name,
                    "detail": s.detail,
                    "kind": s.kind as u32,
                    "range": {
                        "start": { "line": s.start_line, "character": s.start_col },
                        "end": { "line": range_end_line, "character": range_end_col }
                    },
                    "selectionRange": {
                        "start": { "line": s.start_line, "character": s.start_col },
                        "end": { "line": s.start_line, "character": sel_end_col }
                    }
                })
            })
            .collect();
        Value::Array(list)
    }

    /// Return LSP `SymbolInformation[]` matching `query` across the workspace,
    /// deterministically ranked: exact full-path/name > prefix (types/procs before macros) >
    /// name substring > container match > detail/body match.
    pub fn workspace_symbols(&self, query: &str) -> Value {
        let q = query.trim().to_ascii_lowercase();
        let mut ranked: Vec<(u8, u8, &IndexedSymbol)> = Vec::new();
        for s in &self.all_symbols {
            let is_macro = s.container == "(macro)" || s.container == "(file-macro)";
            let kind_rank: u8 = match s.kind {
                SymbolKind::Class => 0,
                SymbolKind::Function | SymbolKind::Method => 1,
                SymbolKind::Field | SymbolKind::Variable => 2,
                _ if is_macro => 4,
                _ => 3,
            };
            let score: u8 = if q.is_empty() {
                0
            } else {
                let name_lc = s.name.to_ascii_lowercase();
                let leaf_lc = name_lc.rsplit('/').next().unwrap_or(&name_lc);
                let cont_lc = s.container.to_ascii_lowercase();
                if name_lc == q || leaf_lc == q {
                    0
                } else if name_lc.starts_with(&q) || leaf_lc.starts_with(&q) {
                    if is_macro { 3 } else { 1 }
                } else if name_lc.contains(&q) {
                    if is_macro { 4 } else { 2 }
                } else if cont_lc.contains(&q) {
                    5
                } else if !is_macro && s.detail.to_ascii_lowercase().contains(&q) {
                    6
                } else {
                    continue;
                }
            };
            ranked.push((score, kind_rank, s));
        }
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.name.len().cmp(&b.2.name.len()))
                .then_with(|| a.2.name.cmp(&b.2.name))
                .then_with(|| a.2.container.cmp(&b.2.container))
                .then_with(|| a.2.path.cmp(&b.2.path))
                .then_with(|| a.2.start_line.cmp(&b.2.start_line))
        });
        let mut results = Vec::with_capacity(ranked.len().min(200));
        for (_, _, s) in ranked.into_iter().take(200) {
            let Some(uri) = path_to_uri(&s.path) else {
                continue;
            };
            results.push(json!({
                "name": s.name,
                "kind": s.kind as u32,
                "containerName": s.container,
                "location": {
                    "uri": uri,
                    "range": {
                        "start": { "line": s.start_line, "character": s.start_col },
                        "end": { "line": s.end_line, "character": s.end_col }
                    }
                }
            }));
        }
        Value::Array(results)
    }

    /// Build `textDocument/publishDiagnostics` payloads for all files with diagnostics.
    pub fn lsp_diagnostics_map(&self) -> BTreeMap<PathBuf, Vec<Value>> {
        let mut out: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
        for (path, entries) in &self.diagnostics {
            let mut diags = Vec::with_capacity(entries.len());
            for entry in entries {
                let severity = match entry.severity {
                    Severity::Error => 1,
                    Severity::Warning => 2,
                    Severity::Info => 3,
                    Severity::Hint => 4,
                };
                let related: Vec<Value> = entry
                    .notes
                    .iter()
                    .filter_map(|note| {
                        let uri = path_to_uri(note.path.as_deref()?)?;
                        Some(json!({
                            "location": {
                                "uri": uri,
                                "range": {
                                    "start": { "line": note.line, "character": note.column },
                                    "end": { "line": note.line, "character": note.column + 1 }
                                }
                            },
                            "message": note.message
                        }))
                    })
                    .collect();
                let mut diag = json!({
                    "range": {
                        "start": { "line": entry.line, "character": entry.column },
                        "end": { "line": entry.line, "character": entry.column + 1 }
                    },
                    "severity": severity,
                    "source": "dmrun-lang",
                    "message": entry.message,
                });
                if !related.is_empty() {
                    diag["relatedInformation"] = Value::Array(related);
                }
                diags.push(diag);
            }
            out.insert(path.clone(), diags);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// AST inspection & text helpers

const DM_KEYWORDS: &[&str] = &[
    "var", "proc", "verb", "if", "else", "for", "while", "do", "switch", "return", "spawn",
    "sleep", "new", "del", "in", "to", "as", "src", "usr", "args", "world", "null", "try",
    "catch", "throw", "break", "continue", "goto", "set", "tmp", "const", "static", "global",
    "final", "step", "arglist", "locate", "input", "pick", "call",
];

fn inspect_block(
    block: &[Spanned<Statement>],
    file: FileId,
    max_line: &mut u32,
    locals: &mut Vec<LocalVarInfo>,
) {
    for stmt in block {
        if stmt.location.file == file && stmt.location.line > *max_line {
            *max_line = stmt.location.line;
        }
        match &stmt.elem {
            Statement::Var(v) => {
                locals.push(LocalVarInfo {
                    name: v.name.as_str().to_owned(),
                    type_path: v.var_type.type_path.to_vec(),
                    location: stmt.location,
                    is_param: false,
                    input_type: (!v.var_type.input_type.is_empty()).then_some(v.var_type.input_type),
                });
            }
            Statement::Vars(vs) => {
                for v in vs.iter() {
                    locals.push(LocalVarInfo {
                        name: v.name.as_str().to_owned(),
                        type_path: v.var_type.type_path.to_vec(),
                        location: stmt.location,
                        is_param: false,
                        input_type: (!v.var_type.input_type.is_empty())
                            .then_some(v.var_type.input_type),
                    });
                }
            }
            Statement::While { block, .. }
            | Statement::DoWhile { block, .. }
            | Statement::ForInfinite { block }
            | Statement::Spawn { block, .. }
            | Statement::Label { block, .. }
            | Statement::Block(block) => {
                inspect_block(block, file, max_line, locals);
            }
            Statement::If { arms, else_arm } => {
                for (cond, arm_block) in arms.iter() {
                    if cond.location.file == file && cond.location.line > *max_line {
                        *max_line = cond.location.line;
                    }
                    inspect_block(arm_block, file, max_line, locals);
                }
                if let Some(else_block) = else_arm.as_deref() {
                    inspect_block(else_block, file, max_line, locals);
                }
            }
            Statement::ForLoop { init, inc, block, .. } => {
                if let Some(init_stmt) = init.as_deref() {
                    match init_stmt {
                        Statement::Var(v) => {
                            locals.push(LocalVarInfo {
                                name: v.name.as_str().to_owned(),
                                type_path: v.var_type.type_path.to_vec(),
                                location: stmt.location,
                                is_param: false,
                                input_type: None,
                            });
                        }
                        Statement::Vars(vs) => {
                            for v in vs.iter() {
                                locals.push(LocalVarInfo {
                                    name: v.name.as_str().to_owned(),
                                    type_path: v.var_type.type_path.to_vec(),
                                    location: stmt.location,
                                    is_param: false,
                                    input_type: None,
                                });
                            }
                        }
                        Statement::Block(init_block) => {
                            inspect_block(init_block, file, max_line, locals);
                        }
                        _ => {}
                    }
                }
                if let Some(Statement::Block(inc_block)) = inc.as_deref() {
                    inspect_block(inc_block, file, max_line, locals);
                }
                inspect_block(block, file, max_line, locals);
            }
            Statement::ForList(fl) => {
                if let Some(vt) = &fl.var_type {
                    if !matches!(fl.name.as_str(), dm::ast::LOOP_VALUE | dm::ast::LOOP_KEY) {
                        locals.push(LocalVarInfo {
                            name: fl.name.as_str().to_owned(),
                            type_path: vt.type_path.to_vec(),
                            location: stmt.location,
                            is_param: false,
                            input_type: fl.input_type,
                        });
                    }
                }
                inspect_block(&fl.block, file, max_line, locals);
            }
            Statement::ForKeyValue(fkv) => {
                if let Some(vt) = &fkv.var_type {
                    if !matches!(fkv.key.as_str(), dm::ast::LOOP_KEY | dm::ast::LOOP_VALUE) {
                        locals.push(LocalVarInfo {
                            name: fkv.key.as_str().to_owned(),
                            type_path: vt.type_path.to_vec(),
                            location: stmt.location,
                            is_param: false,
                            input_type: None,
                        });
                    }
                    if !matches!(fkv.value.as_str(), dm::ast::LOOP_VALUE | dm::ast::LOOP_KEY) {
                        locals.push(LocalVarInfo {
                            name: fkv.value.as_str().to_owned(),
                            type_path: Vec::new(),
                            location: stmt.location,
                            is_param: false,
                            input_type: None,
                        });
                    }
                }
                inspect_block(&fkv.block, file, max_line, locals);
            }
            Statement::ForRange(fr) => {
                if let Some(vt) = &fr.var_type {
                    if !matches!(fr.name.as_str(), dm::ast::LOOP_VALUE | dm::ast::LOOP_KEY) {
                        locals.push(LocalVarInfo {
                            name: fr.name.as_str().to_owned(),
                            type_path: vt.type_path.to_vec(),
                            location: stmt.location,
                            is_param: false,
                            input_type: None,
                        });
                    }
                }
                inspect_block(&fr.block, file, max_line, locals);
            }
            Statement::Switch { cases, default, .. } => {
                for (case_span, case_block) in cases.iter() {
                    if case_span.location.file == file && case_span.location.line > *max_line {
                        *max_line = case_span.location.line;
                    }
                    inspect_block(case_block, file, max_line, locals);
                }
                if let Some(def_block) = default.as_deref() {
                    inspect_block(def_block, file, max_line, locals);
                }
            }
            Statement::TryCatch {
                try_block,
                catch_block,
                ..
            } => {
                inspect_block(try_block, file, max_line, locals);
                inspect_block(catch_block, file, max_line, locals);
            }
            _ => {}
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CursorTarget {
    Path { prefix: String, full: String },
    Member { receiver: String, member: String },
    Ident(String),
}

pub(crate) fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(crate) fn is_path_byte(b: u8) -> bool {
    is_ident_byte(b) || b == b'/'
}

pub(crate) fn cursor_ident_followed_by_open_paren(line: &str, col_utf16_or_char: usize) -> bool {
    let bytes = line.as_bytes();
    let mut pos = char_col_to_byte(line, col_utf16_or_char).min(bytes.len());
    while pos < bytes.len() && is_ident_byte(bytes[pos]) {
        pos += 1;
    }
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos < bytes.len() && bytes[pos] == b'('
}

pub(crate) fn char_col_to_byte(line: &str, col_utf16_or_char: usize) -> usize {
    let mut cur = 0usize;
    for (byte_idx, ch) in line.char_indices() {
        if cur >= col_utf16_or_char {
            return byte_idx;
        }
        cur += ch.len_utf16();
    }
    line.len()
}

pub(crate) fn analyze_cursor(line: &str, col: usize) -> Option<CursorTarget> {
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

    // Extract identifier covering `pos`.
    let mut id_start = pos;
    while id_start > 0 && is_ident_byte(bytes[id_start - 1]) {
        id_start -= 1;
    }
    let mut id_end = pos + 1;
    while id_end < bytes.len() && is_ident_byte(bytes[id_end]) {
        id_end += 1;
    }
    let ident = &line[id_start..id_end];

    // Check if part of a slash-delimited DM path (e.g. `/obj/toy/mech`, `var/mob/cat/C`).
    let mut path_start = id_start;
    while path_start > 0 && is_path_byte(bytes[path_start - 1]) {
        path_start -= 1;
    }
    let mut path_end = id_end;
    while path_end < bytes.len() && is_path_byte(bytes[path_end]) {
        path_end += 1;
    }
    let full_path = &line[path_start..path_end];
    if full_path.contains('/') {
        let prefix = line[path_start..id_end].trim_end_matches('/');
        let full = full_path.trim_end_matches('/');
        // Strip leading `var/` prefix if cursor is on the type in `var/mob/cat/C`.
        let strip_var = |s: &str| -> String {
            if let Some(rest) = s.strip_prefix("var/") {
                format!("/{rest}")
            } else {
                s.to_owned()
            }
        };
        if !prefix.is_empty() {
            return Some(CursorTarget::Path {
                prefix: strip_var(prefix),
                full: strip_var(full),
            });
        }
    }

    // Check if member access: `expr.ident`, `expr?.ident`, `expr:ident`.
    if id_start > 0 && matches!(bytes[id_start - 1], b'.' | b':') {
        let mut recv_end = id_start - 1;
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
        if !receiver.is_empty() {
            return Some(CursorTarget::Member {
                receiver: receiver.to_owned(),
                member: ident.to_owned(),
            });
        }
    }

    Some(CursorTarget::Ident(ident.to_owned()))
}

#[derive(Debug, PartialEq, Eq)]
enum CompletionContext {
    TypePath { base: String, prefix: String },
    Member { receiver: String, prefix: String },
    Identifier { prefix: String },
}

fn completion_context(line: &str, col: usize) -> CompletionContext {
    let pos = char_col_to_byte(line, col).min(line.len());
    let before = &line[..pos];
    let bytes = before.as_bytes();

    // Scan trailing identifier prefix.
    let mut id_start = bytes.len();
    while id_start > 0 && is_ident_byte(bytes[id_start - 1]) {
        id_start -= 1;
    }
    let prefix = before[id_start..].to_owned();

    // Check if immediately preceded by `/` (type path completion).
    if id_start > 0 && bytes[id_start - 1] == b'/' {
        let mut path_start = id_start - 1;
        while path_start > 0 && is_path_byte(bytes[path_start - 1]) {
            path_start -= 1;
        }
        let raw_base = before[path_start..id_start - 1].trim();
        let base = if let Some(rest) = raw_base.strip_prefix("var/") {
            format!("/{rest}")
        } else if raw_base == "var" || raw_base.is_empty() {
            String::new()
        } else if raw_base.starts_with('/') {
            raw_base.to_owned()
        } else {
            format!("/{raw_base}")
        };
        return CompletionContext::TypePath { base, prefix };
    }

    // Check if immediately preceded by `.`, `?.`, or `:`.
    if id_start > 0 && matches!(bytes[id_start - 1], b'.' | b':') {
        let mut recv_end = id_start - 1;
        if recv_end > 0 && bytes[recv_end - 1] == b'?' {
            recv_end -= 1;
        }
        let mut recv_start = recv_end;
        while recv_start > 0
            && (is_ident_byte(bytes[recv_start - 1]) || bytes[recv_start - 1] == b'.')
        {
            recv_start -= 1;
        }
        let receiver = before[recv_start..recv_end].trim();
        if !receiver.is_empty() {
            return CompletionContext::Member {
                receiver: receiver.to_owned(),
                prefix,
            };
        }
    }

    CompletionContext::Identifier { prefix }
}

fn extract_include_path(line: &str, col: usize) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with("#include") {
        return None;
    }
    let first_q = line.find('"')?;
    let rest = &line[first_q + 1..];
    let second_q = first_q + 1 + rest.find('"')?;
    let byte_col = char_col_to_byte(line, col);
    if byte_col >= first_q && byte_col <= second_q {
        Some(line[first_q + 1..second_q].replace('\\', "/"))
    } else {
        None
    }
}

fn leading_indent(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ' || *b == b'\t').count()
}

fn extract_header_type_path(trimmed: &str) -> Option<String> {
    let end = trimmed
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '/')
        .unwrap_or(trimmed.len());
    let head = trimmed[..end].trim_end_matches('/');
    if head.is_empty() {
        None
    } else {
        Some(head.to_owned())
    }
}

fn extract_preceding_comment(text: &str, line_1based: u32) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let idx = line_1based.checked_sub(1)? as usize;
    if idx == 0 || idx > lines.len() {
        return None;
    }
    let mut collected = Vec::new();
    let mut cur = idx - 1;
    loop {
        let trimmed = lines[cur].trim();
        if let Some(body) = trimmed
            .strip_prefix("///")
            .or_else(|| trimmed.strip_prefix("//"))
        {
            collected.push(body.trim().to_owned());
        } else {
            break;
        }
        if cur == 0 {
            break;
        }
        cur -= 1;
    }
    if collected.is_empty() {
        None
    } else {
        collected.reverse();
        Some(collected.join("\n"))
    }
}

pub(crate) fn normalize_dm_path(raw: &str, current_type: &str) -> String {
    let cleaned = raw.trim().trim_end_matches('/');
    if cleaned.starts_with('/') {
        cleaned.to_owned()
    } else if current_type.is_empty() {
        format!("/{cleaned}")
    } else {
        format!("{current_type}/{cleaned}")
    }
}

pub(crate) fn split_member_path(path: &str) -> Option<(&str, &str, &str)> {
    for marker in ["/proc/", "/verb/", "/var/"] {
        if let Some((owner, rest)) = path.rsplit_once(marker) {
            let name = rest.rsplit('/').next().unwrap_or(rest);
            if !name.is_empty() {
                return Some((owner, marker.trim_matches('/'), name));
            }
        }
    }
    None
}

fn split_trailing_marker(base: &str) -> Option<(&str, &str)> {
    for marker in ["/proc", "/verb", "/var"] {
        if let Some(owner) = base.strip_suffix(marker) {
            return Some((owner, marker.trim_start_matches('/')));
        }
    }
    None
}

pub(crate) fn matches_prefix(name: &str, prefix_lc: &str) -> bool {
    prefix_lc.is_empty() || name.to_ascii_lowercase().starts_with(prefix_lc)
}

pub fn format_var_type(vt: &VarType) -> String {
    let mut parts = Vec::new();
    if vt.flags.contains(VarTypeFlags::CONST) {
        parts.push("const".to_owned());
    }
    if vt.flags.contains(VarTypeFlags::STATIC) {
        parts.push("static".to_owned());
    }
    if vt.flags.contains(VarTypeFlags::TMP) {
        parts.push("tmp".to_owned());
    }
    if vt.flags.contains(VarTypeFlags::FINAL) {
        parts.push("final".to_owned());
    }
    for seg in vt.type_path.iter() {
        parts.push(seg.clone());
    }
    parts.join("/")
}

pub fn format_var_detail(name: &str, var: &TypeVar) -> String {
    let mut out = String::from("var");
    if let Some(decl) = &var.declaration {
        let vt = format_var_type(&decl.var_type);
        if !vt.is_empty() {
            out.push('/');
            out.push_str(&vt);
        }
    }
    out.push('/');
    out.push_str(name);
    if let Some(c) = &var.value.constant {
        out.push_str(" = ");
        out.push_str(&format_constant(c));
    }
    out
}

pub fn format_input_type(input: InputType) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut names = Vec::new();
    const BITS: &[(InputType, &str)] = &[
        (InputType::MOB, "mob"),
        (InputType::OBJ, "obj"),
        (InputType::TEXT, "text"),
        (InputType::NUM, "num"),
        (InputType::FILE, "file"),
        (InputType::TURF, "turf"),
        (InputType::KEY, "key"),
        (InputType::NULL, "null"),
        (InputType::AREA, "area"),
        (InputType::ICON, "icon"),
        (InputType::SOUND, "sound"),
        (InputType::MESSAGE, "message"),
        (InputType::ANYTHING, "anything"),
        (InputType::PASSWORD, "password"),
        (InputType::COMMAND_TEXT, "command_text"),
        (InputType::COLOR, "color"),
        (InputType::LIST, "list"),
    ];
    for &(flag, label) in BITS {
        if input.contains(flag) {
            names.push(label);
        }
    }
    names.join("|")
}

pub fn format_parameter(param: &Parameter) -> String {
    let mut out = String::new();
    let vt = format_var_type(&param.var_type);
    if !vt.is_empty() {
        out.push_str(&vt);
        out.push('/');
    }
    out.push_str(&param.name);
    if let Some(expr) = &param.default {
        out.push_str(" = ");
        out.push_str(&format_expr_brief(expr));
    }
    if let Some(it) = param.input_type {
        let formatted = format_input_type(it);
        if !formatted.is_empty() {
            out.push_str(" as ");
            out.push_str(&formatted);
        }
    }
    out
}

fn format_expr_brief(expr: &Expression) -> String {
    match expr.as_term() {
        Some(Term::Null) => "null".to_owned(),
        Some(Term::Int(n)) => n.to_string(),
        Some(Term::Float(f)) => format_f32(*f),
        Some(Term::String(s)) => format!("{:?}", s.as_str()),
        Some(Term::Resource(r)) => format!("'{r}'"),
        Some(Term::Ident(id)) => id.as_str().to_owned(),
        Some(Term::Prefab(p)) => {
            let mut s = String::new();
            for (_, seg) in p.path.iter() {
                s.push('/');
                s.push_str(seg);
            }
            s
        }
        Some(Term::List(items)) if items.is_empty() => "list()".to_owned(),
        Some(Term::List(_)) => "list(...)".to_owned(),
        _ => "...".to_owned(),
    }
}

pub fn format_proc_signature(
    type_path: &str,
    name: &str,
    decl: Option<&ProcDeclaration>,
    val: &ProcValue,
) -> String {
    let kind_str = match decl.map(|d| d.kind).unwrap_or(ProcDeclKind::Proc) {
        ProcDeclKind::Proc => "proc",
        ProcDeclKind::Verb => "verb",
    };
    let final_prefix = if decl.is_some_and(|d| d.flags.is_final()) {
        "final/"
    } else {
        ""
    };
    let params: Vec<String> = val.parameters.iter().map(format_parameter).collect();
    let mut sig = format!("{type_path}/{kind_str}/{final_prefix}{name}({})", params.join(", "));
    if let Some(d) = decl {
        match &d.return_type {
            ProcReturnType::InputType(it) if !it.is_empty() => {
                sig.push_str(" as ");
                sig.push_str(&format_input_type(*it));
            }
            ProcReturnType::TypePath(parts) if !parts.is_empty() => {
                sig.push_str(" as /");
                sig.push_str(&parts.join("/"));
            }
            _ => {}
        }
    }
    sig
}

pub fn format_constant(c: &Constant) -> String {
    match c {
        Constant::Null(_) => "null".to_owned(),
        Constant::Float(f) => format_f32(*f),
        Constant::String(s) => format!("{:?}", s.as_str()),
        Constant::Resource(r) => format!("'{}'", r.as_str()),
        Constant::Prefab(pop) => format!("/{}", pop.path.join("/")),
        Constant::List(items) if items.is_empty() => "list()".to_owned(),
        Constant::List(items) => format!("list({} items)", items.len()),
        Constant::New { type_, .. } => match type_ {
            Some(pop) => format!("new /{}()", pop.path.join("/")),
            None => "new()".to_owned(),
        },
        Constant::Call(func, _) => {
            let fname = match func {
                ConstFn::Icon => "icon",
                ConstFn::Matrix => "matrix",
                ConstFn::Newlist => "newlist",
                ConstFn::Sound => "sound",
                ConstFn::Filter => "filter",
                ConstFn::File => "file",
                ConstFn::Generator => "generator",
            };
            format!("{fname}(...)")
        }
    }
}

fn format_f32(f: f32) -> String {
    if f.fract() == 0.0 && f.abs() < 1e7 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

fn macro_parts(def: &Define) -> (String, Vec<String>, bool, bool) {
    let body: String = def
        .substitution()
        .iter()
        .map(|t| t.to_string())
        .collect::<String>()
        .trim()
        .to_owned();
    match def {
        Define::Function { params, variadic, .. } => (body, params.clone(), *variadic, true),
        Define::Constant { .. } => (body, Vec::new(), false, false),
    }
}

/// Returns `true` if `block` contains a `..()` parent proc invocation.
pub(crate) fn block_calls_parent(block: &[Spanned<Statement>]) -> bool {
    for stmt in block {
        if stmt_calls_parent(&stmt.elem) {
            return true;
        }
    }
    false
}

fn stmt_calls_parent(stmt: &Statement) -> bool {
    match stmt {
        Statement::Expr(e) | Statement::Throw(e) | Statement::Del(e) => expr_calls_parent(e),
        Statement::Return(e) | Statement::Crash(e) => e.as_deref().is_some_and(expr_calls_parent),
        Statement::Var(v) => v.value.as_ref().is_some_and(expr_calls_parent),
        Statement::Vars(vs) => vs
            .iter()
            .any(|v| v.value.as_ref().is_some_and(expr_calls_parent)),
        Statement::While { condition, block } => {
            expr_calls_parent(condition) || block_calls_parent(block)
        }
        Statement::DoWhile { block, condition } => {
            block_calls_parent(block) || expr_calls_parent(&condition.elem)
        }
        Statement::If { arms, else_arm } => {
            arms.iter()
                .any(|(c, b)| expr_calls_parent(&c.elem) || block_calls_parent(b))
                || else_arm.as_deref().is_some_and(block_calls_parent)
        }
        Statement::ForInfinite { block }
        | Statement::Label { block, .. }
        | Statement::Block(block) => block_calls_parent(block),
        Statement::Spawn { delay, block } => {
            delay.as_deref().is_some_and(expr_calls_parent) || block_calls_parent(block)
        }
        Statement::ForLoop { init, test, inc, block } => {
            init.as_deref().is_some_and(stmt_calls_parent)
                || test.as_deref().is_some_and(expr_calls_parent)
                || inc.as_deref().is_some_and(stmt_calls_parent)
                || block_calls_parent(block)
        }
        Statement::ForList(fl) => {
            fl.in_list.as_ref().is_some_and(expr_calls_parent) || block_calls_parent(&fl.block)
        }
        Statement::ForKeyValue(fkv) => {
            fkv.in_list.as_ref().is_some_and(expr_calls_parent) || block_calls_parent(&fkv.block)
        }
        Statement::ForRange(fr) => {
            expr_calls_parent(&fr.start)
                || expr_calls_parent(&fr.end)
                || fr.step.as_deref().is_some_and(expr_calls_parent)
                || block_calls_parent(&fr.block)
        }
        Statement::Switch { input, cases, default } => {
            expr_calls_parent(input)
                || cases.iter().any(|(_, b)| block_calls_parent(b))
                || default.as_deref().is_some_and(block_calls_parent)
        }
        Statement::TryCatch {
            try_block,
            catch_block,
            ..
        } => block_calls_parent(try_block) || block_calls_parent(catch_block),
        Statement::Setting { .. }
        | Statement::Continue(_)
        | Statement::Break(_)
        | Statement::Goto(_) => false,
    }
}

fn expr_calls_parent(expr: &Expression) -> bool {
    match expr {
        Expression::Base { term, follow } => {
            term_calls_parent(&term.elem) || follow.iter().any(|f| follow_calls_parent(&f.elem))
        }
        Expression::BinaryOp { lhs, rhs, .. } | Expression::AssignOp { lhs, rhs, .. } => {
            expr_calls_parent(lhs) || expr_calls_parent(rhs)
        }
        Expression::TernaryOp { cond, if_, else_ } => {
            expr_calls_parent(cond) || expr_calls_parent(if_) || expr_calls_parent(else_)
        }
    }
}

fn follow_calls_parent(follow: &dm::ast::Follow) -> bool {
    match follow {
        dm::ast::Follow::Index(_, e) => expr_calls_parent(e),
        dm::ast::Follow::Call(_, _, args) => args.iter().any(expr_calls_parent),
        _ => false,
    }
}

fn term_calls_parent(term: &Term) -> bool {
    match term {
        Term::ParentCall(_) => true,
        Term::Expr(e) => expr_calls_parent(e),
        Term::InterpString(_, parts) => parts
            .iter()
            .any(|(e, _)| e.as_ref().is_some_and(expr_calls_parent)),
        Term::Call(_, args)
        | Term::SelfCall(args)
        | Term::GlobalCall(_, args)
        | Term::List(args) => args.iter().any(expr_calls_parent),
        Term::NewImplicit { args }
        | Term::NewPrefab { args, .. }
        | Term::NewMiniExpr { args, .. } => {
            args.as_deref().is_some_and(|a| a.iter().any(expr_calls_parent))
        }
        Term::Input { args, in_list, .. } | Term::Locate { args, in_list } => {
            args.iter().any(expr_calls_parent) || in_list.as_deref().is_some_and(expr_calls_parent)
        }
        Term::Pick(items) => items
            .iter()
            .any(|(w, e)| w.as_ref().is_some_and(expr_calls_parent) || expr_calls_parent(e)),
        Term::DynamicCall(lhs, rhs) => {
            lhs.iter().any(expr_calls_parent) || rhs.iter().any(expr_calls_parent)
        }
        Term::ExternalCall { library, function, args } => {
            library.as_deref().is_some_and(expr_calls_parent)
                || expr_calls_parent(function)
                || args.iter().any(expr_calls_parent)
        }
        _ => false,
    }
}

/// Detect whether `byte_col` sits on `..` of a `..()` parent proc call.
pub(crate) fn cursor_on_parent_call(line: &str, byte_col: usize) -> bool {
    let bytes = line.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    let idx = byte_col.min(bytes.len().saturating_sub(1));
    // Check windows `[i..i+2]` == `..` followed by optional whitespace and `(`.
    let start = idx.saturating_sub(2);
    let end = (idx + 1).min(bytes.len().saturating_sub(1));
    for i in start..end {
        if bytes[i] == b'.' && bytes[i + 1] == b'.' {
            if i > 0 && bytes[i - 1] == b'.' {
                continue;
            }
            if byte_col < i || byte_col > i + 2 {
                continue;
            }
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'(' {
                return true;
            }
        }
    }
    false
}

/// Detect `TYPE_PROC_REF(/type, proc)`, `PROC_REF(proc)`, `GLOBAL_PROC_REF(proc)` when
/// cursor sits on the proc name argument. Returns `(owner_type_path, proc_name)`.
pub(crate) fn extract_proc_ref_target(
    line: &str,
    byte_col: usize,
    current_type: &str,
) -> Option<(String, String)> {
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
    let proc_name = &line[id_start..id_end];
    if matches!(
        proc_name,
        "TYPE_PROC_REF" | "PROC_REF" | "GLOBAL_PROC_REF" | "TYPE_VERB_REF" | "VERB_REF"
    ) {
        return None;
    }
    // Walk backwards to find enclosing `(`.
    let mut depth = 0i32;
    let mut open_paren = None;
    let mut i = id_start;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                if depth == 0 {
                    open_paren = Some(i);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let open = open_paren?;
    let mut m_end = open;
    while m_end > 0 && bytes[m_end - 1].is_ascii_whitespace() {
        m_end -= 1;
    }
    let mut m_start = m_end;
    while m_start > 0 && is_ident_byte(bytes[m_start - 1]) {
        m_start -= 1;
    }
    let macro_name = &line[m_start..m_end];
    match macro_name {
        "PROC_REF" | "VERB_REF" => {
            if line[open + 1..id_start].trim().is_empty() {
                Some((current_type.to_owned(), proc_name.to_owned()))
            } else {
                None
            }
        }
        "GLOBAL_PROC_REF" => {
            if line[open + 1..id_start].trim().is_empty() {
                Some((String::new(), proc_name.to_owned()))
            } else {
                None
            }
        }
        "TYPE_PROC_REF" | "TYPE_VERB_REF" => {
            let before = line[open + 1..id_start].trim();
            let raw_ty = before.strip_suffix(',')?.trim().trim_end_matches('/');
            if raw_ty.is_empty() {
                return None;
            }
            let norm = if raw_ty.starts_with('/') {
                raw_ty.to_owned()
            } else {
                format!("/{raw_ty}")
            };
            Some((norm, proc_name.to_owned()))
        }
        _ => None,
    }
}

/// Multi-line aware version of `extract_component_named_arg`: handles both single-line
/// `AddComponent(/datum/component/foo, kw = val)` and multi-line `\` / paren calls up to 16 lines back.
pub(crate) fn extract_component_named_arg_multiline(
    lines: &[&str],
    line0: usize,
    byte_col: usize,
) -> Option<(String, String)> {
    let cur_line = *lines.get(line0)?;
    if let Some(hit) = extract_component_named_arg(cur_line, byte_col) {
        return Some(hit);
    }
    let bytes = cur_line.as_bytes();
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
    let after = cur_line[id_end..].trim_start();
    if !after.starts_with('=') || after.starts_with("==") {
        return None;
    }
    let arg_name = &cur_line[id_start..id_end];
    let start_l = line0.saturating_sub(16);
    let mut joined = String::new();
    for l in &lines[start_l..line0] {
        let cleaned = l.split("//").next().unwrap_or(l).trim().trim_end_matches('\\').trim();
        joined.push_str(cleaned);
        joined.push(' ');
    }
    let joined_offset = joined.len() + id_start;
    joined.push_str(cur_line);
    extract_component_named_arg(&joined, joined_offset).map(|(ty, _)| (ty, arg_name.to_owned()))
}

/// Detect `(receiver_expr, field_name)` when cursor is on the 2nd argument of common SS13
/// receiver-field macros (`COOLDOWN_START(mecha, sound_cooldown, ...)`, `VARSET_CALLBACK(SSticker, force_ending, ...)`, etc.).
pub(crate) fn extract_macro_receiver_field(
    lines: &[&str],
    line0: usize,
    byte_col: usize,
) -> Option<(String, String)> {
    let line = *lines.get(line0)?;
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
    let field_name = &line[id_start..id_end];
    // Find enclosing `(`.
    let mut depth = 0i32;
    let mut open = None;
    let mut i = id_start;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                if depth == 0 {
                    open = Some(i);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let open = open?;
    let mut m_end = open;
    while m_end > 0 && bytes[m_end - 1].is_ascii_whitespace() {
        m_end -= 1;
    }
    let mut m_start = m_end;
    while m_start > 0 && is_ident_byte(bytes[m_start - 1]) {
        m_start -= 1;
    }
    let macro_name = &line[m_start..m_end];
    if !matches!(
        macro_name,
        "COOLDOWN_START"
            | "COOLDOWN_RESET"
            | "COOLDOWN_FINISHED"
            | "COOLDOWN_TIMELEFT"
            | "TIMER_COOLDOWN_START"
            | "TIMER_COOLDOWN_CHECK"
            | "TIMER_COOLDOWN_END"
            | "VARSET_CALLBACK"
            | "NAMEOF"
            | "LAZYACCESS"
            | "LAZYSET"
    ) {
        return None;
    }
    // Confirm `field_name` is the 2nd top-level argument (`macro(recv, field_name, ...)`).
    let before_field = &line[open + 1..id_start];
    let mut commas = 0usize;
    let mut d = 0usize;
    for b in before_field.bytes() {
        match b {
            b'(' | b'[' | b'{' => d += 1,
            b')' | b']' | b'}' => d = d.saturating_sub(1),
            b',' if d == 0 => commas += 1,
            _ => {}
        }
    }
    if commas != 1 {
        return None;
    }
    let recv = before_field.split(',').next()?.trim();
    if recv.is_empty() || recv == "src" {
        return None;
    }
    Some((recv.to_owned(), field_name.to_owned()))
}

fn update_delim_balance(line: &str, depth: &mut i32) {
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
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            break;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'(' | b'[' | b'{' => *depth += 1,
            b')' | b']' | b'}' => *depth = (*depth - 1).max(0),
            _ => {}
        }
        i += 1;
    }
}

/// Detect named argument `kw = ...` inside `AddComponent(/datum/component/foo, ..., kw = val)`
/// or `AddElement(/datum/element/bar, ..., kw = val)` when cursor is on `kw`.
pub(crate) fn extract_component_named_arg(line: &str, byte_col: usize) -> Option<(String, String)> {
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
    // Must be followed by `=` (and not `==`).
    let after = line[id_end..].trim_start();
    if !after.starts_with('=') || after.starts_with("==") {
        return None;
    }
    let arg_name = &line[id_start..id_end];

    // Find enclosing `AddComponent(` / `_AddComponent(` / `AddElement(` / `_AddElement(`.
    let mut depth = 0i32;
    let mut i = id_start;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                if depth == 0 {
                    let mut m_end = i;
                    while m_end > 0 && bytes[m_end - 1].is_ascii_whitespace() {
                        m_end -= 1;
                    }
                    let mut m_start = m_end;
                    while m_start > 0 && is_ident_byte(bytes[m_start - 1]) {
                        m_start -= 1;
                    }
                    let call_name = &line[m_start..m_end];
                    if matches!(
                        call_name,
                        "AddComponent" | "_AddComponent" | "AddElement" | "_AddElement" | "LoadComponent"
                    ) {
                        let first_arg = line[i + 1..id_start]
                            .split(',')
                            .next()?
                            .trim()
                            .trim_start_matches("list(")
                            .trim();
                        if first_arg.starts_with('/') {
                            let end = first_arg
                                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '/')
                                .unwrap_or(first_arg.len());
                            let ty = first_arg[..end].trim_end_matches('/');
                            if !ty.is_empty() {
                                return Some((ty.to_owned(), arg_name.to_owned()));
                            }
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

fn extract_macro_call_args_at(line: &str, byte_col: usize, macro_name: &str) -> Option<Vec<String>> {
    let bytes = line.as_bytes();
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
    if &line[id_start..id_end] != macro_name {
        return None;
    }
    parse_paren_call_args(line, id_end).map(|(args, _)| args)
}

fn parse_paren_call_args(text: &str, after_name: usize) -> Option<(Vec<String>, usize)> {
    let bytes = text.as_bytes();
    let mut i = after_name;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'(' {
        return None;
    }
    i += 1;
    let mut args = Vec::new();
    let mut cur_start = i;
    let mut depth = 1usize;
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
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    let arg = text[cur_start..i].trim();
                    if !arg.is_empty() || !args.is_empty() {
                        args.push(arg.to_owned());
                    }
                    return Some((args, i + 1));
                }
            }
            b',' if depth == 1 => {
                args.push(text[cur_start..i].trim().to_owned());
                cur_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn substitute_macro_body(m: &MacroInfo, args: &[String]) -> String {
    if !m.is_function || m.params.is_empty() {
        return m.body.clone();
    }
    let mut map: HashMap<&str, String> = HashMap::new();
    let fixed_count = if m.variadic {
        m.params.len().saturating_sub(1)
    } else {
        m.params.len()
    };
    for (idx, param) in m.params.iter().take(fixed_count).enumerate() {
        map.insert(param.as_str(), args.get(idx).cloned().unwrap_or_default());
    }
    if m.variadic {
        let rest = if args.len() > fixed_count {
            args[fixed_count..].join(", ")
        } else {
            String::new()
        };
        if let Some(last_param) = m.params.last() {
            map.insert(last_param.as_str(), rest.clone());
        }
        map.insert("__VA_ARGS__", rest);
    }

    let body = &m.body;
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            out.push(b as char);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            } else if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        // Skip `/* ... */` block comments so apostrophes/quotes inside doc comments never
        // disable macro parameter substitution for the rest of the macro body (e.g. `INVOKE_ASYNC`).
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        // Handle `##` token paste operator
        if b == b'#' && i + 1 < bytes.len() && bytes[i + 1] == b'#' {
            // Trim trailing spaces immediately before `##`, and skip spaces after `##`.
            while out.ends_with(' ') || out.ends_with('\t') {
                out.pop();
            }
            i += 2;
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let ident = &body[start..i];
            if let Some(val) = map.get(ident) {
                // Handle `, ##arguments` elision when variadic arg is empty
                if val.is_empty() && out.trim_end().ends_with(',') {
                    while out.ends_with(' ') || out.ends_with('\t') {
                        out.pop();
                    }
                    if out.ends_with(',') {
                        out.pop();
                    }
                } else {
                    out.push_str(val);
                }
            } else {
                out.push_str(ident);
            }
        } else {
            let ch = body[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_block_filters_synthetic_for_target_locals() {
        let ctx = dm::Context::default();
        let src = r#"/proc/f(H, list/L)
    for(H.idx in L)
        var/inside = 1
    for(L[1], L[2] in L)
        world.log << L[1]
    for(var/k, H.idx in L)
        world.log << k
    for(H.idx = 1 to 3)
        world.log << H.idx
"#;
        let file = ctx.register_file(Path::new("test.dm"));
        let lexer = dm::lexer::Lexer::new(&ctx, file, src.as_bytes());
        let tree = dm::parser::parse(&ctx, dm::indents::IndentProcessor::new(&ctx, lexer));
        let proc_val = tree.root().get_proc("f").unwrap();
        let code = proc_val.code.as_ref().unwrap();
        let mut locals = Vec::new();
        let mut max_line = 0;
        inspect_block(code, file, &mut max_line, &mut locals);
        let names: Vec<&str> = locals.iter().map(|l| l.name.as_str()).collect();
        assert!(names.contains(&"inside"), "locals: {names:?}");
        assert!(names.contains(&"k"), "locals: {names:?}");
        assert!(!names.contains(&dm::ast::LOOP_VALUE), "leaked LOOP_VALUE: {names:?}");
        assert!(!names.contains(&dm::ast::LOOP_KEY), "leaked LOOP_KEY: {names:?}");
    }

    #[test]
    fn strip_windows_verbatim_handles_drive_and_unc_paths() {
        assert_eq!(
            strip_windows_verbatim(r"\\?\C:\Users\dev\tgstation\world.dme"),
            r"C:\Users\dev\tgstation\world.dme"
        );
        assert_eq!(
            strip_windows_verbatim(r"\\?\c:\Users\dev\world.dme"),
            r"C:\Users\dev\world.dme"
        );
        assert_eq!(
            strip_windows_verbatim(r"c:\proj\hello.dm"),
            r"C:\proj\hello.dm"
        );
        assert_eq!(
            strip_windows_verbatim(r"\\?\UNC\server\share\code.dm"),
            r"\\server\share\code.dm"
        );
        assert_eq!(
            strip_windows_verbatim("/home/dev/ss13/world.dme"),
            "/home/dev/ss13/world.dme"
        );
    }

    #[test]
    fn detects_ss13_cbt_for_tg_and_custom_guards() {
        let base = std::env::temp_dir().join(format!(
            "dmrun_cbt_detect_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let plain_dir = base.join("plain");
        let tg_dir = base.join("tg");
        let custom_dir = base.join("custom");
        std::fs::create_dir_all(&plain_dir).unwrap();
        std::fs::create_dir_all(&tg_dir).unwrap();
        std::fs::create_dir_all(custom_dir.join("code")).unwrap();

        let plain_dme = plain_dir.join("hello.dme");
        std::fs::write(&plain_dme, "#include \"world.dm\"\n").unwrap();
        assert!(!detects_ss13_cbt(&plain_dme));

        let tg_dme = tg_dir.join("tgstation.dme");
        std::fs::write(&tg_dme, "// tg\n").unwrap();
        assert!(detects_ss13_cbt(&tg_dme));

        let custom_dme = custom_dir.join("my_server.dme");
        std::fs::write(&custom_dme, "// custom\n").unwrap();
        std::fs::write(
            custom_dir.join("code").join("_compile_options.dm"),
            "#ifndef CBT\n#error Compile with tools/build\n#endif\n",
        )
        .unwrap();
        assert!(detects_ss13_cbt(&custom_dme));

        let _ = std::fs::remove_dir_all(&base);
    }
}
