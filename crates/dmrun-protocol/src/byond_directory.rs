//! BYOND Hub live directory feed parsers (Latin-1 / Windows-1252 safe).
//!
//! Supports both official BYOND Hub directory formats:
//! - `live_info` JSON/JS feed:
//!   `https://www.byond.com/games/<hub_path>/?command=live_info&format=json&pager=1`
//! - Classic text feed:
//!   `https://www.byond.com/games/<hub_path>?format=text`

use std::io::Read as _;
use std::time::Duration;

use serde::{Deserialize, Serialize};

const MAX_DIRECTORY_BYTES: usize = 8 * 1024 * 1024;

/// One live world entry advertised on the BYOND Hub directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByondHubWorld {
    pub world_id: String,
    pub hub_path: String,
    pub title: String,
    pub status_html: String,
    pub status_text: String,
    pub byond_url: String,
    pub players: u32,
    pub guests: u32,
    pub total_players: u32,
}

/// Decode BYOND's `ISO-8859-1` / `Windows-1252` HTTP response bytes into valid UTF-8.
///
/// Maps `0x80..=0x9f` via the WHATWG Windows-1252 table (smart quotes, dashes,
/// ellipsis, trademark, euro, etc.) and maps all other bytes directly to their
/// Unicode code points (`0xa0..=0xff` match ISO-8859-1 identically).
pub fn decode_latin1(bytes: &[u8]) -> String {
    const CP1252: [char; 32] = [
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
        '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
        '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
        '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if (0x80..=0x9f).contains(&b) {
            out.push(CP1252[(b - 0x80) as usize]);
        } else {
            out.push(b as char);
        }
    }
    out
}

/// Normalize a BYOND world URL, unwrapping `pager://autologin?url=...` wrappers
/// and ensuring a lowercase `byond://` scheme prefix.
pub fn normalize_byond_url(raw: &str, fallback_world_id: &str) -> String {
    let mut current = raw.trim().to_owned();
    for _ in 0..3 {
        let lower = current.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("pager://") {
            let orig_rest = &current[8..];
            let query = orig_rest
                .split_once('?')
                .map(|(_, q)| q)
                .unwrap_or(rest);
            if let Some(encoded) = query.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                k.eq_ignore_ascii_case("url").then_some(v)
            }) {
                let decoded = dmrun_core::encoding::url_decode(encoded).trim().to_owned();
                if !decoded.is_empty() && decoded != current {
                    current = decoded;
                    continue;
                }
            }
        }
        break;
    }

    if current.is_empty() {
        return if !fallback_world_id.is_empty() {
            format!("byond://BYOND.world.{fallback_world_id}")
        } else {
            String::new()
        };
    }

    let trimmed = current.trim();
    if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("byond://") {
        format!("byond://{}", &trimmed[8..])
    } else if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("byond://{trimmed}")
    }
}

/// Strip HTML markup from BYOND world status strings and decode common entities.
pub fn strip_html_status(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let start = i + 1;
            let mut end = start;
            let mut quote: Option<u8> = None;
            while end < bytes.len() {
                let b = bytes[end];
                if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    break;
                }
                end += 1;
            }
            if end < bytes.len() {
                let tag = html[start..end].trim();
                let tag_name = tag
                    .trim_start_matches('/')
                    .split(|c: char| c.is_ascii_whitespace() || c == '/')
                    .next()
                    .unwrap_or("");
                if matches!(
                    tag_name.to_ascii_lowercase().as_str(),
                    "br" | "p" | "div" | "tr" | "li" | "hr" | "h1" | "h2" | "h3" | "h4"
                ) {
                    out.push(' ');
                }
                i = end + 1;
                continue;
            }
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    let decoded = decode_html_entities(&out);
    let mut clean = String::with_capacity(decoded.len());
    let mut prev_space = true;
    for ch in decoded.chars() {
        if ch.is_whitespace() || ch == '\u{00a0}' {
            if !prev_space {
                clean.push(' ');
                prev_space = true;
            }
        } else if !ch.is_control() {
            clean.push(ch);
            prev_space = false;
        }
    }
    clean.trim().to_owned()
}

