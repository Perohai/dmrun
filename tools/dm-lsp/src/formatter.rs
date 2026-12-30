//! Conservative, SS13-safe DreamMaker (DM) formatter for `dmrun-lsp`.
//!
//! Designed to normalize indentation, trailing whitespace, excessive blank lines,
//! and basic operator/punctuation spacing without ever corrupting valid BYOND/SS13
//! constructs: multiline `{"..."}` / `@{"..."}` / `@(TERM)...TERM` strings,
//! `\`-continued strings, single/double-quoted strings and `[expr]` interpolations,
//! nested `/* ... */` block comments, `//` line comments, preprocessor directives
//! (`#define`, `#if`, `#warn`, etc.), DM type paths (`/obj/item`), or special DM
//! operators (`:=`, `?.`, `?:`, `?[`, `->`, `::`, `..`, `++`, `--`, unary `-`/`!`/`~`).

use serde_json::{json, Value};

/// LSP `FormattingOptions` for DreamMaker formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatOptions {
    pub tab_size: usize,
    pub insert_spaces: bool,
    pub trim_trailing_whitespace: bool,
    pub insert_final_newline: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            tab_size: 4,
            insert_spaces: false, // SS13 tab convention
            trim_trailing_whitespace: true,
            insert_final_newline: true,
        }
    }
}

impl FormatOptions {
    /// Parse LSP `FormattingOptions` JSON with SS13-friendly defaults:
    /// `tab_size = 4`, `insert_spaces = false`, `trim_trailing_whitespace = true`,
    /// `insert_final_newline = true`.
    pub fn from_lsp_value(options: &Value) -> Self {
        let def = Self::default();
        let tab_size = options
            .get("tabSize")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).max(1))
            .unwrap_or(def.tab_size);
        let insert_spaces = options
            .get("insertSpaces")
            .and_then(Value::as_bool)
            .unwrap_or(def.insert_spaces);
        let trim_trailing_whitespace = options
            .get("trimTrailingWhitespace")
            .and_then(Value::as_bool)
            .unwrap_or(def.trim_trailing_whitespace);
        let insert_final_newline = options
            .get("insertFinalNewline")
            .and_then(Value::as_bool)
            .unwrap_or(def.insert_final_newline);
        Self {
            tab_size,
            insert_spaces,
            trim_trailing_whitespace,
            insert_final_newline,
        }
    }
}

/// Format the full DM document; returns LSP `TextEdit[]` (empty vec if already formatted).
pub fn format_document(text: &str, opts: FormatOptions) -> Vec<Value> {
    if text.is_empty() {
        return Vec::new();
    }
    let (lines, _) = split_lines_preserving(text);
    if lines.is_empty() {
        return Vec::new();
    }
    format_impl(text, 0, (lines.len() - 1) as u32, true, opts)
}

/// Format only lines intersecting `[start_line0, end_line0]` (inclusive); returns LSP `TextEdit[]`.
pub fn format_range(
    text: &str,
    start_line0: u32,
    end_line0: u32,
    opts: FormatOptions,
) -> Vec<Value> {
    if text.is_empty() || start_line0 > end_line0 {
        return Vec::new();
    }
    let (lines, _) = split_lines_preserving(text);
    if lines.is_empty() {
        return Vec::new();
    }
    let max_line = (lines.len() - 1) as u32;
    if start_line0 > max_line {
        return Vec::new();
    }
    let clamped_end = end_line0.min(max_line);
    format_impl(text, start_line0, clamped_end, false, opts)
}

// ---------------------------------------------------------------------------
// Core Formatting Engine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct LexState {
    block_comment_depth: usize,
    /// `Some(None)` => cooked `{"..."}` multiline string.
    /// `Some(Some(term))` => raw multiline string (`@{"..."}` has `term = "\"}"`,
    /// `@(TERM)...TERM` has `term = "TERM"`).
    multiline_string: Option<Option<Vec<u8>>>,
    /// Inside a `\`-continued `"..."` string from the previous line.
    in_continued_string: bool,
    /// Inside a `\`-continued preprocessor directive (`#define`, `#warn`, etc.).
    in_pp_continuation: bool,
    /// Open `(` / `[` delimiter depth across lines (for continuation alignment).
    open_delim_depth: i32,
    /// Active `// dmrun-fmt: off` directive.
    fmt_disabled: bool,
}

impl LexState {
    fn in_string(&self) -> bool {
        self.multiline_string.is_some() || self.in_continued_string
    }
}

#[derive(Debug, Clone)]
enum LineOutcome {
    Keep(String),
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InlineTokKind {
    Ws,
    RawString,
    Comment,
    SpacedOp,
    AfterSpacePunct,
    OpenDelim,
    CloseDelim,
    FixedOp,
    Atom,
}

#[derive(Debug, Clone, Copy)]
struct InlineTok<'a> {
    kind: InlineTokKind,
    text: &'a str,
}

fn split_lines_preserving(text: &str) -> (Vec<&str>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let had_trailing_nl = text.ends_with('\n');
    let body = if had_trailing_nl {
        let without_lf = &text[..text.len() - 1];
        without_lf.strip_suffix('\r').unwrap_or(without_lf)
    } else {
        text
    };
    let lines: Vec<&str> = body
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    (lines, had_trailing_nl)
}

