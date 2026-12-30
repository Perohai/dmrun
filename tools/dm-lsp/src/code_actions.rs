//! LSP 3.17 Quick-Fix & Refactor Code Actions (`textDocument/codeAction`) and fast
//! single-file overlay syntax diagnostics (`quick_overlay_diagnostics`) for `dmrun-lsp`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use dm::objtree::TypeRef;
use serde_json::{json, Value};

use crate::features::{scan_code_spans_stateful, CodeScanState};
use crate::workspace::{char_col_to_byte, is_ident_byte, normalize_path, path_to_uri, WorkspaceIndex};

// ---------------------------------------------------------------------------
// 1. Fast (<2ms), Zero-False-Positive Live Overlay Syntax Diagnostics
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct OpenDelim {
    ch: u8,
    line0: u32,
    col0: u32,
}

#[derive(Debug, Clone)]
struct PpIfFrame {
    directive: String,
    line0: u32,
    col0: u32,
    saved_delims: Vec<OpenDelim>,
    first_branch_delims: Option<Vec<OpenDelim>>,
    /// True when `#if 0` disables this branch (skip delimiter/string checks until `#else`/`#elif`/`#endif`).
    inactive_zero: bool,
}

/// Fast (<2ms), zero-false-positive live single-file overlay syntax diagnostics for large repos
/// on `didChange` (never flags unknown macros!). Checks:
/// - Unclosed `"..."` string on non-continued line / unclosed `{"..."}` multiline string
/// - Unclosed `/* ... */` block comment
/// - Mismatched or unclosed `(`, `[`, `{` (skipping strings, comments, `#warn`/`#error`/`#define`)
/// - Unmatched `#endif` / unclosed `#if`/`#ifdef`/`#ifndef`
pub fn quick_overlay_diagnostics(text: &str) -> Vec<Value> {
    let mut diags: Vec<Value> = Vec::new();
    const MAX_DIAGS: usize = 50;

    let mut block_comment_stack: Vec<(u32, u32)> = Vec::new();
    // `Some((open_line0, open_col0, raw_term_opt))`:
    // `raw_term_opt == None` => cooked `{"..."}`, `Some(term)` => `@{"..."}` or `@(TERM)...TERM`.
    let mut multiline_string: Option<(u32, u32, Option<Vec<u8>>)> = None;
    // Active `\`-continued `"..."` string: `(open_line0, open_col0)`.
    let mut continued_string: Option<(u32, u32)> = None;
    let mut in_pp_continuation = false;
    let mut in_define_continuation = false;

    let mut delim_stack: Vec<OpenDelim> = Vec::new();
    let mut pp_if_stack: Vec<PpIfFrame> = Vec::new();

    for (line_idx, raw_line) in text.split('\n').enumerate() {
        let line0 = line_idx as u32;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let bytes = line.as_bytes();
        let len = bytes.len();

        // Handle `\`-continued `#define` / `#warn` / `#error` / etc.
        if in_pp_continuation {
            if in_define_continuation {
                scan_define_multiline_openers(
                    line,
                    line0,
                    &mut block_comment_stack,
                    &mut multiline_string,
                );
            }
            if multiline_string.is_some() || !block_comment_stack.is_empty() {
                in_pp_continuation = false;
                in_define_continuation = false;
            } else {
                in_pp_continuation = line.trim_end_matches([' ', '\t']).ends_with('\\');
                if !in_pp_continuation {
                    in_define_continuation = false;
                }
            }
            continue;
        }

        // Handle preprocessor directives when outside block comments and multiline/continued strings.
        if block_comment_stack.is_empty()
            && multiline_string.is_none()
            && continued_string.is_none()
        {
            let trimmed = line.trim_start_matches([' ', '\t']);
            if let Some(after_hash) = trimmed.strip_prefix('#') {
                let hash_byte = len - trimmed.len();
                let hash_col0 = byte_to_utf16_col(line, hash_byte);
                let after_ws = after_hash.trim_start_matches([' ', '\t']);
                let word_len = after_ws
                    .bytes()
                    .take_while(|b| b.is_ascii_alphabetic())
                    .count();
                let word = &after_ws[..word_len];
                let rest = after_ws[word_len..].trim();

                match word {
                    "if" | "ifdef" | "ifndef" => {
                        let inactive_zero = word == "if"
                            && rest.split("//").next().unwrap_or("").trim() == "0";
                        pp_if_stack.push(PpIfFrame {
                            directive: word.to_owned(),
                            line0,
                            col0: hash_col0,
                            saved_delims: delim_stack.clone(),
                            first_branch_delims: None,
                            inactive_zero,
                        });
                    }
                    "elif" | "else" => {
                        if let Some(top) = pp_if_stack.last_mut() {
                            if !top.inactive_zero && top.first_branch_delims.is_none() {
                                top.first_branch_delims = Some(delim_stack.clone());
                            }
                            delim_stack = top.saved_delims.clone();
                            top.inactive_zero = word == "elif"
                                && rest.split("//").next().unwrap_or("").trim() == "0";
                        }
                    }
                    "endif" => {
                        if let Some(frame) = pp_if_stack.pop() {
                            if frame.inactive_zero {
                                if let Some(prev_branch) = frame.first_branch_delims {
                                    delim_stack = prev_branch;
                                } else {
                                    delim_stack = frame.saved_delims;
                                }
                            }
                        } else if diags.len() < MAX_DIAGS {
                            diags.push(make_syntax_diag(
                                line0,
                                hash_col0,
                                hash_col0 + 6,
                                "unmatched-endif",
                                "unmatched #endif without matching #if/#ifdef/#ifndef",
                            ));
                        }
                    }
                    "define" => {
                        scan_define_multiline_openers(
                            line,
                            line0,
                            &mut block_comment_stack,
                            &mut multiline_string,
                        );
                        if multiline_string.is_none() && block_comment_stack.is_empty() {
                            in_pp_continuation = line.trim_end_matches([' ', '\t']).ends_with('\\');
                            in_define_continuation = in_pp_continuation;
                        }
                    }
                    _ => {
                        // `#warn`, `#error`, `#include`, `#undef`, `#pragma`, etc.
                        in_pp_continuation = line.trim_end_matches([' ', '\t']).ends_with('\\');
                        in_define_continuation = false;
                    }
                }
                continue;
            }
        }

        // Skip body of `#if 0` blocks (still tracking nested `#if*`/`#endif` above).
        if pp_if_stack.iter().any(|f| f.inactive_zero) {
            continue;
        }

        let mut i = 0usize;
        while i < len {
            // 1. Inside nested `/* ... */` block comment
            if !block_comment_stack.is_empty() {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    block_comment_stack.push((line0, byte_to_utf16_col(line, i)));
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    block_comment_stack.pop();
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }

            // 2. Inside multiline string `{"..."}`, `@{"..."}`, or `@(TERM)...TERM`
            if let Some((_, _, ref raw_term)) = multiline_string {
                if let Some(term) = raw_term {
                    if let Some(pos) = find_bytes(&bytes[i..], term) {
                        i += pos + term.len();
                        multiline_string = None;
                    } else {
                        break;
                    }
                } else {
                    // Cooked `{"..."}`
                    if bytes[i] == b'\\' {
                        i = advance_escaped(bytes, i);
                        continue;
                    }
                    if bytes[i] == b'[' {
                        i = skip_interp(bytes, i + 1);
                        continue;
                    }
                    if i + 1 < len && bytes[i] == b'"' && bytes[i + 1] == b'}' {
                        multiline_string = None;
                        i += 2;
                        continue;
                    }
                    i += 1;
                }
                continue;
            }

            // 3. Inside `\`-continued `"..."` string
            if let Some((open_line0, open_col0)) = continued_string {
                let mut closed = false;
                let mut continues = false;
                while i < len {
                    if bytes[i] == b'\\' {
                        if i + 1 >= len {
                            continues = true;
                            i = len;
                            break;
                        }
                        i = advance_escaped(bytes, i);
                        continue;
                    }
                    if bytes[i] == b'[' {
                        i = skip_interp(bytes, i + 1);
                        continue;
                    }
                    if bytes[i] == b'"' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if closed {
                    continued_string = None;
                } else if !continues {
                    continued_string = None;
                    if diags.len() < MAX_DIAGS {
                        diags.push(make_syntax_diag(
                            open_line0,
                            open_col0,
                            open_col0 + 1,
                            "unclosed-string",
                            "unclosed string literal",
                        ));
                    }
                }
                continue;
            }

            // 4. Normal DM code
            let b = bytes[i];

            // Line comment `// ...`
            if i + 1 < len && b == b'/' && bytes[i + 1] == b'/' {
                break;
            }

            // Block comment `/*`
            if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
                block_comment_stack.push((line0, byte_to_utf16_col(line, i)));
                i += 2;
                continue;
            }

            // Raw string `@{"..."}`, `@(TERM)...TERM`, `@X...X`
            if b == b'@' && i + 1 < len {
                let open_col0 = byte_to_utf16_col(line, i);
                if i + 2 < len && bytes[i + 1] == b'{' && bytes[i + 2] == b'"' {
                    i += 3;
                    if let Some(pos) = find_bytes(&bytes[i..], b"\"}") {
                        i += pos + 2;
                    } else {
                        multiline_string = Some((line0, open_col0, Some(b"\"}".to_vec())));
                        break;
                    }
                    continue;
                }
                if bytes[i + 1] == b'(' {
                    if let Some(close_rel) = bytes[i + 2..].iter().position(|&c| c == b')') {
                        let term = bytes[i + 2..i + 2 + close_rel].to_vec();
                        i = i + 2 + close_rel + 1;
                        if !term.is_empty() {
                            if let Some(pos) = find_bytes(&bytes[i..], &term) {
                                i += pos + term.len();
                            } else {
                                multiline_string = Some((line0, open_col0, Some(term)));
                                break;
                            }
                        }
                        continue;
                    }
                }
                let delim = bytes[i + 1];
                i += 2;
                let mut closed = false;
                while i < len {
                    if bytes[i] == delim {
                        closed = true;
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if !closed && diags.len() < MAX_DIAGS {
                    diags.push(make_syntax_diag(
                        line0,
                        open_col0,
                        open_col0 + 2,
                        "unclosed-string",
                        "unclosed raw string literal",
                    ));
                }
                continue;
            }

            // Cooked multiline string `{"..."}`
            if i + 1 < len && b == b'{' && bytes[i + 1] == b'"' {
                let open_col0 = byte_to_utf16_col(line, i);
                i += 2;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = advance_escaped(bytes, i);
                        continue;
                    }
                    if bytes[i] == b'[' {
                        i = skip_interp(bytes, i + 1);
                        continue;
                    }
                    if i + 1 < len && bytes[i] == b'"' && bytes[i + 1] == b'}' {
                        closed = true;
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    multiline_string = Some((line0, open_col0, None));
                }
                continue;
            }

            // Cooked `"..."` string (with `\` continuation and `[expr]` interpolation)
            if b == b'"' {
                let open_col0 = byte_to_utf16_col(line, i);
                i += 1;
                let mut closed = false;
                let mut continues = false;
                while i < len {
                    if bytes[i] == b'\\' {
                        if i + 1 >= len {
                            continues = true;
                            i = len;
                            break;
                        }
                        i = advance_escaped(bytes, i);
                        continue;
                    }
                    if bytes[i] == b'[' {
                        i = skip_interp(bytes, i + 1);
                        continue;
                    }
                    if bytes[i] == b'"' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if continues {
                    continued_string = Some((line0, open_col0));
                } else if !closed && diags.len() < MAX_DIAGS {
                    diags.push(make_syntax_diag(
                        line0,
                        open_col0,
                        open_col0 + 1,
                        "unclosed-string",
                        "unclosed string literal",
                    ));
                }
                continue;
            }

            // Single-quoted resource literal `'...'`
            if b == b'\'' {
                i += 1;
                while i < len {
                    if bytes[i] == b'\'' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }

            // Opening delimiters `(`, `[`, `{`
            if matches!(b, b'(' | b'[' | b'{') {
                delim_stack.push(OpenDelim {
                    ch: b,
                    line0,
                    col0: byte_to_utf16_col(line, i),
                });
                i += 1;
                continue;
            }

            // Closing delimiters `)`, `]`, `}`
            if matches!(b, b')' | b']' | b'}') {
                let col0 = byte_to_utf16_col(line, i);
                let expected_open = matching_opener(b);
                if let Some(top) = delim_stack.last() {
                    if top.ch == expected_open {
                        delim_stack.pop();
                    } else {
                        if diags.len() < MAX_DIAGS {
                            let expected_close = matching_closer(top.ch) as char;
                            let open_ch = top.ch as char;
                            let close_ch = b as char;
                            let open_line1 = top.line0 + 1;
                            diags.push(make_syntax_diag(
                                line0,
                                col0,
                                col0 + 1,
                                "mismatched-delimiter",
                                &format!(
                                    "mismatched closing '{close_ch}': expected '{expected_close}' to match '{open_ch}' from line {open_line1}"
                                ),
                            ));
                        }
                        // Recover if a matching opener is nearby on the stack.
                        if let Some(pos) = delim_stack
                            .iter()
                            .rposition(|d| d.ch == expected_open)
                        {
                            if delim_stack.len() - pos <= 4 {
                                delim_stack.truncate(pos);
                            }
                        }
                    }
                } else if diags.len() < MAX_DIAGS {
                    diags.push(make_syntax_diag(
                        line0,
                        col0,
                        col0 + 1,
                        "unmatched-delimiter",
                        &format!("unmatched closing '{}'", b as char),
                    ));
                }
                i += 1;
                continue;
            }

            i += 1;
        }
    }

    // EOF checks: unclosed block comments, multiline/continued strings, delimiters, `#if*`.
    if let Some((line0, col0)) = block_comment_stack.first().copied() {
        if diags.len() < MAX_DIAGS {
            diags.push(make_syntax_diag(
                line0,
                col0,
                col0 + 2,
                "unclosed-comment",
                "unclosed '/*' block comment",
            ));
        }
    }

    if let Some((line0, col0, _)) = multiline_string {
        if diags.len() < MAX_DIAGS {
            diags.push(make_syntax_diag(
                line0,
                col0,
                col0 + 2,
                "unclosed-string",
                "unclosed multiline string literal",
            ));
        }
    }

    if let Some((line0, col0)) = continued_string {
        if diags.len() < MAX_DIAGS {
            diags.push(make_syntax_diag(
                line0,
                col0,
                col0 + 1,
                "unclosed-string",
                "unclosed string literal",
            ));
        }
    }

    for open in delim_stack {
        if diags.len() >= MAX_DIAGS {
            break;
        }
        let open_ch = open.ch as char;
        let close_ch = matching_closer(open.ch) as char;
        diags.push(make_syntax_diag(
            open.line0,
            open.col0,
            open.col0 + 1,
            "unclosed-delimiter",
            &format!("unclosed '{open_ch}' (missing '{close_ch}')"),
        ));
    }

    for frame in pp_if_stack {
        if diags.len() >= MAX_DIAGS {
            break;
        }
        let end_col = frame.col0 + 1 + frame.directive.len() as u32;
        diags.push(make_syntax_diag(
            frame.line0,
            frame.col0,
            end_col,
            "unclosed-if",
            &format!("unclosed #{} directive (missing #endif)", frame.directive),
        ));
    }

    diags
}

fn make_syntax_diag(line0: u32, start_col0: u32, end_col0: u32, code: &str, msg: &str) -> Value {
    json!({
        "range": {
            "start": { "line": line0, "character": start_col0 },
            "end": { "line": line0, "character": end_col0.max(start_col0 + 1) }
        },
        "severity": 1,
        "source": "dmrun-syntax",
        "code": code,
        "message": msg,
    })
}

fn matching_opener(close: u8) -> u8 {
    match close {
        b')' => b'(',
        b']' => b'[',
        b'}' => b'{',
        other => other,
    }
}

fn matching_closer(open: u8) -> u8 {
    match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        other => other,
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn advance_escaped(bytes: &[u8], i: usize) -> usize {
    let next = i + 1;
    if next >= bytes.len() {
        return bytes.len();
    }
    let mut end = next + 1;
    while end < bytes.len() && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end += 1;
    }
    end
}

fn skip_interp(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start;
    let mut depth = 1usize;
    while i < len && depth > 0 {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let quote = b;
            let is_raw = i > start && bytes[i - 1] == b'@';
            i += 1;
            while i < len {
                if !is_raw && quote == b'"' && bytes[i] == b'\\' {
                    i = advance_escaped(bytes, i);
                    continue;
                }
                if !is_raw && quote == b'"' && bytes[i] == b'[' {
                    i = skip_interp(bytes, i + 1);
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'[' {
            depth += 1;
        } else if b == b']' {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    len
}

// ---------------------------------------------------------------------------
// 2. LSP 3.17 `textDocument/codeAction` Handler
// ---------------------------------------------------------------------------

impl WorkspaceIndex {
    /// Standard LSP 3.17 `textDocument/codeAction` handler.
    pub fn code_actions(
        &self,
        path: &Path,
        range: &Value,
        diagnostics: &[Value],
        overlays: &HashMap<PathBuf, String>,
    ) -> Vec<Value> {
        let Some(uri) = path_to_uri(path) else {
            return Vec::new();
        };
        let Some(text) = self.read_text(path, overlays) else {
            return Vec::new();
        };
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let lines: Vec<&str> = text
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();

        let mut actions: Vec<Value> = Vec::new();

        for diag in diagnostics {
            let code = diag.get("code").and_then(Value::as_str).unwrap_or("");
            let source = diag.get("source").and_then(Value::as_str).unwrap_or("");
            let message = diag.get("message").and_then(Value::as_str).unwrap_or("");
            let Some(diag_line0) = diag
                .pointer("/range/start/line")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
            else {
                continue;
            };
            let diag_col0 = diag
                .pointer("/range/start/character")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;

            // 1. `missing-parent-call` Quick Fix
            if code == "missing-parent-call" || message.contains("SHOULD_CALL_PARENT") {
                self.push_missing_parent_call_fixes(
                    &uri,
                    &lines,
                    diag_line0,
                    eol,
                    diag,
                    &mut actions,
                );
                continue;
            }

            // 2. `should-not-sleep` Quick Fix
            if code == "should-not-sleep"
                || message.contains("SHOULD_NOT_SLEEP")
                || message.contains("SIGNAL_HANDLER")
            {
                self.push_should_not_sleep_fixes(
                    path,
                    &uri,
                    &text,
                    &lines,
                    diag_line0,
                    eol,
                    diag,
                    &mut actions,
                );
                continue;
            }

            // 3. `unknown-icon-state` (`dmrun-dmi`) Quick Fix
            if code == "unknown-icon-state" || source == "dmrun-dmi" {
                self.push_unknown_icon_state_fixes(
                    path,
                    &uri,
                    &text,
                    &lines,
                    diag_line0,
                    diag_col0,
                    message,
                    diag,
                    &mut actions,
                );
                continue;
            }

            // 4. Typo Fix for `undefined-var` / `undefined-method` / `undefined-proc` / `undefined-ident` / `undefined-type`
            if matches!(
                code,
                "undefined-var"
                    | "undefined-method"
                    | "undefined-proc"
                    | "undefined-ident"
                    | "undefined-type"
            ) {
                self.push_undefined_symbol_typo_fixes(
                    path,
                    &uri,
                    &text,
                    &lines,
                    diag_line0,
                    diag_col0,
                    code,
                    message,
                    diag,
                    &mut actions,
                );
            }
        }

        // 5. `refactor.extract` — Extract Selection to Local Variable
        self.push_extract_local_refactor(path, &uri, &lines, range, eol, overlays, &mut actions);

        actions
    }

    // -----------------------------------------------------------------------
    // Action 1: `missing-parent-call`
    // -----------------------------------------------------------------------

    fn push_missing_parent_call_fixes(
        &self,
        uri: &str,
        lines: &[&str],
        diag_line0: usize,
        eol: &str,
        diag: &Value,
        out: &mut Vec<Value>,
    ) {
        let Some(&header_line) = lines.get(diag_line0) else {
            return;
        };
        let header_ws = leading_ws(header_line);
        let header_indent = visual_indent(header_line);

        // Advance past multi-line proc header parameter lists if open `(` spans lines.
        let mut body_start = diag_line0 + 1;
        let mut paren_depth = paren_delta(header_line);
        while paren_depth > 0 && body_start < lines.len() {
            paren_depth += paren_delta(lines[body_start]);
            body_start += 1;
        }

        // Detect existing proc body indentation; default to `header_ws + "\t"`.
        let mut detected_body_indent: Option<String> = None;
        let mut insert_line = body_start;
        let mut scan = body_start;
        let mut in_block_comment = false;

        while scan < lines.len() {
            let line = lines[scan];
            let trimmed = line.trim();
            if trimmed.is_empty() {
                scan += 1;
                continue;
            }
            if in_block_comment {
                if trimmed.contains("*/") {
                    in_block_comment = false;
                }
                insert_line = scan + 1;
                scan += 1;
                continue;
            }
            let ind = visual_indent(line);
            // Stop once we reach a sibling or outer declaration.
            if ind <= header_indent && !trimmed.starts_with("//") && !trimmed.starts_with("/*") {
                break;
            }
            if detected_body_indent.is_none() && ind > header_indent {
                detected_body_indent = Some(leading_ws(line).to_owned());
            }

            if is_proc_prologue_line(trimmed) {
                if trimmed.starts_with("/*") && !trimmed.contains("*/") {
                    in_block_comment = true;
                }
                insert_line = scan + 1;
                scan += 1;
                continue;
            }
            break;
        }

        let body_indent = detected_body_indent.unwrap_or_else(|| format!("{header_ws}\t"));

        let make_edit = |stmt: &str| -> Value {
            if insert_line < lines.len() {
                json!({
                    "range": {
                        "start": { "line": insert_line as u32, "character": 0 },
                        "end": { "line": insert_line as u32, "character": 0 }
                    },
                    "newText": format!("{body_indent}{stmt}{eol}")
                })
            } else {
                let last = lines.len().saturating_sub(1);
                let end_col = utf16_len(lines[last]);
                json!({
                    "range": {
                        "start": { "line": last as u32, "character": end_col },
                        "end": { "line": last as u32, "character": end_col }
                    },
                    "newText": format!("{eol}{body_indent}{stmt}")
                })
            }
        };

        out.push(json!({
            "title": "Insert '. = ..()' parent call",
            "kind": "quickfix",
            "isPreferred": true,
            "diagnostics": [diag],
            "edit": {
                "changes": {
                    uri: [make_edit(". = ..()")]
                }
            }
        }));
        out.push(json!({
            "title": "Insert '..()' parent call",
            "kind": "quickfix",
            "isPreferred": false,
            "diagnostics": [diag],
            "edit": {
                "changes": {
                    uri: [make_edit("..()")]
                }
            }
        }));
    }

    // -----------------------------------------------------------------------
    // Action 2: `should-not-sleep`
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn push_should_not_sleep_fixes(
        &self,
        path: &Path,
        uri: &str,
        text: &str,
        lines: &[&str],
        diag_line0: usize,
        eol: &str,
        diag: &Value,
        out: &mut Vec<Value>,
    ) {
        let Some(&line) = lines.get(diag_line0) else {
            return;
        };
        let indent = leading_ws(line);
        let stmt = line[indent.len()..].trim_end();
        if stmt.is_empty() {
            return;
        }
        // Do not wrap a proc header line itself (fallback location if sleep loc was builtin),
        // or standalone `/proc/...(...)` only if it's a proc header at col 0.
        if indent.is_empty() && stmt.starts_with('/') && stmt.contains('(') && !stmt.contains('=') {
            return;
        }

        let line_end_col = utf16_len(line);
        let has_invoke_async = self.macros.contains_key("INVOKE_ASYNC");

        // If `INVOKE_ASYNC` macro exists and the line is a direct standalone user proc call, offer it too.
        let mut invoke_action: Option<Value> = None;
        if has_invoke_async {
            if let Some((recv, callee, args_str, trailing_comment)) = parse_simple_call_stmt(stmt)
            {
                // Built-in keywords/special forms like `sleep()`, `input()`, `alert()`, `winget()`, `shell()`
                // cannot be passed to `INVOKE_ASYNC` as a proc ref.
                let is_builtin_blocking = matches!(
                    callee,
                    "sleep" | "input" | "alert" | "winget" | "shell" | "Export"
                );
                if !is_builtin_blocking {
                    let (current_type, _) =
                        self.enclosing_type_at(path, diag_line0 as u32 + 1, text);
                    let is_explicit_global = recv == Some("/proc");
                    let on_self = recv == Some("src")
                        || (recv.is_none()
                            && !current_type.is_empty()
                            && self
                                .tree
                                .find(&current_type)
                                .is_some_and(|ty| ty.get_proc(callee).is_some()));
                    let is_global_only = is_explicit_global
                        || (recv.is_none()
                            && !on_self
                            && self.tree.root().get_proc(callee).is_some());

                    let (target_arg, proc_ref) = if is_global_only {
                        let global_target = if self.macros.contains_key("GLOBAL_PROC") {
                            "GLOBAL_PROC"
                        } else {
                            "null"
                        };
                        let pref = if self.macros.contains_key("GLOBAL_PROC_REF") {
                            format!("GLOBAL_PROC_REF({callee})")
                        } else {
                            format!("/proc/{callee}")
                        };
                        (global_target, pref)
                    } else if let Some(other_recv) = recv.filter(|&r| r != "src") {
                        let pref = format!(".proc/{callee}");
                        (other_recv, pref)
                    } else {
                        let pref = if self.macros.contains_key("PROC_REF") {
                            format!("PROC_REF({callee})")
                        } else {
                            format!(".proc/{callee}")
                        };
                        ("src", pref)
                    };

                    let call_expr = if args_str.is_empty() {
                        format!("INVOKE_ASYNC({target_arg}, {proc_ref})")
                    } else {
                        format!("INVOKE_ASYNC({target_arg}, {proc_ref}, {args_str})")
                    };
                    let replacement = format!("{indent}{call_expr}{trailing_comment}");
                    invoke_action = Some(json!({
                        "title": format!("Wrap call with INVOKE_ASYNC({target_arg}, ...)"),
                        "kind": "quickfix",
                        "isPreferred": true,
                        "diagnostics": [diag],
                        "edit": {
                            "changes": {
                                uri: [{
                                    "range": {
                                        "start": { "line": diag_line0 as u32, "character": 0 },
                                        "end": { "line": diag_line0 as u32, "character": line_end_col }
                                    },
                                    "newText": replacement
                                }]
                            }
                        }
                    }));
                }
            }
        }

        // Check if wrapping in `spawn(0)` would break a `var/x = ...` declaration referenced later in the proc.
        let unsafe_var_decl = extract_declared_local_var(stmt).is_some_and(|var_name| {
            local_var_used_after_line(lines, diag_line0, indent.len(), var_name)
        });

        if !unsafe_var_decl {
            // If this statement opens an indented child block (e.g. `if(do_after(...))`),
            // include and re-indent the entire child block so control flow stays intact!
            let block_end = find_indented_block_end(lines, diag_line0, indent);
            let mut spawn_replacement = format!("{indent}spawn(0){eol}{indent}\t{stmt}");
            for &child in &lines[diag_line0 + 1..=block_end] {
                spawn_replacement.push_str(eol);
                if child.trim().is_empty() {
                    spawn_replacement.push_str(child);
                } else {
                    spawn_replacement.push('\t');
                    spawn_replacement.push_str(child);
                }
            }
            let end_col = utf16_len(lines[block_end]);
            out.push(json!({
                "title": "Wrap blocking call in spawn(0)",
                "kind": "quickfix",
                "isPreferred": invoke_action.is_none(),
                "diagnostics": [diag],
                "edit": {
                    "changes": {
                        uri: [{
                            "range": {
                                "start": { "line": diag_line0 as u32, "character": 0 },
                                "end": { "line": block_end as u32, "character": end_col }
                            },
                            "newText": spawn_replacement
                        }]
                    }
                }
            }));
        }

        if let Some(action) = invoke_action {
            out.push(action);
        }
    }

    // -----------------------------------------------------------------------
    // Action 3: `unknown-icon-state` (`dmrun-dmi`)
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn push_unknown_icon_state_fixes(
        &self,
        path: &Path,
        uri: &str,
        text: &str,
        lines: &[&str],
        diag_line0: usize,
        diag_col0: usize,
        message: &str,
        diag: &Value,
        out: &mut Vec<Value>,
    ) {
        let Some(&line) = lines.get(diag_line0) else {
            return;
        };

        // Extract bad state name from diagnostic message (`icon_state "foo" ...`) or line literal.
        let bad_state = extract_quoted_segment(message, '"')
            .or_else(|| extract_icon_state_literal_from_line(line))
            .unwrap_or_default();
        if bad_state.is_empty() {
            return;
        }

        // Resolve DMI file via enclosing type first, then fallback to `'rel.dmi'` in message.
        let (current_type, _) = self.enclosing_type_at(path, diag_line0 as u32 + 1, text);
        let dmi_path = (!current_type.is_empty())
            .then(|| self.tree.find(&current_type))
            .flatten()
            .and_then(|ty| self.resolve_type_icon_info(ty))
            .map(|(p, _)| p)
            .or_else(|| {
                let rel = extract_quoted_segment(message, '\'')?;
                let file_dir = path.parent().unwrap_or(&self.env_dir);
                self.resolve_asset_path(file_dir, &rel)
            });

        let Some(dmi_path) = dmi_path else {
            return;
        };

        let rel_label = dmi_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("icon.dmi");
        let Ok(meta) = dmrun_atelier::inspect_dmi(&dmi_path, rel_label) else {
            return;
        };

        // Find the `"bad_state"` literal span on `line`.
        let needle = format!("\"{bad_state}\"");
        let Some((lit_start_byte, lit_end_byte)) =
            find_literal_span_near(line, &needle, char_col_to_byte(line, diag_col0))
        else {
            return;
        };
        let start_col = byte_to_utf16_col(line, lit_start_byte);
        let end_col = byte_to_utf16_col(line, lit_end_byte);

        // Rank unique non-empty DMI states by Levenshtein distance / prefix match.
        let max_dist = (bad_state.len() / 2).max(3);
        let bad_lc = bad_state.to_ascii_lowercase();
        let mut seen = HashSet::new();
        let mut ranked: Vec<(usize, bool, usize, String)> = Vec::new();

        for st in &meta.states {
            if st.name.is_empty() || st.name == bad_state || !seen.insert(st.name.clone()) {
                continue;
            }
            let dist = levenshtein(&bad_state, &st.name);
            let cand_lc = st.name.to_ascii_lowercase();
            let is_prefix = cand_lc.starts_with(&bad_lc) || bad_lc.starts_with(&cand_lc);
            if dist <= max_dist || is_prefix {
                ranked.push((dist, !is_prefix, st.name.len(), st.name.clone()));
            }
        }
        ranked.sort();
        ranked.truncate(3);

        for (idx, (_, _, _, good_state)) in ranked.into_iter().enumerate() {
            out.push(json!({
                "title": format!("Replace icon_state \"{bad_state}\" with \"{good_state}\""),
                "kind": "quickfix",
                "isPreferred": idx == 0,
                "diagnostics": [diag],
                "edit": {
                    "changes": {
                        uri: [{
                            "range": {
                                "start": { "line": diag_line0 as u32, "character": start_col },
                                "end": { "line": diag_line0 as u32, "character": end_col }
                            },
                            "newText": format!("\"{good_state}\"")
                        }]
                    }
                }
            }));
        }
    }

    // -----------------------------------------------------------------------
    // Action 4: Typo Fix for `undefined-var` / `undefined-method` / `undefined-proc` / `undefined-ident`
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn push_undefined_symbol_typo_fixes(
        &self,
        path: &Path,
        uri: &str,
        text: &str,
        lines: &[&str],
        diag_line0: usize,
        diag_col0: usize,
        code: &str,
        message: &str,
        diag: &Value,
        out: &mut Vec<Value>,
    ) {
        let Some(&line) = lines.get(diag_line0) else {
            return;
        };

        let Some(raw_bad) = extract_quoted_segment(message, '\'') else {
            return;
        };
        let bad_name = raw_bad.trim_end_matches("()");
        if bad_name.is_empty() {
            return;
        }

        // Extract explicit target type from `" on type '/foo/bar'"` if present.
        let explicit_type = extract_type_from_message(message);
        let (enclosing_type, enclosing_proc) =
            self.enclosing_type_at(path, diag_line0 as u32 + 1, text);

        let target_ty = explicit_type
            .as_deref()
            .and_then(|tp| self.tree.find(tp))
            .or_else(|| {
                (!enclosing_type.is_empty())
                    .then(|| self.tree.find(&enclosing_type))
                    .flatten()
            });

        let mut candidates: HashSet<String> = HashSet::new();
        let is_global_msg = message.contains("global ");

        match code {
            "undefined-var" => {
                if explicit_type.is_some() {
                    if let Some(ty) = target_ty {
                        collect_type_vars(ty, &mut candidates);
                    }
                } else if is_global_msg {
                    collect_root_vars(self.tree.root(), &mut candidates);
                } else {
                    if let Some(ty) = target_ty {
                        collect_type_vars(ty, &mut candidates);
                    }
                    collect_root_vars(self.tree.root(), &mut candidates);
                    if let Some(pr) = enclosing_proc {
                        collect_proc_locals(pr, &mut candidates);
                    }
                }
            }
            "undefined-method" => {
                if let Some(ty) = target_ty {
                    collect_type_procs(ty, &mut candidates);
                }
            }
            "undefined-proc" => {
                if !is_global_msg {
                    if let Some(ty) = target_ty {
                        collect_type_procs(ty, &mut candidates);
                    }
                }
                collect_root_procs(self.tree.root(), &mut candidates);
            }
            "undefined-ident" => {
                if let Some(pr) = enclosing_proc {
                    collect_proc_locals(pr, &mut candidates);
                }
                if let Some(ty) = target_ty {
                    collect_type_vars(ty, &mut candidates);
                }
                collect_root_vars(self.tree.root(), &mut candidates);
            }
            "undefined-type" => {
                let norm_bad = if bad_name.starts_with('/') {
                    bad_name.to_owned()
                } else {
                    format!("/{bad_name}")
                };
                let (parent_prefix, bad_leaf) = match norm_bad.rsplit_once('/') {
                    Some((p, l)) => (p, l),
                    None => ("", norm_bad.as_str()),
                };
                let bad_leaf_lc = bad_leaf.to_ascii_lowercase();
                let mut ranked: Vec<(usize, usize, usize, String)> = Vec::new();
                if let Some(parent_ty) = if parent_prefix.is_empty() {
                    Some(self.tree.root())
                } else {
                    self.tree.find(parent_prefix)
                } {
                    for child in parent_ty.children() {
                        let leaf = child.name();
                        let dist = levenshtein(bad_leaf, leaf);
                        if dist <= 3 {
                            let ci = levenshtein(&bad_leaf_lc, &leaf.to_ascii_lowercase());
                            ranked.push((dist, ci, child.path.len(), child.path.clone()));
                        }
                    }
                }
                if ranked.is_empty() && !parent_prefix.is_empty() {
                    for ty in self.tree.iter_types() {
                        if ty.is_root() || !ty.path.starts_with(parent_prefix) {
                            continue;
                        }
                        let dist = levenshtein(&norm_bad, &ty.path);
                        if dist <= 3 {
                            let ci = levenshtein(&norm_bad.to_ascii_lowercase(), &ty.path.to_ascii_lowercase());
                            ranked.push((dist, ci, ty.path.len(), ty.path.clone()));
                        }
                    }
                }
                ranked.sort();
                ranked.truncate(3);

                let diag_byte = char_col_to_byte(line, diag_col0);
                let Some((s_byte, e_byte)) = find_literal_span_near(line, bad_name, diag_byte)
                else {
                    return;
                };
                let start_col = byte_to_utf16_col(line, s_byte);
                let end_col = byte_to_utf16_col(line, e_byte);
                for (idx, (dist, _, _, cand)) in ranked.into_iter().enumerate() {
                    let replacement = if bad_name.starts_with('/') {
                        cand.clone()
                    } else {
                        cand.trim_start_matches('/').to_owned()
                    };
                    out.push(json!({
                        "title": format!("Replace '{bad_name}' with '{cand}'"),
                        "kind": "quickfix",
                        "isPreferred": idx == 0 && dist <= 2,
                        "diagnostics": [diag],
                        "edit": {
                            "changes": {
                                uri: [{
                                    "range": {
                                        "start": { "line": diag_line0 as u32, "character": start_col },
                                        "end": { "line": diag_line0 as u32, "character": end_col }
                                    },
                                    "newText": replacement
                                }]
                            }
                        }
                    }));
                }
                return;
            }
            _ => return,
        }

        // Find the exact identifier occurrence on `line` (outside strings and comments).
        let diag_byte = char_col_to_byte(line, diag_col0);
        let prefer_call = matches!(code, "undefined-method" | "undefined-proc");
        let Some(ident_start_byte) = find_ident_span_near(line, bad_name, diag_byte, prefer_call)
        else {
            return;
        };
        let start_col = byte_to_utf16_col(line, ident_start_byte);
        let end_col = byte_to_utf16_col(line, ident_start_byte + bad_name.len());

        let bad_lc = bad_name.to_ascii_lowercase();
        let mut ranked: Vec<(usize, usize, usize, String)> = Vec::new();
        for cand in candidates {
            if cand.is_empty() || cand == bad_name {
                continue;
            }
            let dist = levenshtein(bad_name, &cand);
            if dist <= 3 {
                let ci_dist = levenshtein(&bad_lc, &cand.to_ascii_lowercase());
                ranked.push((dist, ci_dist, cand.len(), cand));
            }
        }
        ranked.sort();
        ranked.truncate(3);

        for (idx, (dist, _, _, cand)) in ranked.into_iter().enumerate() {
            out.push(json!({
                "title": format!("Replace '{bad_name}' with '{cand}'"),
                "kind": "quickfix",
                "isPreferred": idx == 0 && dist <= 2,
                "diagnostics": [diag],
                "edit": {
                    "changes": {
                        uri: [{
                            "range": {
                                "start": { "line": diag_line0 as u32, "character": start_col },
                                "end": { "line": diag_line0 as u32, "character": end_col }
                            },
                            "newText": cand
                        }]
                    }
                }
            }));
        }
    }

    // -----------------------------------------------------------------------
    // Action 5: `refactor.extract` — Extract Selection to Local Variable
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn push_extract_local_refactor(
        &self,
        path: &Path,
        uri: &str,
        lines: &[&str],
        range: &Value,
        eol: &str,
        overlays: &HashMap<PathBuf, String>,
        out: &mut Vec<Value>,
    ) {
        let Some(start_line) = range.pointer("/start/line").and_then(Value::as_u64) else {
            return;
        };
        let Some(start_char) = range.pointer("/start/character").and_then(Value::as_u64) else {
            return;
        };
        let Some(end_line) = range.pointer("/end/line").and_then(Value::as_u64) else {
            return;
        };
        let Some(end_char) = range.pointer("/end/character").and_then(Value::as_u64) else {
            return;
        };

        // Must be a non-empty single-line selection.
        if start_line != end_line || start_char >= end_char {
            return;
        }
        let line_idx = start_line as usize;
        let Some(&line) = lines.get(line_idx) else {
            return;
        };

        let raw_start = char_col_to_byte(line, start_char as usize);
        let raw_end = char_col_to_byte(line, end_char as usize);
        if raw_start >= raw_end || raw_end > line.len() {
            return;
        }

        // Trim leading/trailing whitespace within the selected slice so we replace only the expression.
        let raw_slice = &line[raw_start..raw_end];
        let lead_trim = raw_slice.len() - raw_slice.trim_start().len();
        let trail_trim = raw_slice.len() - raw_slice.trim_end().len();
        let expr_start = raw_start + lead_trim;
        let expr_end = raw_end.saturating_sub(trail_trim);
        if expr_start >= expr_end {
            return;
        }
        let selected = &line[expr_start..expr_end];

        // Must be strictly inside a proc body (not on the proc header, not at type/global scope).
        let in_proc_body = self
            .proc_at(path, start_line as u32 + 1)
            .is_some_and(|pr| start_line as u32 + 1 > pr.start_line)
            || (overlays.contains_key(&normalize_path(path))
                && line_is_inside_proc_body_heuristic(lines, line_idx));
        if !in_proc_body {
            return;
        }

        // Reject declarations, comments, multi-statement spans, control-flow statements, or unbalanced delims.
        if !is_extractable_expression(selected) {
            return;
        }

        // Context safety guards: never allow extracting a standalone whole statement (e.g. `sleep(10)`),
        // a proc callee name before `(` (e.g. `src.foo()`), a member access RHS after `.` / `:` / `?.`,
        // a type path inside `var/<type>/<name>`, or an assignment LHS before `=`.
        let before = &line[..expr_start];
        let after = &line[expr_end..];
        let before_trimmed = before.trim_end();
        let after_trimmed = after.trim_start();
        if before_trimmed.is_empty() && (after_trimmed.is_empty() || after_trimmed.starts_with("//"))
        {
            return;
        }
        if before_trimmed.ends_with('.')
            || before_trimmed.ends_with(':')
            || before.ends_with("var")
            || before_trimmed.ends_with("var/")
        {
            return;
        }
        if after_trimmed.starts_with('(')
            || after_trimmed.starts_with('/')
            || (after_trimmed.starts_with('=') && !after_trimmed.starts_with("=="))
        {
            return;
        }

        let var_name = choose_fresh_extracted_name(lines, line_idx);
        let indent = leading_ws(line);
        let replace_start_col = byte_to_utf16_col(line, expr_start);
        let replace_end_col = byte_to_utf16_col(line, expr_end);

        let edits = if replace_start_col == 0 {
            vec![json!({
                "range": {
                    "start": { "line": start_line as u32, "character": 0 },
                    "end": { "line": start_line as u32, "character": replace_end_col }
                },
                "newText": format!("{indent}var/{var_name} = {selected}{eol}{var_name}")
            })]
        } else {
            vec![
                json!({
                    "range": {
                        "start": { "line": start_line as u32, "character": 0 },
                        "end": { "line": start_line as u32, "character": 0 }
                    },
                    "newText": format!("{indent}var/{var_name} = {selected}{eol}")
                }),
                json!({
                    "range": {
                        "start": { "line": start_line as u32, "character": replace_start_col },
                        "end": { "line": start_line as u32, "character": replace_end_col }
                    },
                    "newText": var_name
                }),
            ]
        };

        out.push(json!({
            "title": "Extract expression to local variable 'extracted'",
            "kind": "refactor.extract",
            "edit": {
                "changes": {
                    uri: edits
                }
            }
        }));
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn byte_to_utf16_col(line: &str, byte_idx: usize) -> u32 {
    line[..byte_idx.min(line.len())]
        .chars()
        .map(|c| c.len_utf16() as u32)
        .sum()
}

fn utf16_len(line: &str) -> u32 {
    line.chars().map(|c| c.len_utf16() as u32).sum()
}

fn leading_ws(line: &str) -> &str {
    let idx = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &line[..idx]
}

fn visual_indent(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b'\t' => cols = (cols / 4 + 1) * 4,
            b' ' => cols += 1,
            _ => break,
        }
    }
    cols
}

fn paren_delta(line: &str) -> i32 {
    let mut state = CodeScanState::default();
    let mut delta = 0i32;
    for (s, e) in scan_code_spans_stateful(line, &mut state) {
        for b in line[s..e].bytes() {
            match b {
                b'(' => delta += 1,
                b')' => delta -= 1,
                _ => {}
            }
        }
    }
    delta
}

fn is_proc_prologue_line(trimmed: &str) -> bool {
    if trimmed.starts_with("//") || trimmed.starts_with("/*") {
        return true;
    }
    if trimmed.starts_with("set ") || trimmed.starts_with("set\t") {
        return true;
    }
    if trimmed == "SIGNAL_HANDLER"
        || trimmed
            .strip_prefix("SIGNAL_HANDLER")
            .is_some_and(|r| r.starts_with(|c: char| !c.is_ascii_alphanumeric() && c != '_'))
    {
        return true;
    }
    if trimmed.starts_with("SHOULD_") {
        return true;
    }
    false
}

/// Parse a simple call statement like `do_work(a, b) // note` or `src.do_work()` into
/// `(optional_receiver, callee_name, trimmed_args, trailing_comment)`.
fn parse_simple_call_stmt(stmt: &str) -> Option<(Option<&str>, &str, &str, &str)> {
    // Split off trailing `//` comment outside strings.
    let mut state = CodeScanState::default();
    let spans = scan_code_spans_stateful(stmt, &mut state);
    let code_end = spans.last().map(|(_, e)| *e).unwrap_or(stmt.len());
    // Check if there is a `//` comment after code.
    let (code_part, trailing_comment) = if code_end < stmt.len()
        && stmt[code_end..].trim_start().starts_with("//")
    {
        let ws_start = stmt[..code_end].trim_end().len();
        (&stmt[..ws_start], &stmt[ws_start..])
    } else {
        (stmt.trim_end(), "")
    };

    let code = code_part.trim();
    if !code.ends_with(')') {
        return None;
    }
    let open_idx = code.find('(')?;
    // Verify the `(` matches the final `)` (not `foo() + bar()`).
    let mut depth = 0i32;
    let mut in_str = false;
    let bytes = code.as_bytes();
    let mut idx = open_idx;
    while idx < bytes.len() {
        let b = bytes[idx];
        if in_str {
            if b == b'\\' {
                idx = advance_escaped(bytes, idx);
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            idx += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            idx += 1;
            continue;
        }
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 && idx + 1 < bytes.len() {
                return None;
            }
        }
        idx += 1;
    }
    if depth != 0 {
        return None;
    }

    let head = code[..open_idx].trim();
    let args = code[open_idx + 1..code.len() - 1].trim();
    if head.is_empty() {
        return None;
    }

    if let Some(after_global) = head.strip_prefix("/proc/") {
        if is_valid_ident(after_global) && !is_dm_control_keyword(after_global) {
            return Some((Some("/proc"), after_global, args, trailing_comment));
        }
        return None;
    }

    if let Some((recv, member)) = head.rsplit_once('.') {
        let recv = recv.trim_end_matches('?').trim();
        let member = member.trim();
        if !recv.is_empty()
            && !recv.contains(' ')
            && is_valid_ident(member)
            && !is_dm_control_keyword(member)
        {
            return Some((Some(recv), member, args, trailing_comment));
        }
        return None;
    }

    if is_valid_ident(head) && !is_dm_control_keyword(head) {
        return Some((None, head, args, trailing_comment));
    }
    None
}

fn is_dm_control_keyword(s: &str) -> bool {
    matches!(
        s,
        "if" | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "return"
            | "spawn"
            | "del"
            | "throw"
            | "try"
            | "catch"
            | "var"
            | "set"
            | "new"
            | "list"
            | "alist"
    )
}

fn extract_declared_local_var(stmt: &str) -> Option<&str> {
    let rest = stmt.strip_prefix("var/")?;
    let lhs = rest.split('=').next()?.trim();
    let name = lhs.rsplit('/').next()?.trim();
    is_valid_ident(name).then_some(name)
}

fn local_var_used_after_line(
    lines: &[&str],
    decl_line0: usize,
    base_indent_len: usize,
    var_name: &str,
) -> bool {
    for &l in lines.iter().skip(decl_line0 + 1) {
        let trimmed = l.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        let ws_len = leading_ws(l).len();
        if ws_len < base_indent_len {
            break;
        }
        if contains_ident_word(l, var_name) {
            return true;
        }
    }
    false
}

fn contains_ident_word(haystack: &str, ident: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut search = 0usize;
    while let Some(rel) = haystack[search..].find(ident) {
        let s = search + rel;
        let e = s + ident.len();
        let left_ok = s == 0 || !is_ident_byte(bytes[s - 1]);
        let right_ok = e == bytes.len() || !is_ident_byte(bytes[e]);
        if left_ok && right_ok {
            return true;
        }
        search = s + 1;
    }
    false
}

fn find_indented_block_end(lines: &[&str], start_line0: usize, base_indent: &str) -> usize {
    let base_len = base_indent.len();
    let mut end = start_line0;
    let mut idx = start_line0 + 1;
    while idx < lines.len() {
        let l = lines[idx];
        if l.trim().is_empty() {
            idx += 1;
            continue;
        }
        let ws = leading_ws(l);
        if ws.len() > base_len && ws.starts_with(base_indent) {
            end = idx;
            idx += 1;
        } else {
            break;
        }
    }
    end
}

fn choose_fresh_extracted_name(lines: &[&str], line_idx: usize) -> String {
    // Find enclosing proc header upwards and proc end downwards to scan used identifiers.
    let mut start = line_idx;
    while start > 0 {
        let l = lines[start];
        if !l.is_empty() && !l.starts_with([' ', '\t']) && !l.trim_start().starts_with("//") {
            break;
        }
        start -= 1;
    }
    let mut end = line_idx + 1;
    while end < lines.len() {
        let l = lines[end];
        if !l.is_empty()
            && !l.starts_with([' ', '\t'])
            && !l.trim_start().starts_with("//")
            && !l.trim_start().starts_with('#')
        {
            break;
        }
        end += 1;
    }
    let scope_lines = &lines[start..end];
    if !scope_lines
        .iter()
        .any(|l| contains_ident_word(l, "extracted"))
    {
        return "extracted".to_owned();
    }
    for n in 2..=99 {
        let cand = format!("extracted_{n}");
        if !scope_lines.iter().any(|l| contains_ident_word(l, &cand)) {
            return cand;
        }
    }
    "extracted_val".to_owned()
}

fn scan_define_multiline_openers(
    line: &str,
    line0: u32,
    block_comment_stack: &mut Vec<(u32, u32)>,
    multiline_string: &mut Option<(u32, u32, Option<Vec<u8>>)>,
) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            block_comment_stack.push((line0, byte_to_utf16_col(line, i)));
            i += 2;
            while i < len && !block_comment_stack.is_empty() {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    block_comment_stack.push((line0, byte_to_utf16_col(line, i)));
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    block_comment_stack.pop();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b == b'@' && i + 1 < len {
            let open_col0 = byte_to_utf16_col(line, i);
            if i + 2 < len && bytes[i + 1] == b'{' && bytes[i + 2] == b'"' {
                i += 3;
                if let Some(pos) = find_bytes(&bytes[i..], b"\"}") {
                    i += pos + 2;
                } else {
                    *multiline_string = Some((line0, open_col0, Some(b"\"}".to_vec())));
                    return;
                }
                continue;
            }
            if bytes[i + 1] == b'(' {
                if let Some(close_rel) = bytes[i + 2..].iter().position(|&c| c == b')') {
                    let term = bytes[i + 2..i + 2 + close_rel].to_vec();
                    i = i + 2 + close_rel + 1;
                    if !term.is_empty() {
                        if let Some(pos) = find_bytes(&bytes[i..], &term) {
                            i += pos + term.len();
                        } else {
                            *multiline_string = Some((line0, open_col0, Some(term)));
                            return;
                        }
                    }
                    continue;
                }
            }
            i += 1;
            continue;
        }
        if i + 1 < len && b == b'{' && bytes[i + 1] == b'"' {
            let open_col0 = byte_to_utf16_col(line, i);
            i += 2;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\\' {
                    i = advance_escaped(bytes, i);
                    continue;
                }
                if i + 1 < len && bytes[i] == b'"' && bytes[i + 1] == b'}' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                *multiline_string = Some((line0, open_col0, None));
                return;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = advance_escaped(bytes, i);
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
}

fn is_valid_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes.iter().all(|&b| is_ident_byte(b))
}

fn extract_quoted_segment(s: &str, quote: char) -> Option<String> {
    let start = s.find(quote)?;
    let rest = &s[start + quote.len_utf8()..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_owned())
}

fn extract_type_from_message(msg: &str) -> Option<String> {
    let marker = " on type '";
    let start = msg.find(marker)? + marker.len();
    let rest = &msg[start..];
    let end = rest.find('\'')?;
    let tp = &rest[..end];
    if tp.starts_with('/') {
        Some(tp.to_owned())
    } else {
        None
    }
}

fn extract_icon_state_literal_from_line(line: &str) -> Option<String> {
    let pos = line.find("icon_state")?;
    extract_quoted_segment(&line[pos..], '"')
}

fn find_literal_span_near(line: &str, literal: &str, near_byte: usize) -> Option<(usize, usize)> {
    // Prefer literals appearing before any `//` line comment outside strings.
    let mut comment_start = line.len();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = advance_escaped(bytes, i);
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
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            comment_start = i;
            break;
        }
        i += 1;
    }

    let search_slice = &line[..comment_start];
    let mut best: Option<(usize, usize, usize)> = None;
    let mut search = 0usize;
    while let Some(rel) = search_slice[search..].find(literal) {
        let start = search + rel;
        let end = start + literal.len();
        let dist = start.abs_diff(near_byte);
        if best.is_none_or(|(d, _, _)| dist < d) {
            best = Some((dist, start, end));
        }
        search = start + 1;
    }
    best.map(|(_, s, e)| (s, e))
}

fn find_ident_span_near(
    line: &str,
    ident: &str,
    near_byte: usize,
    prefer_call: bool,
) -> Option<usize> {
    let mut state = CodeScanState::default();
    let spans = scan_code_spans_stateful(line, &mut state);
    let bytes = line.as_bytes();
    let mut best: Option<(bool, usize, usize)> = None;

    for (span_start, span_end) in spans {
        let slice = &line[span_start..span_end];
        let mut search = 0usize;
        while let Some(rel) = slice[search..].find(ident) {
            let abs = span_start + search + rel;
            let end = abs + ident.len();
            let before_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
            let after_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
            if before_ok && after_ok {
                let is_call = line[end..].trim_start().starts_with('(');
                let penalty = prefer_call && !is_call;
                let dist = abs.abs_diff(near_byte);
                if best.is_none_or(|(p, d, _)| (penalty, dist) < (p, d)) {
                    best = Some((penalty, dist, abs));
                }
            }
            search = search + rel + 1;
        }
    }
    best.map(|(_, _, pos)| pos)
}

fn collect_type_vars(ty: TypeRef<'_>, out: &mut HashSet<String>) {
    for anc in ty.iter_parent_types() {
        if anc.is_root() {
            break;
        }
        for name in anc.vars.keys() {
            out.insert(name.clone());
        }
    }
}

fn collect_type_procs(ty: TypeRef<'_>, out: &mut HashSet<String>) {
    for anc in ty.iter_parent_types() {
        if anc.is_root() {
            break;
        }
        for name in anc.procs.keys() {
            out.insert(name.clone());
        }
    }
}

fn collect_root_vars(root: TypeRef<'_>, out: &mut HashSet<String>) {
    for name in root.vars.keys() {
        out.insert(name.clone());
    }
}

fn collect_root_procs(root: TypeRef<'_>, out: &mut HashSet<String>) {
    for name in root.procs.keys() {
        out.insert(name.clone());
    }
}

fn collect_proc_locals(pr: &crate::workspace::ProcRange, out: &mut HashSet<String>) {
    for p in &pr.params {
        out.insert(p.clone());
    }
    for l in &pr.locals {
        out.insert(l.name.clone());
    }
}

fn line_is_inside_proc_body_heuristic(lines: &[&str], line_idx: usize) -> bool {
    let cur_indent = visual_indent(lines[line_idx]);
    if cur_indent == 0 {
        return false;
    }
    for i in (0..line_idx).rev() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        let ind = visual_indent(lines[i]);
        if ind < cur_indent {
            // If the enclosing lower-indent line is a proc header (`...(...)` without `=`), we're inside a proc.
            let code = trimmed.split("//").next().unwrap_or("").trim();
            if code.contains('(')
                && !code.starts_with("if")
                && !code.starts_with("for")
                && !code.starts_with("while")
                && !code.starts_with("switch")
                && !code.starts_with("spawn")
                && !code.starts_with("catch")
            {
                return !code.contains('=');
            }
            if ind == 0 {
                return false;
            }
        }
    }
    false
}

fn is_extractable_expression(selected: &str) -> bool {
    if selected.is_empty() || selected.contains('\n') || selected.contains('\r') {
        return false;
    }
    if selected.starts_with("//") || selected.starts_with("/*") || selected.starts_with('#') {
        return false;
    }
    if selected == "var"
        || selected.starts_with("var/")
        || selected.starts_with("var ")
        || selected.starts_with("var\t")
    {
        return false;
    }
    // Reject leading statement keywords.
    let first_word_len = selected
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    let first_word = &selected[..first_word_len];
    let after_word = selected.as_bytes().get(first_word_len).copied();
    let word_boundary = after_word.is_none_or(|b| !is_ident_byte(b) && b != b'/');
    if word_boundary
        && matches!(
            first_word,
            "if" | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "return"
                | "break"
                | "continue"
                | "goto"
                | "set"
                | "spawn"
                | "try"
                | "catch"
                | "del"
                | "throw"
        )
    {
        return false;
    }

    // Reject `;` statement separators and unbalanced delimiters outside strings/comments.
    let mut state = CodeScanState::default();
    let spans = scan_code_spans_stateful(selected, &mut state);
    if state.in_multiline_context() {
        return false;
    }
    let mut stack: Vec<u8> = Vec::new();
    for (s, e) in spans {
        for b in selected[s..e].bytes() {
            match b {
                b';' => return false,
                b'(' | b'[' | b'{' => stack.push(b),
                b')' | b']' | b'}' if stack.pop() != Some(matching_opener(b)) => {
                    return false;
                }
                _ => {}
            }
        }
    }
    stack.is_empty()
}

/// Standard Levenshtein edit distance (character-based, O(min(m, n)) memory).
fn levenshtein(a: &str, b: &str) -> usize {
    if a == b {
        return 0;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    if a_chars.is_empty() {
        return b_chars.len();
    }
    if b_chars.is_empty() {
        return a_chars.len();
    }
    let (short, long) = if a_chars.len() <= b_chars.len() {
        (&a_chars, &b_chars)
    } else {
        (&b_chars, &a_chars)
    };
    let mut prev: Vec<usize> = (0..=short.len()).collect();
    let mut curr = vec![0usize; short.len() + 1];

    for (i, &lc) in long.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &sc) in short.iter().enumerate() {
            let cost = usize::from(lc != sc);
            curr[j + 1] = (prev[j + 1] + 1)
                .min(curr[j] + 1)
                .min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[short.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use dmrun_atelier::{write_dmi_bytes, DmiStateDto};
    use std::fs;

    fn apply_workspace_edit(source: &str, action: &Value, uri: &str) -> String {
        let edits = action
            .pointer(&format!("/edit/changes/{}", escape_json_pointer(uri)))
            .and_then(Value::as_array)
            .expect("expected workspace edit array for uri");

        let mut line_starts = vec![0usize];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        let pos_to_byte = |line0: usize, utf16_col: usize| -> usize {
            let line_start = *line_starts.get(line0).unwrap_or(&source.len());
            let line_end = line_starts.get(line0 + 1).copied().unwrap_or(source.len());
            let slice = &source[line_start..line_end];
            let mut acc = 0usize;
            for (b_off, ch) in slice.char_indices() {
                if acc >= utf16_col {
                    return line_start + b_off;
                }
                acc += ch.len_utf16();
            }
            line_start + slice.len()
        };

        let mut spans: Vec<(usize, usize, String)> = edits
            .iter()
            .map(|e| {
                let sl = e.pointer("/range/start/line").unwrap().as_u64().unwrap() as usize;
                let sc = e.pointer("/range/start/character").unwrap().as_u64().unwrap() as usize;
                let el = e.pointer("/range/end/line").unwrap().as_u64().unwrap() as usize;
                let ec = e.pointer("/range/end/character").unwrap().as_u64().unwrap() as usize;
                let nt = e.get("newText").unwrap().as_str().unwrap().to_owned();
                (pos_to_byte(sl, sc), pos_to_byte(el, ec), nt)
            })
            .collect();
        spans.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

        let mut result = source.to_owned();
        for (s, e, nt) in spans {
            result.replace_range(s..e, &nt);
        }
        result
    }

    fn escape_json_pointer(s: &str) -> String {
        s.replace('~', "~0").replace('/', "~1")
    }

    fn make_test_dmi(path: &Path, state_names: &[&str]) {
        let w = 32u32;
        let h = 32u32;
        let states: Vec<DmiStateDto> = state_names
            .iter()
            .enumerate()
            .map(|(i, name)| DmiStateDto {
                name: (*name).to_owned(),
                dirs: 1,
                frames: 1,
                delays: vec![1.0],
                rewind: false,
                loop_count: 0,
                movement: false,
                hotspot: None,
                first_slot: i as u32,
            })
            .collect();
        let cols = (states.len() as f64).sqrt().ceil().max(1.0) as u32;
        let rows = (states.len() as u32).div_ceil(cols).max(1);
        let sheet_w = cols * w;
        let sheet_h = rows * h;
        let rgba = vec![0u8; (sheet_w * sheet_h * 4) as usize];
        let bytes = write_dmi_bytes(w, h, &states, &rgba, sheet_w, sheet_h).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn quick_overlay_diagnostics_catches_all_syntax_errors_with_zero_false_positives() {
        // Clean complex SS13 snippet must produce 0 diagnostics.
        let clean = concat!(
            "#define WEIRD_MACRO(x) if(x {\n",
            "#define CONT_MACRO \\\n",
            "    unclosed_paren(\n",
            "#warn Don't panic (unclosed\n",
            "#ifdef CBT\n",
            "var/list/L = list(\n",
            "    1,\n",
            "#else\n",
            "var/list/L = list(\n",
            "    2,\n",
            "#endif\n",
            ")\n",
            "/datum/test\n",
            "\tvar/s = \"hello [foo(1, 2)] \\\"world\\\"\"\n",
            "\tvar/r = @\"regex\\(\"\n",
            "\tvar/m = {\"\n",
            "unclosed ( inside multiline [bar(\"hi\")]\n",
            "\"}\n",
            "\tvar/c = \"line1 \\\n",
            "line2\"\n",
            "/* outer /* nested */ still comment ( */\n",
            "#if 0\n",
            "broken( code \"ignored\n",
            "#endif\n",
        );
        let clean_diags = quick_overlay_diagnostics(clean);
        assert!(
            clean_diags.is_empty(),
            "expected 0 diagnostics on valid SS13 code, got: {clean_diags:#?}"
        );

        // Broken snippet with unclosed string, mismatched delim, unmatched #endif, unclosed comment.
        let broken_str = "/proc/f()\n\tvar/x = \"unclosed\n";
        let d_str = quick_overlay_diagnostics(broken_str);
        assert!(
            d_str.iter().any(|d| d.get("code") == Some(&json!("unclosed-string"))),
            "expected unclosed-string, got: {d_str:#?}"
        );

        let broken_multi = "/proc/f()\n\tvar/x = {\"\nstill open\n";
        let d_multi = quick_overlay_diagnostics(broken_multi);
        assert!(
            d_multi.iter().any(|d| d.get("code") == Some(&json!("unclosed-string"))),
            "expected unclosed multiline string, got: {d_multi:#?}"
        );

        let broken_comment = "/proc/f()\n\t/* nested /* inner */\n\treturn 1\n";
        let d_comm = quick_overlay_diagnostics(broken_comment);
        assert!(
            d_comm.iter().any(|d| d.get("code") == Some(&json!("unclosed-comment"))),
            "expected unclosed-comment, got: {d_comm:#?}"
        );

        let broken_delim = "/proc/f()\n\tfoo(1, bar[2))\n";
        let d_delim = quick_overlay_diagnostics(broken_delim);
        assert!(
            d_delim.iter().any(|d| d.get("code") == Some(&json!("mismatched-delimiter"))),
            "expected mismatched-delimiter, got: {d_delim:#?}"
        );

        let broken_pp = "#ifdef FOO\nvar/a = 1\n";
        let d_pp = quick_overlay_diagnostics(broken_pp);
        assert!(
            d_pp.iter().any(|d| d.get("code") == Some(&json!("unclosed-if"))),
            "expected unclosed-if, got: {d_pp:#?}"
        );

        let extra_endif = "var/a = 1\n#endif\n";
        let d_endif = quick_overlay_diagnostics(extra_endif);
        assert!(
            d_endif.iter().any(|d| d.get("code") == Some(&json!("unmatched-endif"))),
            "expected unmatched-endif, got: {d_endif:#?}"
        );
    }

    #[test]
    fn code_action_missing_parent_call_skips_prologue_and_preserves_indent() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("test.dme");
        let src = concat!(
            "#define SHOULD_CALL_PARENT(X) set SpacemanDMM_should_call_parent = X\n",
            "/datum/base/proc/act()\n",
            "\tSHOULD_CALL_PARENT(TRUE)\n",
            "/datum/sub\n",
            "\tparent_type = /datum/base\n",
            "/datum/sub/act()\n",
            "\t// Leading comment\n",
            "\tset category = null\n",
            "\tSHOULD_CALL_PARENT(TRUE)\n",
            "\tvar/x = 1\n",
            "\treturn x\n",
        );
        fs::write(&dme, src).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let diag_map = idx.semantic_diagnostics_lsp_map();
        let file_diags = diag_map.get(&normalize_path(&dme)).unwrap();
        let parent_diags: Vec<Value> = file_diags
            .iter()
            .filter(|d| d.get("code") == Some(&json!("missing-parent-call")))
            .cloned()
            .collect();
        assert_eq!(parent_diags.len(), 1);

        let range = json!({
            "start": { "line": 5, "character": 0 },
            "end": { "line": 5, "character": 0 }
        });
        let actions = idx.code_actions(&dme, &range, &parent_diags, &HashMap::new());
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["title"], "Insert '. = ..()' parent call");
        assert_eq!(actions[0]["isPreferred"], true);
        assert_eq!(actions[1]["title"], "Insert '..()' parent call");

        let uri = path_to_uri(&dme).unwrap();
        let patched = apply_workspace_edit(src, &actions[0], &uri);
        assert!(
            patched.contains("\tSHOULD_CALL_PARENT(TRUE)\n\t. = ..()\n\tvar/x = 1\n"),
            "unexpected patched text:\n{patched}"
        );
    }

    #[test]
    fn code_action_should_not_sleep_offers_spawn_and_invoke_async() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("sleep.dme");
        let src = concat!(
            "#define SIGNAL_HANDLER set SpacemanDMM_should_not_sleep = TRUE\n",
            "#define PROC_REF(X) (.proc/##X)\n",
            "#define INVOKE_ASYNC(Datum, ProcPath, Arguments...) spawn(0) call(Datum, ProcPath)(Arguments)\n",
            "/datum/worker/proc/do_slow(val)\n",
            "\tsleep(val)\n",
            "/datum/worker/proc/on_sig()\n",
            "\tSIGNAL_HANDLER\n",
            "\tdo_slow(5)\n",
            "/datum/worker/proc/on_sig_direct()\n",
            "\tSIGNAL_HANDLER\n",
            "\tsleep(2)\n",
        );
        fs::write(&dme, src).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let diag_map = idx.semantic_diagnostics_lsp_map();
        let file_diags = diag_map.get(&normalize_path(&dme)).unwrap();
        let uri = path_to_uri(&dme).unwrap();

        // 1. Indirect call `do_slow(5)` -> offers BOTH `spawn(0)` AND `INVOKE_ASYNC(src, ...)`.
        let indirect_diag: Vec<Value> = file_diags
            .iter()
            .filter(|d| {
                d.get("code") == Some(&json!("should-not-sleep"))
                    && d.pointer("/range/start/line") == Some(&json!(7))
            })
            .cloned()
            .collect();
        assert_eq!(indirect_diag.len(), 1);
        let actions = idx.code_actions(
            &dme,
            &json!({ "start": { "line": 7, "character": 0 }, "end": { "line": 7, "character": 0 } }),
            &indirect_diag,
            &HashMap::new(),
        );
        let titles: Vec<&str> = actions
            .iter()
            .filter_map(|a| a.get("title").and_then(Value::as_str))
            .collect();
        assert!(titles.contains(&"Wrap blocking call in spawn(0)"));
        assert!(titles.contains(&"Wrap call with INVOKE_ASYNC(src, ...)"));

        let spawn_patched = apply_workspace_edit(src, &actions[0], &uri);
        assert!(
            spawn_patched.contains("\tSIGNAL_HANDLER\n\tspawn(0)\n\t\tdo_slow(5)\n"),
            "unexpected spawn wrap:\n{spawn_patched}"
        );
        let async_patched = apply_workspace_edit(src, &actions[1], &uri);
        assert!(
            async_patched.contains("\tSIGNAL_HANDLER\n\tINVOKE_ASYNC(src, PROC_REF(do_slow), 5)\n"),
            "unexpected INVOKE_ASYNC wrap:\n{async_patched}"
        );

        // 2. Direct `sleep(2)` -> offers `spawn(0)` only (INVOKE_ASYNC cannot wrap built-in `sleep`).
        let direct_diag: Vec<Value> = file_diags
            .iter()
            .filter(|d| {
                d.get("code") == Some(&json!("should-not-sleep"))
                    && d.pointer("/range/start/line") == Some(&json!(10))
            })
            .cloned()
            .collect();
        assert_eq!(direct_diag.len(), 1);
        let direct_actions = idx.code_actions(
            &dme,
            &json!({ "start": { "line": 10, "character": 0 }, "end": { "line": 10, "character": 0 } }),
            &direct_diag,
            &HashMap::new(),
        );
        assert_eq!(direct_actions.len(), 1);
        assert_eq!(direct_actions[0]["title"], "Wrap blocking call in spawn(0)");
    }

    #[test]
    fn code_action_unknown_icon_state_fixes_typo_from_real_dmi() {
        let dir = tempfile::tempdir().unwrap();
        let dmi_path = dir.path().join("items.dmi");
        make_test_dmi(&dmi_path, &["toolbox_red", "toolbox_blue", "toolbox_green", "wrench"]);

        let dme = dir.path().join("dmi_fix.dme");
        let src = concat!(
            "/obj/item/toolbox\n",
            "\ticon = 'items.dmi'\n",
            "\ticon_state = \"toolbx_red\"\n",
        );
        fs::write(&dme, src).unwrap();

        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let dmi_diags = idx.dmi_diagnostics_map();
        let file_diags = dmi_diags
            .get(&normalize_path(&dme))
            .expect("expected unknown-icon-state diagnostic");
        assert_eq!(file_diags.len(), 1);

        let range = json!({
            "start": { "line": 2, "character": 0 },
            "end": { "line": 2, "character": 0 }
        });
        let actions = idx.code_actions(&dme, &range, file_diags, &HashMap::new());
        assert!(
            !actions.is_empty() && actions.len() <= 3,
            "expected 1..=3 icon_state fixes, got: {actions:#?}"
        );
        assert_eq!(
            actions[0]["title"],
            "Replace icon_state \"toolbx_red\" with \"toolbox_red\""
        );
        assert_eq!(actions[0]["isPreferred"], true);

        let uri = path_to_uri(&dme).unwrap();
        let patched = apply_workspace_edit(src, &actions[0], &uri);
        assert!(
            patched.contains("\ticon_state = \"toolbox_red\"\n"),
            "unexpected patched text:\n{patched}"
        );
    }

    #[test]
    fn code_action_undefined_symbol_typo_fixes_var_method_proc_and_ident() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("typos.dme");
        let src = concat!(
            "/datum/base\n",
            "\tvar/health = 100\n",
            "/datum/base/proc/calculate_damage(amount)\n",
            "\treturn amount * 2\n",
            "/proc/global_helper(x)\n",
            "\treturn x\n",
            "/datum/base/proc/test()\n",
            "\tvar/local_value = 42\n",
            "\tvar/datum/base/B = new\n",
            "\tvar/a = B.helth\n",
            "\tB.calulate_damage(5)\n",
            "\tglobal_helpr(1)\n",
            "\treturn local_valeu + a\n",
        );
        fs::write(&dme, src).unwrap();

        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let diag_map = idx.semantic_diagnostics_lsp_map();
        let file_diags = diag_map.get(&normalize_path(&dme)).unwrap();
        let uri = path_to_uri(&dme).unwrap();

        for (code, expected_title, expected_line) in [
            ("undefined-var", "Replace 'helth' with 'health'", "\tvar/a = B.health\n"),
            (
                "undefined-method",
                "Replace 'calulate_damage' with 'calculate_damage'",
                "\tB.calculate_damage(5)\n",
            ),
            (
                "undefined-proc",
                "Replace 'global_helpr' with 'global_helper'",
                "\tglobal_helper(1)\n",
            ),
            (
                "undefined-ident",
                "Replace 'local_valeu' with 'local_value'",
                "\treturn local_value + a\n",
            ),
        ] {
            let matching: Vec<Value> = file_diags
                .iter()
                .filter(|d| d.get("code") == Some(&json!(code)))
                .cloned()
                .collect();
            assert_eq!(matching.len(), 1, "expected 1 diagnostic for {code}: {file_diags:#?}");
            let actions = idx.code_actions(
                &dme,
                &json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } }),
                &matching,
                &HashMap::new(),
            );
            assert!(
                !actions.is_empty(),
                "expected typo quick fix for {code}, got none"
            );
            assert_eq!(actions[0]["title"], expected_title);
            let patched = apply_workspace_edit(src, &actions[0], &uri);
            assert!(
                patched.contains(expected_line),
                "expected patched line {expected_line:?} for {code}, got:\n{patched}"
            );
        }
    }

    #[test]
    fn code_action_extract_expression_to_local_variable() {
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("extract.dme");
        let src = concat!(
            "/datum/calc\n",
            "\tvar/base = 10\n",
            "/datum/calc/proc/compute(a, b)\n",
            "\treturn (a + b) * base\n",
        );
        fs::write(&dme, src).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let uri = path_to_uri(&dme).unwrap();

        // Select `(a + b)` on line 3 (`\treturn (a + b) * base`, chars 8..15).
        let range = json!({
            "start": { "line": 3, "character": 8 },
            "end": { "line": 3, "character": 15 }
        });
        let actions = idx.code_actions(&dme, &range, &[], &HashMap::new());
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0]["title"],
            "Extract expression to local variable 'extracted'"
        );
        assert_eq!(actions[0]["kind"], "refactor.extract");

        let patched = apply_workspace_edit(src, &actions[0], &uri);
        assert_eq!(
            patched,
            concat!(
                "/datum/calc\n",
                "\tvar/base = 10\n",
                "/datum/calc/proc/compute(a, b)\n",
                "\tvar/extracted = (a + b)\n",
                "\treturn extracted * base\n",
            )
        );

        // Selecting a `var/` declaration or outside a proc body must NOT offer extract.
        let outside_range = json!({
            "start": { "line": 1, "character": 12 },
            "end": { "line": 1, "character": 14 }
        });
        assert!(idx
            .code_actions(&dme, &outside_range, &[], &HashMap::new())
            .is_empty());

        let header_range = json!({
            "start": { "line": 2, "character": 1 },
            "end": { "line": 2, "character": 6 }
        });
        assert!(idx
            .code_actions(&dme, &header_range, &[], &HashMap::new())
            .is_empty());

        // Selecting a `var/` declaration, multi-statement span, or whitespace-only inside a proc body must NOT offer extract.
        let src2 = concat!(
            "/datum/calc/proc/extra(a, b)\n",
            "\tvar/v = a + b\n",
            "\ta = 1; b = 2\n",
            "\tvar/msg = \"你好\" + \"世界\"\n",
        );
        let dme2 = dir.path().join("extract2.dme");
        fs::write(&dme2, src2).unwrap();
        let idx2 = WorkspaceIndex::build(&dme2, &[], &HashMap::new()).unwrap();
        let uri2 = path_to_uri(&dme2).unwrap();

        // Full `var/v = a + b` rejected
        assert!(idx2
            .code_actions(
                &dme2,
                &json!({ "start": { "line": 1, "character": 1 }, "end": { "line": 1, "character": 14 } }),
                &[],
                &HashMap::new(),
            )
            .is_empty());
        // Multi-statement `a = 1; b = 2` rejected
        assert!(idx2
            .code_actions(
                &dme2,
                &json!({ "start": { "line": 2, "character": 1 }, "end": { "line": 2, "character": 13 } }),
                &[],
                &HashMap::new(),
            )
            .is_empty());
        // Unicode UTF-16 offset extraction of `"世界"` (chars 18..22 on `\tvar/msg = "你好" + "世界"`)
        let u_actions = idx2.code_actions(
            &dme2,
            &json!({ "start": { "line": 3, "character": 18 }, "end": { "line": 3, "character": 22 } }),
            &[],
            &HashMap::new(),
        );
        assert_eq!(u_actions.len(), 1);
        let u_patched = apply_workspace_edit(src2, &u_actions[0], &uri2);
        assert!(
            u_patched.contains("\tvar/extracted = \"世界\"\n\tvar/msg = \"你好\" + extracted\n"),
            "unexpected Unicode extract result:\n{u_patched}"
        );
    }

    #[test]
    fn field_test_regressions_define_strings_sleep_blocks_extract_guards_and_undefined_type() {
        // 1. `#define NAME {" ... @font-face { ... "}` must yield ZERO overlay syntax diagnostics!
        let js_html_dm = concat!(
            "#define js_byjax {\"\n",
            "function fn(){\n",
            "    if(typeof(parent) !== 'undefined'){\n",
            "        @font-face { src: url('x'); }\n",
            "    }\n",
            "}\n",
            "\"}\n",
            "/datum/ok\n",
            "\tvar/x = 1\n",
        );
        let diags = quick_overlay_diagnostics(js_html_dm);
        assert!(
            diags.is_empty(),
            "expected 0 overlay diagnostics on #define multiline string, got: {diags:#?}"
        );

        // 2. `should-not-sleep` on `if(do_after(...))` block, `var/res = ...`, and `/proc/global_sleepy(...)`
        let dir = tempfile::tempdir().unwrap();
        let dme = dir.path().join("reg.dme");
        let src = concat!(
            "#define INVOKE_ASYNC(T, P, A...) spawn(0) call(T, P)(##A)\n",
            "#define GLOBAL_PROC \"global\"\n",
            "#define GLOBAL_PROC_REF(X) /proc/##X\n",
            "/proc/global_sleepy(a, b)\n",
            "\tsleep(1)\n",
            "/obj/machinery/power/apc\n",
            "\tvar/x = 1\n",
            "/datum/worker/proc/run(mob/user)\n",
            "\tif(global_sleepy(1, 2))\n",
            "\t\treturn TRUE\n",
            "\tvar/res = global_sleepy(1, 2)\n",
            "\treturn res\n",
            "/datum/worker/proc/run2()\n",
            "\t/proc/global_sleepy(1, 2)\n",
            "\tvar/extracted = 1\n",
            "\tvar/y = (1 + 2) + extracted\n",
            "\tsrc.run2()\n",
            "\tvar/obj/machinery/power/apcc/A\n",
        );
        fs::write(&dme, src).unwrap();
        let idx = WorkspaceIndex::build(&dme, &[], &HashMap::new()).unwrap();
        let uri = path_to_uri(&dme).unwrap();

        // 2a. `if(global_sleepy(1, 2))\n\t\treturn TRUE` -> NO `PROC_REF(if)`, and `spawn(0)` indents child line!
        let if_diag = json!({
            "range": { "start": { "line": 8, "character": 1 }, "end": { "line": 8, "character": 20 } },
            "severity": 1,
            "source": "dmrun-check",
            "code": "should-not-sleep",
            "message": "blocking call in SHOULD_NOT_SLEEP proc"
        });
        let if_actions = idx.code_actions(
            &dme,
            &if_diag["range"],
            std::slice::from_ref(&if_diag),
            &HashMap::new(),
        );
        assert!(
            !if_actions
                .iter()
                .any(|a| a["title"].as_str().unwrap_or("").contains("INVOKE_ASYNC")),
            "must NOT offer INVOKE_ASYNC on `if(...)`: {if_actions:#?}"
        );
        assert_eq!(if_actions.len(), 1);
        let if_patched = apply_workspace_edit(src, &if_actions[0], &uri);
        assert!(
            if_patched.contains("\tspawn(0)\n\t\tif(global_sleepy(1, 2))\n\t\t\treturn TRUE\n"),
            "spawn(0) must re-indent child block of `if`: \n{if_patched}"
        );

        // 2b. `var/res = global_sleepy(1, 2)` used on next line -> skip unsafe spawn(0)
        let var_diag = json!({
            "range": { "start": { "line": 10, "character": 1 }, "end": { "line": 10, "character": 25 } },
            "severity": 1,
            "source": "dmrun-check",
            "code": "should-not-sleep",
            "message": "blocking call"
        });
        let var_actions = idx.code_actions(
            &dme,
            &var_diag["range"],
            std::slice::from_ref(&var_diag),
            &HashMap::new(),
        );
        assert!(
            var_actions.is_empty(),
            "must NOT wrap used `var/res = ...` inside spawn(0): {var_actions:#?}"
        );

        // 2c. `/proc/global_sleepy(1, 2)` -> offers INVOKE_ASYNC(GLOBAL_PROC, GLOBAL_PROC_REF(global_sleepy), 1, 2)
        let glob_diag = json!({
            "range": { "start": { "line": 13, "character": 1 }, "end": { "line": 13, "character": 25 } },
            "severity": 1,
            "source": "dmrun-check",
            "code": "should-not-sleep",
            "message": "blocking call"
        });
        let glob_actions = idx.code_actions(
            &dme,
            &glob_diag["range"],
            std::slice::from_ref(&glob_diag),
            &HashMap::new(),
        );
        let inv = glob_actions
            .iter()
            .find(|a| a["title"].as_str().unwrap_or("").contains("INVOKE_ASYNC(GLOBAL_PROC"))
            .expect("expected INVOKE_ASYNC(GLOBAL_PROC, ...) on /proc/global_sleepy");
        let glob_patched = apply_workspace_edit(src, inv, &uri);
        assert!(
            glob_patched.contains("INVOKE_ASYNC(GLOBAL_PROC, GLOBAL_PROC_REF(global_sleepy), 1, 2)"),
            "unexpected /proc/ INVOKE_ASYNC patch:\n{glob_patched}"
        );

        // 3. `refactor.extract`: picks `extracted_2` when `var/extracted` exists, rejects callee/type/standalone stmt!
        let col_extract = idx.code_actions(
            &dme,
            &json!({ "start": { "line": 15, "character": 9 }, "end": { "line": 15, "character": 16 } }),
            &[],
            &HashMap::new(),
        );
        assert_eq!(col_extract.len(), 1);
        let col_patched = apply_workspace_edit(src, &col_extract[0], &uri);
        assert!(
            col_patched.contains("\tvar/extracted_2 = (1 + 2)\n\tvar/y = extracted_2 + extracted\n"),
            "expected collision-free extracted_2:\n{col_patched}"
        );
        // Reject `run2` in `\tsrc.run2()`
        assert!(idx
            .code_actions(
                &dme,
                &json!({ "start": { "line": 16, "character": 5 }, "end": { "line": 16, "character": 9 } }),
                &[],
                &HashMap::new(),
            )
            .is_empty());
        // Reject whole standalone statement `\tsrc.run2()`
        assert!(idx
            .code_actions(
                &dme,
                &json!({ "start": { "line": 16, "character": 1 }, "end": { "line": 16, "character": 11 } }),
                &[],
                &HashMap::new(),
            )
            .is_empty());
        // Reject type path inside `var/obj/machinery/power/apcc/A`
        assert!(idx
            .code_actions(
                &dme,
                &json!({ "start": { "line": 17, "character": 4 }, "end": { "line": 17, "character": 29 } }),
                &[],
                &HashMap::new(),
            )
            .is_empty());

        // 4. `undefined-type` typo quick fix
        let type_diag = json!({
            "range": { "start": { "line": 17, "character": 4 }, "end": { "line": 17, "character": 29 } },
            "severity": 1,
            "source": "dmrun-check",
            "code": "undefined-type",
            "message": "undefined type '/obj/machinery/power/apcc'"
        });
        let type_actions = idx.code_actions(
            &dme,
            &type_diag["range"],
            std::slice::from_ref(&type_diag),
            &HashMap::new(),
        );
        assert!(
            type_actions
                .iter()
                .any(|a| a["title"].as_str().unwrap_or("").contains("/obj/machinery/power/apc")),
            "expected undefined-type Quick Fix suggesting /obj/machinery/power/apc: {type_actions:#?}"
        );
    }
}