fn decode_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|&idx| idx > 0 && idx <= 12) {
            let entity = &after[..semi];
            let replacement = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "ndash" => Some('\u{2013}'),
                "mdash" => Some('\u{2014}'),
                "hellip" => Some('\u{2026}'),
                "copy" => Some('\u{00A9}'),
                "reg" => Some('\u{00AE}'),
                "trade" => Some('\u{2122}'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = replacement {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn extract_title_from_status(status_html: &str, status_text: &str, fallback: &str) -> String {
    // Prefer the first <b>...</b> or <strong>...</strong> heading when non-empty.
    let lower = status_html.to_ascii_lowercase();
    for (open, close) in [("<b", "</b>"), ("<strong", "</strong>")] {
        if let Some(start) = lower.find(open) {
            let after_open = &status_html[start + open.len()..];
            if let Some(gt) = after_open.find('>') {
                let inner_start = start + open.len() + gt + 1;
                if let Some(end_rel) = lower[inner_start..].find(close) {
                    let candidate = strip_html_status(&status_html[inner_start..inner_start + end_rel]);
                    if !candidate.is_empty() {
                        return candidate;
                    }
                }
            }
        }
    }
    // Otherwise use the first line before <br> / newline.
    for sep in ["<br", "<BR", "\r\n", "\n"] {
        if let Some(idx) = status_html.find(sep) {
            let candidate = strip_html_status(&status_html[..idx]);
            if !candidate.is_empty() {
                return candidate;
            }
        }
    }
    if !status_text.is_empty() {
        status_text.to_owned()
    } else {
        fallback.to_owned()
    }
}

fn extract_world_id(raw_id: Option<&str>, byond_url: &str) -> String {
    if let Some(id) = raw_id.map(str::trim).filter(|s| !s.is_empty()) {
        let stripped = id
            .strip_prefix("world/")
            .or_else(|| {
                (id.len() > 12 && id[..12].eq_ignore_ascii_case("byond.world."))
                    .then(|| &id[12..])
            })
            .unwrap_or(id);
        return stripped.to_owned();
    }
    let host = byond_url
        .strip_prefix("byond://")
        .unwrap_or(byond_url)
        .split(['/', '?'])
        .next()
        .unwrap_or("");
    if host.len() > 12 && host[..12].eq_ignore_ascii_case("byond.world.") {
        return host[12..].to_owned();
    }
    host.to_owned()
}

/// Sanitize a JS/JSON object payload from BYOND's `live_info` endpoint into strict JSON:
/// - Strips optional `var live_games = ...;` / `live_games = ...;` wrapper.
/// - Escapes bare ASCII control characters inside quoted strings.
/// - Quotes unquoted JS identifier object keys and removes trailing commas.
fn normalize_live_info_json(text: &str) -> Result<String, String> {
    let mut s = text.trim().trim_start_matches('\u{feff}').trim();
    if let Some(rest) = s.strip_prefix("var ") {
        s = rest.trim_start();
    }
    if !s.starts_with('{') && !s.starts_with('[') {
        if let Some(eq) = s.find('=') {
            let lhs = s[..eq].trim();
            if !lhs.is_empty()
                && lhs
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'$')
            {
                s = s[eq + 1..].trim();
            }
        }
    }
    s = s.trim_end_matches(|c: char| c.is_whitespace() || c == ';').trim();
    if s.is_empty() {
        return Err("empty BYOND live_info payload".to_owned());
    }

    // Pass 1: sanitize control characters inside double-quoted strings, convert
    // single-quoted JS strings if encountered, and quote unquoted object keys.
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 64);
    let mut i = 0;
    let mut expect_key_or_close = false;
    let mut stack: Vec<char> = Vec::new();

    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '"' => {
                out.push('"');
                i += 1;
                while i < chars.len() {
                    let c = chars[i];
                    if c == '\\' {
                        out.push('\\');
                        i += 1;
                        if i < chars.len() {
                            let esc = chars[i];
                            match esc {
                                '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u' => out.push(esc),
                                '\'' => {
                                    out.pop();
                                    out.push('\'');
                                }
                                other => {
                                    out.push('\\');
                                    out.push(other);
                                }
                            }
                            i += 1;
                        }
                    } else if c == '"' {
                        out.push('"');
                        i += 1;
                        break;
                    } else if c == '\n' {
                        out.push_str("\\n");
                        i += 1;
                    } else if c == '\r' {
                        out.push_str("\\r");
                        i += 1;
                    } else if c == '\t' {
                        out.push_str("\\t");
                        i += 1;
                    } else if (c as u32) < 0x20 {
                        out.push_str(&format!("\\u{:04x}", c as u32));
                        i += 1;
                    } else {
                        out.push(c);
                        i += 1;
                    }
                }
                expect_key_or_close = false;
            }
            '\'' => {
                out.push('"');
                i += 1;
                while i < chars.len() {
                    let c = chars[i];
                    if c == '\\' {
                        i += 1;
                        if i < chars.len() {
                            let esc = chars[i];
                            match esc {
                                '\'' => out.push('\''),
                                '"' => out.push_str("\\\""),
                                '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u' => {
                                    out.push('\\');
                                    out.push(esc);
                                }
                                other => {
                                    out.push(other);
                                }
                            }
                            i += 1;
                        }
                    } else if c == '\'' {
                        out.push('"');
                        i += 1;
                        break;
                    } else if c == '"' {
                        out.push_str("\\\"");
                        i += 1;
                    } else if c == '\n' {
                        out.push_str("\\n");
                        i += 1;
                    } else if c == '\r' {
                        out.push_str("\\r");
                        i += 1;
                    } else if c == '\t' {
                        out.push_str("\\t");
                        i += 1;
                    } else if (c as u32) < 0x20 {
                        out.push_str(&format!("\\u{:04x}", c as u32));
                        i += 1;
                    } else {
                        out.push(c);
                        i += 1;
                    }
                }
                expect_key_or_close = false;
            }
            '{' => {
                out.push('{');
                stack.push('{');
                expect_key_or_close = true;
                i += 1;
            }
            '[' => {
                out.push('[');
                stack.push('[');
                expect_key_or_close = false;
                i += 1;
            }
            '}' | ']' => {
                // Remove trailing comma immediately before closing delimiter.
                let trimmed_len = out.trim_end().len();
                if out[..trimmed_len].ends_with(',') {
                    out.truncate(trimmed_len - 1);
                }
                out.push(ch);
                stack.pop();
                expect_key_or_close = false;
                i += 1;
            }
            ',' => {
                out.push(',');
                expect_key_or_close = matches!(stack.last(), Some('{'));
                i += 1;
            }
            c if c.is_whitespace() => {
                out.push(c);
                i += 1;
            }
            c if expect_key_or_close && (c.is_ascii_alphabetic() || c == '_' || c == '$') => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$')
                {
                    i += 1;
                }
                let mut look = i;
                while look < chars.len() && chars[look].is_whitespace() {
                    look += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                if look < chars.len() && chars[look] == ':' {
                    out.push('"');
                    out.push_str(&ident);
                    out.push('"');
                } else {
                    out.push_str(&ident);
                }
                expect_key_or_close = false;
            }
            other => {
                out.push(other);
                if other != ':' {
                    expect_key_or_close = false;
                }
                i += 1;
            }
        }
    }
    Ok(out)
}