fn detect_eol(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn utf16_len(s: &str) -> u32 {
    s.chars().map(|c| c.len_utf16() as u32).sum()
}

fn format_impl(
    text: &str,
    start_line0: u32,
    end_line0: u32,
    is_full_document: bool,
    opts: FormatOptions,
) -> Vec<Value> {
    let eol = detect_eol(text);
    let (orig_lines, had_trailing_nl) = split_lines_preserving(text);
    if orig_lines.is_empty() {
        return Vec::new();
    }

    let tab_size = opts.tab_size.max(1);
    let mut state = LexState::default();
    let mut consecutive_blanks: usize = 0;
    let mut outcomes: Vec<LineOutcome> = Vec::with_capacity(orig_lines.len());

    for (idx, &raw_line) in orig_lines.iter().enumerate() {
        let line0 = idx as u32;
        let in_range = line0 >= start_line0 && line0 <= end_line0;

        let started_in_string = state.in_string();
        let started_in_comment = state.block_comment_depth > 0;
        let started_in_pp = state.in_pp_continuation;
        let started_open_delim = state.open_delim_depth;

        // Detect preprocessor directive lines (when outside strings/comments/continuations).
        let is_pp_line = started_in_pp
            || (!started_in_string
                && !started_in_comment
                && is_preprocessor_line(raw_line));

        if is_pp_line {
            let trimmed_end = raw_line.trim_end_matches([' ', '\t']);
            let is_define_line = started_in_pp || is_define_directive(raw_line);
            if is_define_line {
                scan_define_line_state(raw_line, &mut state);
            }
            state.in_pp_continuation =
                !state.in_string() && state.block_comment_depth == 0 && trimmed_end.ends_with('\\');
            consecutive_blanks = 0;

            if !in_range || state.fmt_disabled {
                outcomes.push(LineOutcome::Keep(raw_line.to_owned()));
            } else if opts.trim_trailing_whitespace && !state.in_string() {
                outcomes.push(LineOutcome::Keep(trimmed_end.to_owned()));
            } else {
                outcomes.push(LineOutcome::Keep(raw_line.to_owned()));
            }
            continue;
        }

        // Tokenize the line while advancing cross-line lexical state and delimiter depth.
        let (leading_ws, body) = split_leading_ws(raw_line);
        let tokens = tokenize_line_body(body, &mut state);
        let ends_in_string = state.in_string();

        // Check `// dmrun-fmt: off` / `// dmrun-fmt: on` directives in comments on this line.
        let directive = find_fmt_directive(&tokens);
        let line_fmt_disabled = state.fmt_disabled || directive.is_some();
        if let Some(turn_on) = directive {
            state.fmt_disabled = !turn_on;
        }

        // Blank line check (outside multiline strings, block comments, and disabled regions).
        let is_blank = !started_in_string
            && !started_in_comment
            && !ends_in_string
            && body.trim().is_empty();

        if is_blank && !line_fmt_disabled {
            consecutive_blanks += 1;
            if in_range && consecutive_blanks > 2 {
                outcomes.push(LineOutcome::Delete);
            } else if in_range && opts.trim_trailing_whitespace {
                outcomes.push(LineOutcome::Keep(String::new()));
            } else {
                outcomes.push(LineOutcome::Keep(raw_line.to_owned()));
            }
            continue;
        }
        if !is_blank {
            consecutive_blanks = 0;
        }

        if !in_range || line_fmt_disabled {
            outcomes.push(LineOutcome::Keep(raw_line.to_owned()));
            continue;
        }

        // Lines starting inside a multiline/continued string: NEVER alter content or indent,
        // and only trim trailing whitespace if the string closed on this line (outside strings).
        if started_in_string {
            let mut line_out = raw_line.to_owned();
            if opts.trim_trailing_whitespace && !ends_in_string {
                let trimmed_len = line_out.trim_end_matches([' ', '\t']).len();
                line_out.truncate(trimmed_len);
            }
            outcomes.push(LineOutcome::Keep(line_out));
            continue;
        }

        // Lines starting inside a nested `/* ... */` block comment: preserve comment indentation
        // & interior content; only trim trailing whitespace when not ending inside a string.
        if started_in_comment {
            let mut line_out = raw_line.to_owned();
            if opts.trim_trailing_whitespace && !ends_in_string {
                let trimmed_len = line_out.trim_end_matches([' ', '\t']).len();
                line_out.truncate(trimmed_len);
            }
            outcomes.push(LineOutcome::Keep(line_out));
            continue;
        }

        // Normal code or `//` comment line:
        // 1. Normalize leading indentation.
        let norm_indent = normalize_indent(
            leading_ws,
            tab_size,
            opts.insert_spaces,
            started_open_delim > 0,
        );

        // 2. Conservative inline spacing on code tokens only.
        let formatted_body = format_inline_tokens(&tokens);

        // 3. Combine and trim trailing whitespace if outside strings.
        let mut combined = String::with_capacity(norm_indent.len() + formatted_body.len());
        combined.push_str(&norm_indent);
        combined.push_str(&formatted_body);

        if opts.trim_trailing_whitespace && !ends_in_string {
            let trimmed_len = combined.trim_end_matches([' ', '\t']).len();
            combined.truncate(trimmed_len);
        }

        outcomes.push(LineOutcome::Keep(combined));
    }

    let want_trailing_nl = if is_full_document {
        opts.insert_final_newline || had_trailing_nl
    } else {
        had_trailing_nl
    };

    // Fast-path: return empty vec if output is byte-for-byte identical to input.
    let reconstructed = reconstruct_text(&outcomes, want_trailing_nl, eol);
    if reconstructed == text {
        return Vec::new();
    }

    build_minimal_edits(&orig_lines, &outcomes, had_trailing_nl, want_trailing_nl, eol)
}

fn reconstruct_text(outcomes: &[LineOutcome], trailing_nl: bool, eol: &str) -> String {
    let mut out = String::new();
    let mut first = true;
    for outcome in outcomes {
        if let LineOutcome::Keep(line) = outcome {
            if !first {
                out.push_str(eol);
            }
            first = false;
            out.push_str(line);
        }
    }
    if trailing_nl && !first {
        out.push_str(eol);
    }
    out
}

fn build_minimal_edits(
    orig_lines: &[&str],
    outcomes: &[LineOutcome],
    had_trailing_nl: bool,
    want_trailing_nl: bool,
    eol: &str,
) -> Vec<Value> {
    let n = orig_lines.len();
    let mut edits: Vec<Value> = Vec::new();
    let mut i = 0usize;

    while i < n {
        let is_changed = match &outcomes[i] {
            LineOutcome::Keep(s) => s.as_str() != orig_lines[i],
            LineOutcome::Delete => true,
        };
        if !is_changed {
            i += 1;
            continue;
        }

        // Gather maximal contiguous run `[a..=b]` of changed or deleted lines.
        let a = i;
        let mut b = i;
        let mut has_delete = matches!(outcomes[i], LineOutcome::Delete);
        while b + 1 < n {
            match &outcomes[b + 1] {
                LineOutcome::Keep(s) if s.as_str() == orig_lines[b + 1] => break,
                LineOutcome::Delete => {
                    has_delete = true;
                    b += 1;
                }
                LineOutcome::Keep(_) => {
                    b += 1;
                }
            }
        }

        if !has_delete {
            // Pure in-place line modifications: emit minimal per-line edits.
            for line_idx in a..=b {
                if let LineOutcome::Keep(ref new_line) = outcomes[line_idx] {
                    let is_last = line_idx + 1 == n;
                    let append_nl = is_last && !had_trailing_nl && want_trailing_nl;
                    let new_text = if append_nl {
                        format!("{new_line}{eol}")
                    } else {
                        new_line.clone()
                    };
                    edits.push(json!({
                        "range": {
                            "start": { "line": line_idx as u32, "character": 0 },
                            "end": { "line": line_idx as u32, "character": utf16_len(orig_lines[line_idx]) }
                        },
                        "newText": new_text
                    }));
                }
            }
        } else if b + 1 < n {
            // Hunk with deletions before EOF: replace from `(a, 0)` through `(b + 1, 0)`.
            let mut new_text = String::new();
            for outcome in &outcomes[a..=b] {
                if let LineOutcome::Keep(ref s) = outcome {
                    new_text.push_str(s);
                    new_text.push_str(eol);
                }
            }
            edits.push(json!({
                "range": {
                    "start": { "line": a as u32, "character": 0 },
                    "end": { "line": (b + 1) as u32, "character": 0 }
                },
                "newText": new_text
            }));
        } else {
            // Hunk with deletions reaching the last line `n - 1`.
            let kept: Vec<&str> = outcomes[a..=b]
                .iter()
                .filter_map(|o| match o {
                    LineOutcome::Keep(s) => Some(s.as_str()),
                    LineOutcome::Delete => None,
                })
                .collect();

            if had_trailing_nl {
                let mut new_text = String::new();
                for s in &kept {
                    new_text.push_str(s);
                    new_text.push_str(eol);
                }
                if !want_trailing_nl && new_text.ends_with(eol) {
                    new_text.truncate(new_text.len() - eol.len());
                }
                edits.push(json!({
                    "range": {
                        "start": { "line": a as u32, "character": 0 },
                        "end": { "line": n as u32, "character": 0 }
                    },
                    "newText": new_text
                }));
            } else if kept.is_empty() && a > 0 && !want_trailing_nl {
                edits.push(json!({
                    "range": {
                        "start": { "line": (a - 1) as u32, "character": utf16_len(orig_lines[a - 1]) },
                        "end": { "line": (n - 1) as u32, "character": utf16_len(orig_lines[n - 1]) }
                    },
                    "newText": ""
                }));
            } else {
                let mut new_text = kept.join(eol);
                if want_trailing_nl && !kept.is_empty() {
                    new_text.push_str(eol);
                }
                edits.push(json!({
                    "range": {
                        "start": { "line": a as u32, "character": 0 },
                        "end": { "line": (n - 1) as u32, "character": utf16_len(orig_lines[n - 1]) }
                    },
                    "newText": new_text
                }));
            }
        }

        i = b + 1;
    }

    // Handle trailing newline insertion when the last line itself was unchanged.
    if !had_trailing_nl && want_trailing_nl {
        let last_changed = matches!(&outcomes[n - 1], LineOutcome::Delete)
            || matches!(&outcomes[n - 1], LineOutcome::Keep(s) if s.as_str() != orig_lines[n - 1]);
        if !last_changed {
            let last_col = utf16_len(orig_lines[n - 1]);
            edits.push(json!({
                "range": {
                    "start": { "line": (n - 1) as u32, "character": last_col },
                    "end": { "line": (n - 1) as u32, "character": last_col }
                },
                "newText": eol
            }));
        }
    }

    edits
}

fn is_preprocessor_line(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let Some(rest) = trimmed.strip_prefix('#') else {
        return false;
    };
    let word = rest
        .trim_start_matches([' ', '\t'])
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("");
    matches!(
        word,
        "define"
            | "undef"
            | "if"
            | "ifdef"
            | "ifndef"
            | "elif"
            | "else"
            | "endif"
            | "include"
            | "warn"
            | "error"
            | "pragma"
    )
}

fn is_define_directive(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let Some(after_hash) = trimmed.strip_prefix('#') else {
        return false;
    };
    let after_ws = after_hash.trim_start_matches([' ', '\t']);
    let word_len = after_ws
        .bytes()
        .take_while(|b| b.is_ascii_alphabetic())
        .count();
    &after_ws[..word_len] == "define"
}

/// Scan a `#define` line (or its `\`-continuation) strictly for cross-line string/comment openers
/// (`{"`, `@{"`, `@(TERM)`, or unclosed `/*`) so subsequent lines inside `#define NAME {" ... "}`
/// are treated as multiline string contents rather than DM code.
fn scan_define_line_state(line: &str, state: &mut LexState) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            state.block_comment_depth += 1;
            i += 2;
            while i < len && state.block_comment_depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    state.block_comment_depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    state.block_comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw multiline strings `@{"..."}` or `@(TERM)...TERM`
        if b == b'@' && i + 1 < len {
            if i + 2 < len && bytes[i + 1] == b'{' && bytes[i + 2] == b'"' {
                i += 3;
                if let Some(rel) = find_subslice(&bytes[i..], b"\"}") {
                    i += rel + 2;
                } else {
                    state.multiline_string = Some(Some(b"\"}".to_vec()));
                    return;
                }
                continue;
            }
            if bytes[i + 1] == b'(' {
                if let Some(close_rel) = bytes[i + 2..].iter().position(|&c| c == b')') {
                    let term = bytes[i + 2..i + 2 + close_rel].to_vec();
                    i = i + 2 + close_rel + 1;
                    if !term.is_empty() {
                        if let Some(rel) = find_subslice(&bytes[i..], &term) {
                            i += rel + term.len();
                        } else {
                            state.multiline_string = Some(Some(term));
                            return;
                        }
                    }
                    continue;
                }
            }
            i += 1;
            continue;
        }
        // Cooked multiline string `{"..."}`
        if i + 1 < len && b == b'{' && bytes[i + 1] == b'"' {
            i += 2;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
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
                state.multiline_string = Some(None);
                return;
            }
            continue;
        }
        // Ordinary `"..."` or `'...'` literals on the `#define` line
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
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

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn split_leading_ws(line: &str) -> (&str, &str) {
    let idx = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    (&line[..idx], &line[idx..])
}