fn value_as_u32(v: Option<&serde_json::Value>) -> Option<u32> {
    match v? {
        serde_json::Value::Number(n) => n.as_u64().and_then(|u| u32::try_from(u).ok()),
        serde_json::Value::String(s) => s.trim().parse::<u32>().ok(),
        serde_json::Value::Array(arr) => u32::try_from(arr.len()).ok(),
        _ => None,
    }
}

fn value_as_string(v: Option<&serde_json::Value>) -> Option<String> {
    match v? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Parse BYOND's `live_info` JSON/JS feed (`live_games = { hub, count, title, worlds: [...] };`).
///
/// Accepts raw ISO-8859-1 / Windows-1252 HTTP bytes directly without requiring UTF-8.
pub fn parse_byond_live_info(latin1_bytes: &[u8]) -> Result<Vec<ByondHubWorld>, String> {
    let decoded = decode_latin1(latin1_bytes);
    let json_text = normalize_live_info_json(&decoded)?;
    let root: serde_json::Value = serde_json::from_str(&json_text)
        .map_err(|e| format!("failed to parse BYOND live_info JSON: {e}"))?;

    let hub_path = root
        .get("hub")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .trim_matches('/')
        .to_owned();
    let hub_title = root
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();

    let worlds_arr = root
        .get("worlds")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "BYOND live_info payload missing worlds array".to_owned())?;

    let mut out = Vec::with_capacity(worlds_arr.len());
    for entry in worlds_arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let raw_id = value_as_string(obj.get("id"))
            .or_else(|| value_as_string(obj.get("world_id")))
            .or_else(|| value_as_string(obj.get("ref")));
        let raw_url = value_as_string(obj.get("url"))
            .or_else(|| value_as_string(obj.get("byond_url")))
            .or_else(|| value_as_string(obj.get("host")))
            .unwrap_or_default();

        let tentative_id = raw_id.as_deref().unwrap_or("");
        let byond_url = normalize_byond_url(&raw_url, tentative_id);
        let world_id = extract_world_id(raw_id.as_deref(), &byond_url);
        let byond_url = if byond_url.is_empty() && !world_id.is_empty() {
            format!("byond://BYOND.world.{world_id}")
        } else {
            byond_url
        };

        let status_html = value_as_string(obj.get("status")).unwrap_or_default();
        let status_text = strip_html_status(&status_html);
        let explicit_title = value_as_string(obj.get("title"))
            .or_else(|| value_as_string(obj.get("name")))
            .map(|t| strip_html_status(&t))
            .filter(|t| !t.is_empty());
        let title = explicit_title.unwrap_or_else(|| {
            let fallback = if !hub_title.is_empty() {
                hub_title.as_str()
            } else {
                world_id.as_str()
            };
            extract_title_from_status(&status_html, &status_text, fallback)
        });

        let guests = value_as_u32(obj.get("guests")).unwrap_or(0);
        let players = value_as_u32(obj.get("players")).unwrap_or(0);
        let total_players = value_as_u32(obj.get("total_players"))
            .or_else(|| value_as_u32(obj.get("total")))
            .unwrap_or_else(|| players.saturating_add(guests));
        let entry_hub = value_as_string(obj.get("hub"))
            .map(|h| h.trim().trim_matches('/').to_owned())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| hub_path.clone());

        out.push(ByondHubWorld {
            world_id,
            hub_path: entry_hub,
            title,
            status_html,
            status_text,
            byond_url,
            players,
            guests,
            total_players,
        });
    }
    Ok(out)
}