fn normalize_indent(
    leading_ws: &str,
    tab_size: usize,
    insert_spaces: bool,
    in_continuation: bool,
) -> String {
    if leading_ws.is_empty() {
        return String::new();
    }

    // Fast path: pure tabs -> count levels directly.
    if leading_ws.bytes().all(|b| b == b'\t') {
        let levels = leading_ws.len();
        return if insert_spaces {
            " ".repeat(levels * tab_size)
        } else {
            leading_ws.to_owned()
        };
    }

    // Compute visual column width using standard tab stops.
    let mut cols: usize = 0;
    for b in leading_ws.bytes() {
        if b == b'\t' {
            cols = (cols / tab_size + 1) * tab_size;
        } else {
            cols += 1;
        }
    }

    if in_continuation {
        // Keep remainder spaces for visual continuation alignment inside open `(` / `[`.
        if insert_spaces {
            " ".repeat(cols)
        } else {
            let tabs = cols / tab_size;
            let rem = cols % tab_size;
            let mut out = String::with_capacity(tabs + rem);
            for _ in 0..tabs {
                out.push('\t');
            }
            for _ in 0..rem {
                out.push(' ');
            }
            out
        }
    } else {
        // Round `cols / tab_size`, never collapsing non-zero indentation to 0
        // (since DM indentation is semantically significant).
        let levels = ((cols + tab_size / 2) / tab_size).max(1);
        if insert_spaces {
            " ".repeat(levels * tab_size)
        } else {
            "\t".repeat(levels)
        }
    }
}