fn unquote_byond_text_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        trimmed.to_owned()
    }
}

fn count_byond_text_players(raw: &str) -> u32 {
    let trimmed = raw.trim();
    if let Ok(n) = trimmed.parse::<u32>() {
        return n;
    }
    let Some(inner) = trimmed
        .strip_prefix("list(")
        .and_then(|s| s.strip_suffix(')'))
    else {
        return 0;
    };
    let inner = inner.trim();
    if inner.is_empty() {
        return 0;
    }
    // Count comma-separated items, respecting quoted strings and escapes.
    let mut count = 1u32;
    let mut in_quote = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quote => escaped = true,
            '"' => in_quote = !in_quote,
            ',' if !in_quote => count = count.saturating_add(1),
            _ => {}
        }
    }
    count
}

/// Parse BYOND's classic `?format=text` hub listing (`world/<id>` sections).
///
/// Accepts raw ISO-8859-1 / Windows-1252 HTTP bytes directly without requiring UTF-8.
pub fn parse_byond_hub_text(latin1_bytes: &[u8], hub_path: &str) -> Vec<ByondHubWorld> {
    let decoded = decode_latin1(latin1_bytes);
    let hub_clean = hub_path.trim().trim_matches('/').to_owned();
    let mut worlds = Vec::new();
    let mut hub_title = String::new();

    #[derive(Default)]
    struct PendingWorld {
        world_id: String,
        url: String,
        title: Option<String>,
        status: String,
        players: u32,
        guests: u32,
        total_players: Option<u32>,
    }

    let flush = |pending: Option<PendingWorld>,
                 worlds: &mut Vec<ByondHubWorld>,
                 hub_clean: &str,
                 hub_title: &str| {
        let Some(p) = pending else { return };
        let byond_url = normalize_byond_url(&p.url, &p.world_id);
        let status_text = strip_html_status(&p.status);
        let title = p
            .title
            .map(|t| strip_html_status(&t))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| {
                let fallback = if !hub_title.is_empty() {
                    hub_title
                } else {
                    p.world_id.as_str()
                };
                extract_title_from_status(&p.status, &status_text, fallback)
            });
        let total_players = p
            .total_players
            .unwrap_or_else(|| p.players.saturating_add(p.guests));
        worlds.push(ByondHubWorld {
            world_id: p.world_id,
            hub_path: hub_clean.to_owned(),
            title,
            status_html: p.status,
            status_text,
            byond_url,
            players: p.players,
            guests: p.guests,
            total_players,
        });
    };

    let mut section = String::new();
    let mut current: Option<PendingWorld> = None;

    for raw_line in decoded.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let indented = line.starts_with('\t') || line.starts_with(' ');
        if !indented && !line.contains('=') {
            flush(current.take(), &mut worlds, &hub_clean, &hub_title);
            section = line.trim().to_owned();
            if let Some(id) = section.strip_prefix("world/") {
                current = Some(PendingWorld {
                    world_id: id.trim().to_owned(),
                    ..PendingWorld::default()
                });
            }
            continue;
        }
        let Some((k, v)) = line.trim().split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();

        if section.eq_ignore_ascii_case("general") {
            if key == "name" || key == "title" {
                let unquoted = unquote_byond_text_value(val);
                if !unquoted.is_empty() {
                    hub_title = unquoted;
                }
            }
            continue;
        }

        let Some(pending) = current.as_mut() else {
            continue;
        };
        match key.as_str() {
            "url" => pending.url = unquote_byond_text_value(val),
            "title" | "name" => pending.title = Some(unquote_byond_text_value(val)),
            "status" => pending.status = unquote_byond_text_value(val),
            "players" => pending.players = count_byond_text_players(val),
            "guests" => {
                pending.guests = unquote_byond_text_value(val).parse::<u32>().unwrap_or(0);
            }
            "total_players" | "total" => {
                pending.total_players = unquote_byond_text_value(val).parse::<u32>().ok();
            }
            _ => {}
        }
    }
    flush(current.take(), &mut worlds, &hub_clean, &hub_title);
    worlds
}