/// Check if any comment token on the line contains a `dmrun-fmt: off` or `dmrun-fmt: on` directive.
/// Returns `Some(true)` for `on`, `Some(false)` for `off`, `None` otherwise.
fn find_fmt_directive(tokens: &[InlineTok<'_>]) -> Option<bool> {
    for tok in tokens {
        if tok.kind != InlineTokKind::Comment {
            continue;
        }
        let inner = if let Some(rest) = tok.text.strip_prefix("//") {
            rest.trim()
        } else if let Some(rest) = tok
            .text
            .strip_prefix("/*")
            .and_then(|s| s.strip_suffix("*/"))
        {
            rest.trim()
        } else {
            continue;
        };
        let lower = inner.to_ascii_lowercase();
        if let Some(after) = lower.strip_prefix("dmrun-fmt:") {
            let arg = after.trim_start();
            if arg == "off"
                || arg
                    .strip_prefix("off")
                    .is_some_and(|r| r.starts_with(|c: char| !c.is_ascii_alphanumeric()))
            {
                return Some(false);
            }
            if arg == "on"
                || arg
                    .strip_prefix("on")
                    .is_some_and(|r| r.starts_with(|c: char| !c.is_ascii_alphanumeric()))
            {
                return Some(true);
            }
        }
    }
    None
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

/// Skip a DM `[...]` string interpolation starting immediately after `[`, returning the byte
/// index right after the matching `]` (or `bytes.len()` if unclosed on this line).
fn skip_string_interpolation(bytes: &[u8], start: usize) -> usize {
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
                    i = skip_string_interpolation(bytes, i + 1);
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

/// Tokenize a single line's body (after leading whitespace) into opaque strings/comments and
/// code tokens while updating `state` (multiline strings, nested block comments, `open_delim_depth`).
fn tokenize_line_body<'a>(body: &'a str, state: &mut LexState) -> Vec<InlineTok<'a>> {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while i < len {
        // 1. Continuation of nested `/* ... */` block comment.
        if state.block_comment_depth > 0 {
            let start = i;
            while i < len && state.block_comment_depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    state.block_comment_depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    state.block_comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            tokens.push(InlineTok {
                kind: InlineTokKind::Comment,
                text: &body[start..i],
            });
            continue;
        }

        // 2. Continuation of `{"..."}`, `@{"..."}`, or `@(TERM)...TERM` multiline string.
        if state.multiline_string.is_some() {
            let start = i;
            let raw_term = state.multiline_string.as_ref().and_then(|o| o.clone());
            if let Some(term) = raw_term {
                if let Some(pos) = find_bytes(&bytes[i..], &term) {
                    i += pos + term.len();
                    state.multiline_string = None;
                } else {
                    i = len;
                }
            } else {
                // Cooked `{"..."}`
                while i < len {
                    if bytes[i] == b'\\' {
                        i = advance_escaped(bytes, i);
                        continue;
                    }
                    if bytes[i] == b'[' {
                        i = skip_string_interpolation(bytes, i + 1);
                        continue;
                    }
                    if i + 1 < len && bytes[i] == b'"' && bytes[i + 1] == b'}' {
                        i += 2;
                        state.multiline_string = None;
                        break;
                    }
                    i += 1;
                }
            }
            tokens.push(InlineTok {
                kind: InlineTokKind::RawString,
                text: &body[start..i],
            });
            continue;
        }

        // 3. Continuation of `\`-continued `"..."` string from previous line.
        if state.in_continued_string {
            let start = i;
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
                    i = skip_string_interpolation(bytes, i + 1);
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    state.in_continued_string = false;
                    break;
                }
                i += 1;
            }
            if !continues && i == len && state.in_continued_string {
                // Unclosed continued string without trailing `\`: reset cleanly at EOL.
                state.in_continued_string = false;
            }
            tokens.push(InlineTok {
                kind: InlineTokKind::RawString,
                text: &body[start..i],
            });
            continue;
        }

        // 4. Normal DM code.
        let b = bytes[i];

        // Whitespace run
        if b == b' ' || b == b'\t' {
            let start = i;
            while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
            tokens.push(InlineTok {
                kind: InlineTokKind::Ws,
                text: &body[start..i],
            });
            continue;
        }

        // Line comment `// ...`
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'/' {
            tokens.push(InlineTok {
                kind: InlineTokKind::Comment,
                text: &body[i..],
            });
            break;
        }

        // Block comment `/* ... */` (supports nesting)
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            let start = i;
            state.block_comment_depth = 1;
            i += 2;
            while i < len && state.block_comment_depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    state.block_comment_depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    state.block_comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            tokens.push(InlineTok {
                kind: InlineTokKind::Comment,
                text: &body[start..i],
            });
            continue;
        }

        // Raw strings: `@{"..."}`, `@(TERM)...TERM`, `@X...X`
        if b == b'@' && i + 1 < len {
            let start = i;
            if i + 2 < len && bytes[i + 1] == b'{' && bytes[i + 2] == b'"' {
                i += 3;
                if let Some(pos) = find_bytes(&bytes[i..], b"\"}") {
                    i += pos + 2;
                } else {
                    state.multiline_string = Some(Some(b"\"}".to_vec()));
                    i = len;
                }
                tokens.push(InlineTok {
                    kind: InlineTokKind::RawString,
                    text: &body[start..i],
                });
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
                            state.multiline_string = Some(Some(term));
                            i = len;
                        }
                    }
                    tokens.push(InlineTok {
                        kind: InlineTokKind::RawString,
                        text: &body[start..i],
                    });
                    continue;
                }
            }
            let delim = bytes[i + 1];
            if delim.is_ascii() {
                i += 2;
                while i < len {
                    if bytes[i] == delim {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            } else {
                i = len;
            }
            tokens.push(InlineTok {
                kind: InlineTokKind::RawString,
                text: &body[start..i],
            });
            continue;
        }

        // Cooked multiline string `{"..."}`
        if i + 1 < len && b == b'{' && bytes[i + 1] == b'"' {
            let start = i;
            i += 2;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\\' {
                    i = advance_escaped(bytes, i);
                    continue;
                }
                if bytes[i] == b'[' {
                    i = skip_string_interpolation(bytes, i + 1);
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
                state.multiline_string = Some(None);
            }
            tokens.push(InlineTok {
                kind: InlineTokKind::RawString,
                text: &body[start..i],
            });
            continue;
        }

        // Cooked single-line or `\`-continued `"..."` string
        if b == b'"' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    if i + 1 >= len {
                        state.in_continued_string = true;
                        i = len;
                        break;
                    }
                    i = advance_escaped(bytes, i);
                    continue;
                }
                if bytes[i] == b'[' {
                    i = skip_string_interpolation(bytes, i + 1);
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(InlineTok {
                kind: InlineTokKind::RawString,
                text: &body[start..i],
            });
            continue;
        }

        // Single-quoted resource literal `'...'` (no backslash escaping in DM)
        if b == b'\'' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(InlineTok {
                kind: InlineTokKind::RawString,
                text: &body[start..i],
            });
            continue;
        }

        // 3-character operators (compare raw bytes first to stay UTF-8 boundary safe)
        if i + 2 < len {
            let b3 = &bytes[i..i + 3];
            if matches!(b3, b"<<=" | b">>=" | b"&&=" | b"||=" | b"%%=" | b"<=>") {
                tokens.push(InlineTok {
                    kind: InlineTokKind::SpacedOp,
                    text: &body[i..i + 3],
                });
                i += 3;
                continue;
            }
            if matches!(b3, b"..." | b"###") {
                tokens.push(InlineTok {
                    kind: InlineTokKind::FixedOp,
                    text: &body[i..i + 3],
                });
                i += 3;
                continue;
            }
        }

        // 2-character operators (compare raw bytes first to stay UTF-8 boundary safe)
        if i + 1 < len {
            let b2 = &bytes[i..i + 2];
            if matches!(
                b2,
                b"+=" | b"-="
                    | b"*="
                    | b"/="
                    | b"%="
                    | b"&="
                    | b"|="
                    | b"^="
                    | b"=="
                    | b"!="
                    | b"<>"
                    | b"<="
                    | b">="
                    | b"&&"
                    | b"||"
                    | b"~="
                    | b"~!"
                    | b"<<"
                    | b">>"
            ) {
                tokens.push(InlineTok {
                    kind: InlineTokKind::SpacedOp,
                    text: &body[i..i + 2],
                });
                i += 2;
                continue;
            }
            if b2 == b"?[" {
                state.open_delim_depth += 1;
                tokens.push(InlineTok {
                    kind: InlineTokKind::OpenDelim,
                    text: &body[i..i + 2],
                });
                i += 2;
                continue;
            }
            if matches!(
                b2,
                b":=" | b"?." | b"?:" | b"->" | b"::" | b".." | b"++" | b"--" | b"**" | b"%%" | b"##"
            ) {
                tokens.push(InlineTok {
                    kind: InlineTokKind::FixedOp,
                    text: &body[i..i + 2],
                });
                i += 2;
                continue;
            }
        }

        // 1-character operators & delimiters
        match b {
            b'=' | b'<' | b'>' => {
                tokens.push(InlineTok {
                    kind: InlineTokKind::SpacedOp,
                    text: &body[i..i + 1],
                });
                i += 1;
            }
            b',' | b';' => {
                tokens.push(InlineTok {
                    kind: InlineTokKind::AfterSpacePunct,
                    text: &body[i..i + 1],
                });
                i += 1;
            }
            b'(' | b'[' => {
                state.open_delim_depth += 1;
                tokens.push(InlineTok {
                    kind: InlineTokKind::OpenDelim,
                    text: &body[i..i + 1],
                });
                i += 1;
            }
            b')' | b']' => {
                state.open_delim_depth = (state.open_delim_depth - 1).max(0);
                tokens.push(InlineTok {
                    kind: InlineTokKind::CloseDelim,
                    text: &body[i..i + 1],
                });
                i += 1;
            }
            b'{' => {
                tokens.push(InlineTok {
                    kind: InlineTokKind::OpenDelim,
                    text: &body[i..i + 1],
                });
                i += 1;
            }
            b'}' => {
                tokens.push(InlineTok {
                    kind: InlineTokKind::CloseDelim,
                    text: &body[i..i + 1],
                });
                i += 1;
            }
            _ => {
                // Consume a single UTF-8 character or identifier/number run.
                let start = i;
                if b.is_ascii_alphanumeric() || b == b'_' {
                    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                        i += 1;
                    }
                } else {
                    let ch_len = body[i..].chars().next().map_or(1, char::len_utf8);
                    i += ch_len;
                }
                tokens.push(InlineTok {
                    kind: InlineTokKind::Atom,
                    text: &body[start..i],
                });
            }
        }
    }

    tokens
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Apply conservative inline spacing across tokenized line segments.
/// Never modifies `RawString` or `Comment` payloads; preserves existing `>= 1` whitespace runs
/// so intentional column alignment and inline comments stay intact.
fn format_inline_tokens(tokens: &[InlineTok<'_>]) -> String {
    let mut out = String::new();

    for (idx, tok) in tokens.iter().enumerate() {
        let prev = idx.checked_sub(1).map(|p| tokens[p]);
        let next = tokens.get(idx + 1).copied();

        // Ensure space BEFORE `SpacedOp` when immediately preceded by a non-ws, non-open-delim token.
        if tok.kind == InlineTokKind::SpacedOp {
            if let Some(p) = prev {
                if !matches!(p.kind, InlineTokKind::Ws | InlineTokKind::OpenDelim)
                    && !out.ends_with([' ', '\t'])
                {
                    out.push(' ');
                }
            }
        }

        out.push_str(tok.text);

        // Ensure space AFTER `SpacedOp` when followed by non-ws, non-closing-delim, non-punct.
        if tok.kind == InlineTokKind::SpacedOp {
            if let Some(n) = next {
                if !matches!(
                    n.kind,
                    InlineTokKind::Ws | InlineTokKind::CloseDelim | InlineTokKind::AfterSpacePunct
                ) {
                    out.push(' ');
                }
            }
        }

        // Ensure space AFTER `,` and `;` when followed by non-ws and non-closing-delim (and not another `,`/`;`).
        if tok.kind == InlineTokKind::AfterSpacePunct {
            if let Some(n) = next {
                if !matches!(
                    n.kind,
                    InlineTokKind::Ws | InlineTokKind::CloseDelim | InlineTokKind::AfterSpacePunct
                ) {
                    out.push(' ');
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Apply a batch of LSP `TextEdit`s to `source` in reverse document order, matching LSP 3.17.
    fn apply_text_edits(source: &str, edits: &[Value]) -> String {
        if edits.is_empty() {
            return source.to_owned();
        }
        // Build byte offset for each 0-based line start.
        let mut line_starts = vec![0usize];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        let pos_to_byte = |line0: usize, utf16_col: usize| -> usize {
            let line_start = *line_starts.get(line0).unwrap_or(&source.len());
            let line_end = line_starts
                .get(line0 + 1)
                .copied()
                .unwrap_or(source.len());
            let slice = &source[line_start..line_end];
            let mut u16_acc = 0usize;
            for (b_off, ch) in slice.char_indices() {
                if u16_acc >= utf16_col {
                    return line_start + b_off;
                }
                u16_acc += ch.len_utf16();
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
                let text = e.get("newText").unwrap().as_str().unwrap().to_owned();
                (pos_to_byte(sl, sc), pos_to_byte(el, ec), text)
            })
            .collect();

        // Sort descending by start offset (LSP requires non-overlapping edits).
        spans.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for w in spans.windows(2) {
            assert!(
                w[1].1 <= w[0].0,
                "overlapping TextEdits detected: {:?} vs {:?}",
                w[1],
                w[0]
            );
        }

        let mut result = source.to_owned();
        for (start, end, new_text) in spans {
            result.replace_range(start..end, &new_text);
        }
        result
    }

    #[test]
    fn options_from_lsp_value_uses_ss13_defaults() {
        let opts = FormatOptions::from_lsp_value(&json!({}));
        assert_eq!(opts.tab_size, 4);
        assert!(!opts.insert_spaces);
        assert!(opts.trim_trailing_whitespace);
        assert!(opts.insert_final_newline);

        let custom = FormatOptions::from_lsp_value(&json!({
            "tabSize": 2,
            "insertSpaces": true,
            "trimTrailingWhitespace": false,
            "insertFinalNewline": false
        }));
        assert_eq!(custom.tab_size, 2);
        assert!(custom.insert_spaces);
        assert!(!custom.trim_trailing_whitespace);
        assert!(!custom.insert_final_newline);
    }

    #[test]
    fn formats_indentation_operators_and_is_idempotent() {
        let src = concat!(
            "/obj/item/gun   \n",
            "    name=\"laser\"  \n",
            "    icon='icons/obj/gun.dmi'\n",
            "    var/ammo=10\n",
            "/obj/item/gun/proc/fire(target,power=5)\n",
            "    .=..()\n",
            "    for(var/i=1;i<5;i++)\n",
            "        if(ammo>=power&&target!=null||power~=1)\n",
            "            ammo-=power\n",
            "            ammo&=~1\n",
            "            world<<\"pew\"\n",
            "            foo(a,b,)\n",
        );
        let opts = FormatOptions::default();
        let edits = format_document(src, opts);
        assert!(!edits.is_empty());
        let formatted = apply_text_edits(src, &edits);
        let expected = concat!(
            "/obj/item/gun\n",
            "\tname = \"laser\"\n",
            "\ticon = 'icons/obj/gun.dmi'\n",
            "\tvar/ammo = 10\n",
            "/obj/item/gun/proc/fire(target, power = 5)\n",
            "\t. = ..()\n",
            "\tfor(var/i = 1; i < 5; i++)\n",
            "\t\tif(ammo >= power && target != null || power ~= 1)\n",
            "\t\t\tammo -= power\n",
            "\t\t\tammo &= ~1\n",
            "\t\t\tworld << \"pew\"\n",
            "\t\t\tfoo(a, b,)\n",
        );
        assert_eq!(formatted, expected);

        // Idempotency: second pass returns empty vec!
        assert!(format_document(&formatted, opts).is_empty());
    }

    #[test]
    fn never_corrupts_dm_paths_special_ops_strings_comments_or_macros() {
        let src = concat!(
            "#define FOO(a,b) ((a)+(b))   \n",
            "#define MULTI(x) \\\n",
            "    do_stuff(x,1)   \n",
            "#warn Do not touch a=b,c!  \n",
            "/datum/example\n",
            "\tvar/list/obj/item/items = /obj/item/foo\n",
            "\tvar/desc = \"hello [foo(a,b)] a==b\"\n",
            "\tvar/raw = @\"raw\\a=b,c\"\n",
            "\tvar/html = {\"\n",
            "    <div>a=b,c</div>   \n",
            "\n",
            "\n",
            "\n",
            "    <span>[bar(1,2)]</span>\n",
            "\"}\n",
            "\tvar/cont = \"part1,a=b\\\n",
            "    part2,c=d\"\n",
            "/* outer /* inner a=b,c */\n",
            " * aligned star a=b,c   \n",
            " */\n",
            "/datum/example/proc/test()\n",
            "\tvar/x := /datum/example::items\n",
            "\tvar/y = x?.len\n",
            "\tvar/z = x?[1]\n",
            "\tvar/w = a->b\n",
            "\tvar/p = .proc/test // a=b,c\n",
            "\tvar/d = 10/2\n",
            "\tvar/neg = -1 + !y + ~z\n",
        );
        let opts = FormatOptions::default();
        let edits = format_document(src, opts);
        let formatted = apply_text_edits(src, &edits);

        // Multiline string internal indentation, trailing spaces, and 3 blank lines preserved verbatim!
        assert!(formatted.contains("    <div>a=b,c</div>   \n\n\n\n    <span>[bar(1,2)]</span>\n\"}"));
        // Continued string untouched
        assert!(formatted.contains("\"part1,a=b\\\n    part2,c=d\""));
        // Interpolation inside string untouched
        assert!(formatted.contains("\"hello [foo(a,b)] a==b\""));
        // Raw string untouched
        assert!(formatted.contains("@\"raw\\a=b,c\""));
        // Preprocessor bodies untouched (trailing spaces trimmed)
        assert!(formatted.contains("#define FOO(a,b) ((a)+(b))\n"));
        assert!(formatted.contains("#define MULTI(x) \\\n    do_stuff(x,1)\n"));
        assert!(formatted.contains("#warn Do not touch a=b,c!\n"));
        // Nested block comment indentation preserved, trailing spaces trimmed
        assert!(formatted.contains("/* outer /* inner a=b,c */\n * aligned star a=b,c\n */"));
        // Special DM operators & paths completely intact
        assert!(formatted.contains("\tvar/x := /datum/example::items\n"));
        assert!(formatted.contains("\tvar/y = x?.len\n"));
        assert!(formatted.contains("\tvar/z = x?[1]\n"));
        assert!(formatted.contains("\tvar/w = a->b\n"));
        assert!(formatted.contains("\tvar/p = .proc/test // a=b,c\n"));
        assert!(formatted.contains("\tvar/d = 10/2\n"));
        assert!(formatted.contains("\tvar/neg = -1 + !y + ~z\n"));

        assert!(format_document(&formatted, opts).is_empty());
    }

    #[test]
    fn honors_dmrun_fmt_off_and_on_directives() {
        let src = concat!(
            "/datum/a\n",
            "    var/x=1\n",
            "    // dmrun-fmt: off\n",
            "    var/untouched=1+2   \n",
            "\n",
            "\n",
            "\n",
            "    foo(a,b)\n",
            "    // dmrun-fmt: on\n",
            "    var/y=2\n",
        );
        let opts = FormatOptions::default();
        let edits = format_document(src, opts);
        let formatted = apply_text_edits(src, &edits);
        let expected = concat!(
            "/datum/a\n",
            "\tvar/x = 1\n",
            "    // dmrun-fmt: off\n",
            "    var/untouched=1+2   \n",
            "\n",
            "\n",
            "\n",
            "    foo(a,b)\n",
            "    // dmrun-fmt: on\n",
            "\tvar/y = 2\n",
        );
        assert_eq!(formatted, expected);
        assert!(format_document(&formatted, opts).is_empty());
    }

    #[test]
    fn collapses_excess_blank_lines_preserves_crlf_and_continuation_alignment() {
        let src = "/datum/a\r\n\tfoo(a,\r\n\t  b,\r\n\t  c)\r\n\r\n\r\n\r\n\r\n\tbar(1,2)";
        let opts = FormatOptions::default();
        let edits = format_document(src, opts);
        let formatted = apply_text_edits(src, &edits);
        let expected = "/datum/a\r\n\tfoo(a,\r\n\t  b,\r\n\t  c)\r\n\r\n\r\n\tbar(1, 2)\r\n";
        assert_eq!(formatted, expected);
        assert!(format_document(&formatted, opts).is_empty());
    }

    #[test]
    fn format_range_only_edits_selected_lines() {
        let src = concat!(
            "/datum/a\n",
            "    var/a=1\n",
            "    var/b=2\n",
            "    var/c=3\n",
        );
        let opts = FormatOptions::default();
        let edits = format_range(src, 1, 2, opts);
        let formatted = apply_text_edits(src, &edits);
        let expected = concat!(
            "/datum/a\n",
            "\tvar/a = 1\n",
            "\tvar/b = 2\n",
            "    var/c=3\n",
        );
        assert_eq!(formatted, expected);
        assert!(format_range(&formatted, 1, 2, opts).is_empty());
    }

    #[test]
    fn insert_spaces_mode_converts_tabs_to_spaces() {
        let src = "/datum/a\n\tvar/x=1\n\t\tfoo(a,b)\n";
        let opts = FormatOptions {
            tab_size: 2,
            insert_spaces: true,
            trim_trailing_whitespace: true,
            insert_final_newline: true,
        };
        let edits = format_document(src, opts);
        let formatted = apply_text_edits(src, &edits);
        assert_eq!(formatted, "/datum/a\n  var/x = 1\n    foo(a, b)\n");
        assert!(format_document(&formatted, opts).is_empty());
    }

    #[test]
    fn handles_unicode_utf16_and_eof_blank_line_collapsing() {
        let src = "/datum/cn\n    var/name=\"你好🚀\"   \n    var/x=1\n\n\n\n   ";
        let opts = FormatOptions::default();
        let edits = format_document(src, opts);
        let formatted = apply_text_edits(src, &edits);
        assert_eq!(formatted, "/datum/cn\n\tvar/name = \"你好🚀\"\n\tvar/x = 1\n\n\n");
        assert!(format_document(&formatted, opts).is_empty());

        // Raw custom-delimited multiline string `@(END)...END` must stay untouched.
        let raw_delim = "/datum/raw\n\tvar/s = @(END)\n    a=b,c   \n\n\n\nEND\n    var/y=2\n";
        let edits2 = format_document(raw_delim, opts);
        let formatted2 = apply_text_edits(raw_delim, &edits2);
        assert_eq!(
            formatted2,
            "/datum/raw\n\tvar/s = @(END)\n    a=b,c   \n\n\n\nEND\n\tvar/y = 2\n"
        );
        assert!(format_document(&formatted2, opts).is_empty());
    }

    #[test]
    fn preserves_define_multiline_js_html_and_css_strings_verbatim() {
        let src = concat!(
            "#define js_byjax {\"\n",
            "function fn(){\n",
            "    if(typeof(parent) !== 'undefined' && parent != null){\n",
            "        return <html><head></head></html>;\n",
            "    }\n",
            "}\n",
            "\"}\n",
            "#define DEFAULT_CSS @{\"\n",
            "@font-face { font-family: 'foo'; }\n",
            "\"}\n",
            "/datum/after\n",
            "    var/x=1\n",
        );
        let opts = FormatOptions::default();
        let edits = format_document(src, opts);
        let formatted = apply_text_edits(src, &edits);
        assert!(
            formatted.contains("if(typeof(parent) !== 'undefined' && parent != null){"),
            "JS inside #define multiline string must stay verbatim:\n{formatted}"
        );
        assert!(
            formatted.contains("<html><head></head></html>"),
            "HTML inside #define multiline string must stay verbatim:\n{formatted}"
        );
        assert!(
            formatted.contains("@font-face { font-family: 'foo'; }"),
            "CSS inside #define raw string must stay verbatim:\n{formatted}"
        );
        assert!(
            formatted.ends_with("/datum/after\n\tvar/x = 1\n"),
            "normal DM after #define multiline string should still format:\n{formatted}"
        );
        assert!(format_document(&formatted, opts).is_empty());
    }
}