/// Fetch and parse `https://www.byond.com/games/<hub_path>/?command=live_info&format=json&pager=1`.
pub fn fetch_byond_live_info(hub_path: &str, timeout: Duration) -> Result<Vec<ByondHubWorld>, String> {
    let clean = hub_path.trim().trim_matches('/');
    if clean.is_empty() {
        return Err("empty BYOND hub path".to_owned());
    }
    let url = format!("https://www.byond.com/games/{clean}/?command=live_info&format=json&pager=1");
    let bytes = http_get_bytes(&url, timeout)?;
    parse_byond_live_info(&bytes)
}

/// Fetch and parse `https://www.byond.com/games/<hub_path>?format=text`.
pub fn fetch_byond_hub_text(hub_path: &str, timeout: Duration) -> Result<Vec<ByondHubWorld>, String> {
    let clean = hub_path.trim().trim_matches('/');
    if clean.is_empty() {
        return Err("empty BYOND hub path".to_owned());
    }
    let url = format!("https://www.byond.com/games/{clean}?format=text");
    let bytes = http_get_bytes(&url, timeout)?;
    Ok(parse_byond_hub_text(&bytes, clean))
}

fn http_get_bytes(url: &str, timeout: Duration) -> Result<Vec<u8>, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout(timeout)
        .build();
    let resp = agent
        .get(url)
        .set("User-Agent", "DMRun/1.0")
        .call()
        .map_err(|e| format!("BYOND directory request failed: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take((MAX_DIRECTORY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed reading BYOND directory response: {e}"))?;
    if bytes.len() > MAX_DIRECTORY_BYTES {
        return Err("BYOND directory response exceeded size limit".to_owned());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_live_info_handles_latin1_smart_quotes_and_pager_autologin() {
        // Construct raw Latin-1/CP1252 fixture with non-UTF-8 bytes:
        // 0xe9 = 'é', 0xa0 = NBSP, 0x93/0x94 = smart quotes “/”, 0x99 = ™
        let mut raw = Vec::new();
        raw.extend_from_slice(br#"live_games = {"hub":"Exadv1/SpaceStation13","count":2,"title":"Space Station 13","worlds":["#);
        raw.extend_from_slice(br#"{"id":"9876543","url":"pager://autologin?url=byond%3A%2F%2F198.51.100.10%3A7777","status":"<b>Caf"#);
        raw.push(0xe9);
        raw.extend_from_slice(b" ");
        raw.push(0x93);
        raw.extend_from_slice(b"Station");
        raw.push(0x94);
        raw.push(0x99);
        raw.extend_from_slice(br#"</b><br>Map:"#);
        raw.push(0xa0);
        raw.extend_from_slice(br#"Boxstation &amp; Delta","players":42,"guests":3},"#);
        raw.extend_from_slice(br#"{id: 112233, url: 'BYOND.world.112233', title: 'Test &quot;Two&quot;', status: 'Running&#39;s fine', players: ['Alice', 'Bob'], guests: 1,}"#);
        raw.extend_from_slice(br#"]};"#);

        // Verify this fixture is genuinely NOT valid UTF-8.
        assert!(std::str::from_utf8(&raw).is_err());

        let worlds = parse_byond_live_info(&raw).unwrap();
        assert_eq!(worlds.len(), 2);

        let w0 = &worlds[0];
        assert_eq!(w0.world_id, "9876543");
        assert_eq!(w0.hub_path, "Exadv1/SpaceStation13");
        assert_eq!(w0.title, "Café \u{201C}Station\u{201D}\u{2122}");
        assert_eq!(w0.status_text, "Café \u{201C}Station\u{201D}\u{2122} Map: Boxstation & Delta");
        assert_eq!(w0.byond_url, "byond://198.51.100.10:7777");
        assert_eq!(w0.players, 42);
        assert_eq!(w0.guests, 3);
        assert_eq!(w0.total_players, 45);

        let w1 = &worlds[1];
        assert_eq!(w1.world_id, "112233");
        assert_eq!(w1.title, "Test \"Two\"");
        assert_eq!(w1.status_text, "Running's fine");
        assert_eq!(w1.byond_url, "byond://BYOND.world.112233");
        assert_eq!(w1.players, 2);
        assert_eq!(w1.guests, 1);
        assert_eq!(w1.total_players, 3);
    }

    #[test]
    fn parse_hub_text_handles_latin1_world_sections_and_player_lists() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"general\n\tname = \"Space Station 13\"\n\n");
        raw.extend_from_slice(b"world/555001\n");
        raw.extend_from_slice(b"\turl = \"pager://autologin?url=byond%3A%2F%2Fplay.example.org%3A1337\"\n");
        raw.extend_from_slice(b"\tstatus = \"<b>Mon ");
        raw.push(0xe9);
        raw.extend_from_slice(b"toile</b><br>");
        raw.push(0xa0);
        raw.extend_from_slice(b"Round 12");
        raw.push(0x96);
        raw.extend_from_slice(b"Active\"\n");
        raw.extend_from_slice(b"\tplayers = list(\"Alice\",\"Bob, Jr.\",\"Charlie\")\n");
        raw.extend_from_slice(b"\tguests = 2\n\n");
        raw.extend_from_slice(b"world/555002\n");
        raw.extend_from_slice(b"\turl = \"byond://BYOND.world.555002\"\n");
        raw.extend_from_slice(b"\tstatus = \"Quiet Outpost\"\n");
        raw.extend_from_slice(b"\tplayers = list()\n");

        assert!(std::str::from_utf8(&raw).is_err());

        let worlds = parse_byond_hub_text(&raw, "Exadv1/SpaceStation13");
        assert_eq!(worlds.len(), 2);

        let w0 = &worlds[0];
        assert_eq!(w0.world_id, "555001");
        assert_eq!(w0.hub_path, "Exadv1/SpaceStation13");
        assert_eq!(w0.title, "Mon étoile");
        assert_eq!(w0.status_text, "Mon étoile Round 12\u{2013}Active");
        assert_eq!(w0.byond_url, "byond://play.example.org:1337");
        assert_eq!(w0.players, 3);
        assert_eq!(w0.guests, 2);
        assert_eq!(w0.total_players, 5);

        let w1 = &worlds[1];
        assert_eq!(w1.world_id, "555002");
        assert_eq!(w1.title, "Quiet Outpost");
        assert_eq!(w1.byond_url, "byond://BYOND.world.555002");
        assert_eq!(w1.players, 0);
        assert_eq!(w1.guests, 0);
        assert_eq!(w1.total_players, 0);
    }

    #[test]
    fn normalize_byond_url_unwraps_pager_and_preserves_targets() {
        assert_eq!(
            normalize_byond_url("pager://autologin?url=byond%3A%2F%2F1.2.3.4%3A5678&foo=1", ""),
            "byond://1.2.3.4:5678"
        );
        assert_eq!(
            normalize_byond_url("BYOND://BYOND.world.42", ""),
            "byond://BYOND.world.42"
        );
        assert_eq!(normalize_byond_url("", "999"), "byond://BYOND.world.999");
    }
}
