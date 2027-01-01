//! Exact BYOND `screen_loc` parser, secondary-map detector, and click coordinate formatter.
//!
//! Coordinates are returned in bottom-left logical pixels (`+Y` up) for a standard
//! 32×32 logical tile grid (`TILE_SIZE_PX = 32.0`).

/// Standard BYOND logical tile size in pixels.
pub const TILE_SIZE_PX: f32 = 32.0;

/// Maximum number of expanded tiles returned for a single `screen_loc` range (`A to B`),
/// guarding against pathological full-map spans.
const MAX_SCREEN_POSITIONS: usize = 4096;

const SCREEN_KEYWORDS: [&str; 18] = [
    "TOPLEFT",
    "TOPRIGHT",
    "BOTTOMLEFT",
    "BOTTOMRIGHT",
    "NORTHWEST",
    "NORTHEAST",
    "SOUTHWEST",
    "SOUTHEAST",
    "CENTER",
    "MIDDLE",
    "BOTTOM",
    "NORTH",
    "SOUTH",
    "RIGHT",
    "WEST",
    "EAST",
    "LEFT",
    "TOP",
];

const EDGE_ALIGNMENT_KEYWORDS: [&str; 9] = [
    "TOPLEFT",
    "TOPRIGHT",
    "BOTTOMLEFT",
    "BOTTOMRIGHT",
    "BOTTOM",
    "MIDDLE",
    "RIGHT",
    "LEFT",
    "TOP",
];

/// Returns `true` when `loc` uses any BYOND edge-alignment keyword (`LEFT`, `RIGHT`,
/// `TOP`, `BOTTOM`, `MIDDLE`, `TOPLEFT`, `TOPRIGHT`, `BOTTOMLEFT`, `BOTTOMRIGHT`) whose
/// pixel placement depends on the rendered icon's `(width, height)`.
pub fn screen_loc_uses_edge_alignment(loc: &str) -> bool {
    let trimmed = loc.trim();
    if trimmed.is_empty() {
        return false;
    }
    for raw_piece in trimmed.split(';') {
        let piece = raw_piece.trim();
        if piece.is_empty() {
            continue;
        }
        let effective = match classify_map_prefix(piece) {
            MapPrefix::Secondary => continue,
            MapPrefix::Primary(rest) => rest,
            MapPrefix::None => piece,
        };
        let (part_a, part_b) = split_screen_range(effective);
        for part in [Some(part_a), part_b].into_iter().flatten() {
            for axis in part.split(',') {
                let up = axis.trim().to_ascii_uppercase();
                if starts_with_word(&up, &EDGE_ALIGNMENT_KEYWORDS) {
                    return true;
                }
            }
        }
    }
    false
}

/// Parse a BYOND `screen_loc` string into ALL bottom-left logical pixel positions it occupies
/// on the primary map viewport (`cols × rows` tiles), using the default 32×32 icon size.
///
/// Semantics match BYOND 516 & `client/src/view.ts::screenPositions`:
/// - Skips secondary map targets (`"mapid:1,1"` where the prefix is not a BYOND directional
///   keyword or the primary `map` / `*.map` control).
/// - Splits `;`-separated coordinate lists.
/// - Expands `"A to B"` inclusive tile ranges (e.g. `"WEST,SOUTH to EAST,NORTH"`, `"1,1 to 15,15"`).
/// - Resolves swapped axis keywords (`"NORTH-0,1"`, `"SOUTH:6,CENTER-3"`), percentage offsets
///   (`"BOTTOM,LEFT+50%"`, `"WEST+50%"`), single `"CENTER"` / `"MIDDLE"`, and corner keywords.
pub fn parse_screen_positions(loc: &str, cols: i32, rows: i32) -> Vec<[f32; 2]> {
    parse_screen_positions_for_icon(loc, cols, rows, TILE_SIZE_PX, TILE_SIZE_PX)
}

/// Parse a BYOND `screen_loc` string into ALL bottom-left logical pixel positions it occupies
/// on the primary map viewport (`cols × rows` tiles) for an object whose icon measures
/// `(icon_w, icon_h)` pixels.
///
/// Per the BYOND DM reference, edge-alignment keywords (`LEFT`, `RIGHT`, `TOP`, `BOTTOM`,
/// `MIDDLE`, and `TOPLEFT`/`TOPRIGHT`/`BOTTOMLEFT`/`BOTTOMRIGHT`) align the icon inside
/// `(view_px - icon_dim)` and scale `%` offsets against that available span, whereas grid
/// keywords (`WEST`, `EAST`, `NORTH`, `SOUTH`, `CENTER`, numeric tiles, and bare `%`) ignore
/// icon size and operate on the 32px tile grid (`(span - 1) * 32`).
pub fn parse_screen_positions_for_icon(
    loc: &str,
    cols: i32,
    rows: i32,
    icon_w: f32,
    icon_h: f32,
) -> Vec<[f32; 2]> {
    let mut out = Vec::new();
    let trimmed = loc.trim();
    if trimmed.is_empty() {
        return out;
    }

    for raw_piece in trimmed.split(';') {
        let piece = raw_piece.trim();
        if piece.is_empty() {
            continue;
        }
        // Skip secondary map prefixes (`"character_preview_1:1,1"`, `"lobby_map:CENTER"`),
        // while stripping an explicit primary `"map:"` or `"mapwindow.map:"` prefix.
        let effective = match classify_map_prefix(piece) {
            MapPrefix::Secondary => continue,
            MapPrefix::Primary(rest) => rest,
            MapPrefix::None => piece,
        };

        // Case-insensitive `" to "` range split.
        let (part_a, part_b) = split_screen_range(effective);
        let Some(p1) = parse_screen_point(part_a, cols, rows, icon_w, icon_h) else {
            continue;
        };
        let Some(p2) = part_b.and_then(|b| parse_screen_point(b, cols, rows, icon_w, icon_h))
        else {
            out.push(p1);
            continue;
        };

        let min_x = p1[0].min(p2[0]);
        let max_x = p1[0].max(p2[0]);
        let min_y = p1[1].min(p2[1]);
        let max_y = p1[1].max(p2[1]);
        let mut y = min_y;
        while y <= max_y + 0.5 && out.len() < MAX_SCREEN_POSITIONS {
            let mut x = min_x;
            while x <= max_x + 0.5 && out.len() < MAX_SCREEN_POSITIONS {
                out.push([x, y]);
                x += TILE_SIZE_PX;
            }
            y += TILE_SIZE_PX;
        }
    }
    out
}

/// Parse a BYOND `screen_loc` string into its first bottom-left logical pixel coordinate
/// for a viewport of `cols × rows` tiles (default 32×32 icon size).
pub fn parse_screen_loc(loc: &str, cols: i32, rows: i32) -> Option<[f32; 2]> {
    parse_screen_positions(loc, cols, rows).into_iter().next()
}

/// Parse a BYOND `screen_loc` string into its first bottom-left logical pixel coordinate
/// for an object whose icon measures `(icon_w, icon_h)` pixels.
pub fn parse_screen_loc_for_icon(
    loc: &str,
    cols: i32,
    rows: i32,
    icon_w: f32,
    icon_h: f32,
) -> Option<[f32; 2]> {
    parse_screen_positions_for_icon(loc, cols, rows, icon_w, icon_h)
        .into_iter()
        .next()
}

/// Returns `true` when every piece of `spec` targets a secondary map control (e.g. Nova's
/// `"character_preview_map:CENTER"` or `"character_preview_[0x2001234]:1,1"`) rather than
/// the main map viewport.
pub fn is_secondary_map_screen_loc(spec: &str) -> bool {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed
        .split(';')
        .all(|piece| matches!(classify_map_prefix(piece.trim()), MapPrefix::Secondary))
}

/// Format a BYOND click `screen-loc` parameter (`"tileX:pxX,tileY:pxY"`, 1-based tile & pixel)
/// from logical bottom-left map coordinates using the standard 32px BYOND tile size.
pub fn format_click_screen_loc(cursor_x: f32, cursor_y: f32) -> String {
    format_click_screen_loc_with_tile(cursor_x, cursor_y, TILE_SIZE_PX)
}

/// Format a BYOND click `screen-loc` parameter (`"tileX:pxX,tileY:pxY"`) for a custom tile size.
pub fn format_click_screen_loc_with_tile(cursor_x: f32, cursor_y: f32, tile_px: f32) -> String {
    let tile = if tile_px.is_finite() && tile_px > 0.0 {
        tile_px
    } else {
        TILE_SIZE_PX
    };
    let tx = (cursor_x / tile).floor() as i32 + 1;
    let px = cursor_x.rem_euclid(tile).floor() as i32 + 1;
    let ty = (cursor_y / tile).floor() as i32 + 1;
    let py = cursor_y.rem_euclid(tile).floor() as i32 + 1;
    format!("{tx}:{px},{ty}:{py}")
}

enum MapPrefix<'a> {
    None,
    Primary(&'a str),
    Secondary,
}

fn classify_map_prefix(piece: &str) -> MapPrefix<'_> {
    let Some((prefix, rest)) = piece.split_once(':') else {
        return MapPrefix::None;
    };
    let p = prefix.trim();
    let rest = rest.trim();
    if p.is_empty() || rest.is_empty() {
        return MapPrefix::None;
    }
    let first = p.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return MapPrefix::None;
    }
    if !p
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'[' | b']'))
    {
        return MapPrefix::None;
    }
    let up = p.to_ascii_uppercase();
    if is_screen_keyword_prefix(&up) {
        return MapPrefix::None;
    }
    if up == "MAP" || up.ends_with(".MAP") {
        return MapPrefix::Primary(rest);
    }
    MapPrefix::Secondary
}

fn is_screen_keyword_prefix(up: &str) -> bool {
    SCREEN_KEYWORDS.iter().any(|kw| {
        up == *kw
            || up
                .strip_prefix(kw)
                .is_some_and(|r| r.starts_with('+') || r.starts_with('-') || r.starts_with(' '))
    })
}

fn split_screen_range(piece: &str) -> (&str, Option<&str>) {
    let lower = piece.to_ascii_lowercase();
    if let Some(pos) = lower.find(" to ") {
        let a = piece[..pos].trim();
        let b = piece[pos + 4..].trim();
        if !b.is_empty() {
            return (a, Some(b));
        }
    }
    (piece, None)
}

fn expand_single_token_point(trimmed: &str) -> Option<(String, &'static str)> {
    let up = trimmed.to_ascii_uppercase();
    if starts_with_word(&up, &["CENTER"]) {
        return Some((trimmed.to_string(), "CENTER"));
    }
    if starts_with_word(&up, &["MIDDLE"]) {
        return Some((trimmed.to_string(), "MIDDLE"));
    }
    const CORNERS: [(&str, &str, &str); 8] = [
        ("TOPLEFT", "LEFT", "TOP"),
        ("TOPRIGHT", "RIGHT", "TOP"),
        ("BOTTOMLEFT", "LEFT", "BOTTOM"),
        ("BOTTOMRIGHT", "RIGHT", "BOTTOM"),
        ("NORTHWEST", "WEST", "NORTH"),
        ("NORTHEAST", "EAST", "NORTH"),
        ("SOUTHWEST", "WEST", "SOUTH"),
        ("SOUTHEAST", "EAST", "SOUTH"),
    ];
    for (kw, x_kw, y_kw) in CORNERS {
        if starts_with_word(&up, &[kw]) {
            let rest = &trimmed[kw.len()..];
            if rest.trim().is_empty() {
                return Some((x_kw.to_string(), y_kw));
            }
            return Some((format!("{x_kw}{rest}"), y_kw));
        }
    }
    None
}

fn parse_screen_point(
    part: &str,
    view_cols: i32,
    view_rows: i32,
    icon_w: f32,
    icon_h: f32,
) -> Option<[f32; 2]> {
    let trimmed = part.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded: Option<(String, &'static str)>;
    let (mut raw_x, mut raw_y) = match trimmed.split_once(',') {
        Some((a, b)) => (a.trim(), b.trim()),
        None => {
            expanded = expand_single_token_point(trimmed);
            let (ex, ey) = expanded.as_ref()?;
            (ex.as_str(), *ey)
        }
    };

    // BYOND resolves axes from directional keywords: `"NORTH-0,1"` or `"SOUTH:6,CENTER-3"` is `(y, x)`.
    let x_up = raw_x.to_ascii_uppercase();
    let y_up = raw_y.to_ascii_uppercase();
    let x_is_vert = starts_with_word(&x_up, &["NORTH", "SOUTH", "TOP", "BOTTOM"]);
    let y_is_horiz = starts_with_word(&y_up, &["EAST", "WEST", "LEFT", "RIGHT"]);
    if x_is_vert || y_is_horiz {
        std::mem::swap(&mut raw_x, &mut raw_y);
    }

    let x = parse_screen_axis(raw_x, view_cols, true, icon_w)?;
    let y = parse_screen_axis(raw_y, view_rows, false, icon_h)?;
    Some([x, y])
}

fn starts_with_word(up: &str, words: &[&str]) -> bool {
    words.iter().any(|w| {
        up.strip_prefix(w)
            .is_some_and(|r| r.is_empty() || !r.as_bytes()[0].is_ascii_alphabetic())
    })
}

/// Parse one or more chained signed numeric terms (`"+-1"`, `"--1"`, `"-2-1"`, `"-2+0.5"`, `"3:-4"`).
///
/// Matches BYOND's `screen_loc` offset grammar (and `client/src/view.ts::parseSignedSum`):
/// - Each term may carry 1..=2 leading signs (`+`/`-`) separated by optional whitespace
///   (e.g. `CENTER+-1` from `"CENTER+[x_off]"` with `x_off = -1`, `CENTER--1`, `NORTH-2-1`).
/// - When `require_leading_sign` is `true` (offsets following a keyword anchor), the first term
///   must start with at least one explicit `+`/`-` so `"CENTER1"` is rejected.
/// - Every subsequent term must start with at least one explicit `+`/`-` so `"1 2"` is rejected.
fn parse_signed_sum(input: &str, require_leading_sign: bool) -> Option<f32> {
    let (tile_sum, pct_sum, _) = parse_signed_axis_terms(input, require_leading_sign, false)?;
    debug_assert_eq!(pct_sum, 0.0);
    Some(tile_sum)
}

/// Parse chained signed terms where individual terms may optionally end in `%` when `allow_pct`
/// is `true`. Returns `(tile_sum, pct_fraction_sum, first_term_was_pct)`.
fn parse_signed_axis_terms(
    input: &str,
    require_leading_sign: bool,
    allow_pct: bool,
) -> Option<(f32, f32, bool)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == len {
        return None;
    }

    let mut tile_total = 0.0_f32;
    let mut pct_total = 0.0_f32;
    let mut first_is_pct = false;
    let mut term_idx = 0usize;
    while i < len {
        let mut sign = 1.0_f32;
        let mut sign_count = 0usize;
        while i < len && matches!(bytes[i], b'+' | b'-') {
            if bytes[i] == b'-' {
                sign = -sign;
            }
            sign_count += 1;
            if sign_count > 2 {
                return None;
            }
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        }
        if (term_idx == 0 && require_leading_sign && sign_count == 0)
            || (term_idx > 0 && sign_count == 0)
        {
            return None;
        }

        let num_start = i;
        let mut digits = 0usize;
        let mut saw_dot = false;
        while i < len {
            let b = bytes[i];
            if b.is_ascii_digit() {
                digits += 1;
                i += 1;
            } else if b == b'.' && !saw_dot {
                saw_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        if digits == 0 {
            return None;
        }
        let num = input[num_start..i].parse::<f32>().ok()?;
        if !num.is_finite() {
            return None;
        }
        let is_pct = if allow_pct && i < len && bytes[i] == b'%' {
            i += 1;
            true
        } else {
            false
        };
        if is_pct {
            if term_idx == 0 {
                first_is_pct = true;
            }
            pct_total += sign * (num * 0.01);
        } else {
            tile_total += sign * num;
        }
        term_idx += 1;

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }

    (term_idx > 0).then_some((tile_total, pct_total, first_is_pct))
}

fn parse_screen_axis(part: &str, span_tiles: i32, is_x: bool, icon_dim: f32) -> Option<f32> {
    let (tile_expr, px) = match part.split_once(':') {
        Some((t, p)) => {
            if p.contains(':') {
                return None;
            }
            (t.trim(), parse_signed_sum(p, false)?)
        }
        None => (part.trim(), 0.0),
    };
    if tile_expr.is_empty() {
        return None;
    }

    let eff_icon = if icon_dim.is_finite() && icon_dim > 0.0 {
        icon_dim
    } else {
        TILE_SIZE_PX
    };
    let grid_span = (span_tiles as f32 - 1.0) * TILE_SIZE_PX;
    let edge_span = (span_tiles as f32) * TILE_SIZE_PX - eff_icon;

    let upper = tile_expr.to_ascii_uppercase();
    // `(base_px, pct_span_px, rest_after_keyword)`
    let anchor: Option<(f32, f32, &str)> = if starts_with_word(&upper, &["CENTER"]) {
        Some((grid_span * 0.5, grid_span, &tile_expr[6..]))
    } else if starts_with_word(&upper, &["MIDDLE"]) {
        Some((edge_span * 0.5, edge_span, &tile_expr[6..]))
    } else if is_x && starts_with_word(&upper, &["WEST"]) {
        Some((0.0, grid_span, &tile_expr[4..]))
    } else if is_x && starts_with_word(&upper, &["LEFT"]) {
        Some((0.0, edge_span, &tile_expr[4..]))
    } else if is_x && starts_with_word(&upper, &["EAST"]) {
        Some((grid_span, grid_span, &tile_expr[4..]))
    } else if is_x && starts_with_word(&upper, &["RIGHT"]) {
        Some((edge_span, edge_span, &tile_expr[5..]))
    } else if !is_x && starts_with_word(&upper, &["SOUTH"]) {
        Some((0.0, grid_span, &tile_expr[5..]))
    } else if !is_x && starts_with_word(&upper, &["BOTTOM"]) {
        Some((0.0, edge_span, &tile_expr[6..]))
    } else if !is_x && starts_with_word(&upper, &["NORTH"]) {
        Some((grid_span, grid_span, &tile_expr[5..]))
    } else if !is_x && starts_with_word(&upper, &["TOP"]) {
        Some((edge_span, edge_span, &tile_expr[3..]))
    } else {
        None
    };

    let total_px = if let Some((base_px, pct_span, rest)) = anchor {
        let rest_trimmed = rest.trim();
        if rest_trimmed.is_empty() {
            base_px + px
        } else {
            let (tile_off, pct_off, _) = parse_signed_axis_terms(rest_trimmed, true, true)?;
            base_px + tile_off * TILE_SIZE_PX + pct_off * pct_span + px
        }
    } else {
        let (tile_sum, pct_sum, first_is_pct) = parse_signed_axis_terms(tile_expr, false, true)?;
        if first_is_pct {
            tile_sum * TILE_SIZE_PX + pct_sum * grid_span + px
        } else {
            (tile_sum - 1.0) * TILE_SIZE_PX + pct_sum * grid_span + px
        }
    };
    let res = total_px.round();
    Some(if res == 0.0 { 0.0 } else { res })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keywords_swapped_axes_and_pixel_offsets() {
        assert_eq!(parse_screen_positions("NORTH-0,1", 21, 15), vec![[0.0, 448.0]]);
        assert_eq!(
            parse_screen_positions("SOUTH:6,CENTER-3", 15, 15),
            vec![[128.0, 6.0]]
        );
        assert_eq!(parse_screen_positions("CENTER", 15, 15), vec![[224.0, 224.0]]);
        assert_eq!(
            parse_screen_positions("WEST+1:4,SOUTH+2:8", 15, 15),
            vec![[36.0, 72.0]]
        );
        assert_eq!(
            parse_screen_positions("CENTER - 1, TOP - 1", 15, 15),
            vec![[192.0, 416.0]]
        );
    }

    #[test]
    fn parses_chained_and_double_signed_offsets() {
        // Nova/tg right-hand HUD slot: ui_hand_position(2) -> "CENTER+-1:16,SOUTH+0:5"
        assert_eq!(
            parse_screen_positions("CENTER+-1:16,SOUTH+0:5", 15, 15),
            vec![[208.0, 5.0]]
        );
        // Left-hand HUD slot: ui_hand_position(1) -> "CENTER+0:16,SOUTH+0:5"
        assert_eq!(
            parse_screen_positions("CENTER+0:16,SOUTH+0:5", 15, 15),
            vec![[240.0, 5.0]]
        );
        // Double-minus sign folding: CENTER--1:16 == CENTER+1:16
        assert_eq!(
            parse_screen_positions("CENTER--1:16,SOUTH+0:5", 15, 15),
            vec![[272.0, 5.0]]
        );
        // Multi-term chained offset: ui_perk_position(2) -> "WEST+0.5:12,NORTH-2-1:20"
        assert_eq!(
            parse_screen_positions("WEST+0.5:12,NORTH-2-1:20", 15, 15),
            vec![[28.0, 372.0]]
        );
        // Mixed chained signs & fractional offsets
        assert_eq!(
            parse_screen_positions("CENTER+-1+0.5:16,NORTH-2+0.5:20", 15, 15),
            vec![[224.0, 420.0]]
        );
        assert_eq!(
            parse_screen_positions("CENTER + -1 + 0.5 : 16, NORTH - 2 - 1 : 20", 15, 15),
            vec![[224.0, 372.0]]
        );
        // Single-token CENTER with chained offsets
        assert_eq!(
            parse_screen_positions("CENTER+-1:16", 15, 15),
            vec![[208.0, 224.0]]
        );
        assert_eq!(
            parse_screen_positions("CENTER-2-1:4", 15, 15),
            vec![[132.0, 224.0]]
        );
        // Double-signed pixel offset (e.g. NORTH+0:--6 from action_group)
        assert_eq!(
            parse_screen_positions("WEST+0:6,NORTH+0:--6", 15, 15),
            vec![[6.0, 454.0]]
        );
        // Numeric base with chained offsets and negative pixel offset
        assert_eq!(
            parse_screen_positions("3+1-0.5:-4,2-1:8", 15, 15),
            vec![[76.0, 8.0]]
        );
    }

    #[test]
    fn rejects_malformed_screen_loc_axes() {
        assert!(parse_screen_positions("CENTER1,SOUTH", 15, 15).is_empty());
        assert!(parse_screen_positions("CENTER+-,SOUTH", 15, 15).is_empty());
        assert!(parse_screen_positions("CENTER---1,SOUTH", 15, 15).is_empty());
        assert!(parse_screen_positions("CENTER+1 2,SOUTH", 15, 15).is_empty());
        assert!(parse_screen_positions("CENTER:abc,SOUTH", 15, 15).is_empty());
        assert!(parse_screen_positions("CENTER:,SOUTH", 15, 15).is_empty());
        assert!(parse_screen_positions("CENTER:1:2,SOUTH", 15, 15).is_empty());
        assert!(parse_screen_positions("CENTERED,SOUTH", 15, 15).is_empty());
        assert!(parse_screen_positions("CENTERED", 15, 15).is_empty());
    }

    #[test]
    fn expands_ranges_and_semicolon_lists() {
        let range = parse_screen_positions("1,1 to 3,2", 15, 15);
        assert_eq!(range.len(), 6);
        assert_eq!(range[0], [0.0, 0.0]);
        assert_eq!(range[5], [64.0, 32.0]);

        let multi = parse_screen_positions("1,1;EAST,NORTH", 15, 15);
        assert_eq!(multi, vec![[0.0, 0.0], [448.0, 448.0]]);
    }

    #[test]
    fn expands_wide_29x17_fullscreen_range_without_truncating_top_rows() {
        let positions = parse_screen_positions("WEST,SOUTH to EAST,NORTH", 29, 17);
        assert_eq!(positions.len(), 29 * 17);
        assert_eq!(positions.first(), Some(&[0.0, 0.0]));
        assert_eq!(positions.last(), Some(&[(29 - 1) as f32 * TILE_SIZE_PX, (17 - 1) as f32 * TILE_SIZE_PX]));

        // Pathological spans are still capped at MAX_SCREEN_POSITIONS (4096).
        let capped = parse_screen_positions("WEST,SOUTH to EAST,NORTH", 100, 100);
        assert_eq!(capped.len(), MAX_SCREEN_POSITIONS);
    }

    #[test]
    fn distinguishes_primary_and_secondary_maps() {
        assert!(is_secondary_map_screen_loc("character_preview_1:1,1"));
        assert!(is_secondary_map_screen_loc("character_preview_[0x2001234]:1,1"));
        assert!(is_secondary_map_screen_loc("lobby_map:CENTER"));
        assert!(!is_secondary_map_screen_loc("map:1,1"));
        assert!(!is_secondary_map_screen_loc("mapwindow.map:CENTER"));
        assert!(!is_secondary_map_screen_loc("SOUTH:6,CENTER-3"));
        assert!(!is_secondary_map_screen_loc("1:8,2:4"));
        assert!(!is_secondary_map_screen_loc(""));

        assert!(parse_screen_positions("character_preview_1:1,1", 15, 15).is_empty());
        assert!(parse_screen_positions("lobby_map:CENTER", 15, 15).is_empty());
        assert_eq!(parse_screen_positions("map:1,1", 15, 15), vec![[0.0, 0.0]]);
        assert_eq!(
            parse_screen_positions("mapwindow.map:CENTER", 15, 15),
            vec![[224.0, 224.0]]
        );
    }

    #[test]
    fn formats_click_screen_loc_1_based() {
        assert_eq!(format_click_screen_loc(0.0, 0.0), "1:1,1:1");
        assert_eq!(format_click_screen_loc(31.9, 32.0), "1:32,2:1");
        assert_eq!(format_click_screen_loc(64.5, 95.2), "3:1,3:32");
    }

    #[test]
    fn parses_percentage_offsets_edge_alignment_and_corners() {
        // TG/TianGuan13 nuke explosion cinematic: 512x512 sprite with "BOTTOM,LEFT+50%"
        assert!(screen_loc_uses_edge_alignment("BOTTOM,LEFT+50%"));
        assert!(!screen_loc_uses_edge_alignment("WEST,SOUTH to EAST,NORTH"));
        assert!(!screen_loc_uses_edge_alignment("CENTER+-1:16,SOUTH+0:5"));
        assert!(!screen_loc_uses_edge_alignment("left_map:1,1"));
        assert!(screen_loc_uses_edge_alignment("map:TOP,LEFT"));

        // 19x15 (608x480) viewport with 512x512 icon -> x = (608 - 512) * 0.5 = 48, y = 0
        assert_eq!(
            parse_screen_positions_for_icon("BOTTOM,LEFT+50%", 19, 15, 512.0, 512.0),
            vec![[48.0, 0.0]]
        );
        // 15x15 (480x480) viewport with 512x512 icon -> x = (480 - 512) * 0.5 = -16, y = 0
        assert_eq!(
            parse_screen_positions_for_icon("BOTTOM,LEFT+50%", 15, 15, 512.0, 512.0),
            vec![[-16.0, 0.0]]
        );
        // Default 32x32 icon: TOP,LEFT -> [0, 448], BOTTOM,LEFT+50% -> [224, 0]
        assert_eq!(parse_screen_positions("TOP,LEFT", 15, 15), vec![[0.0, 448.0]]);
        assert_eq!(parse_screen_positions("BOTTOM,LEFT+50%", 15, 15), vec![[224.0, 0.0]]);

        // Lobby background (151x123) at "TOP,CENTER:-61" on 15x15: y = 480 - 123 = 357
        assert_eq!(
            parse_screen_positions_for_icon("TOP,CENTER:-61", 15, 15, 151.0, 123.0),
            vec![[163.0, 357.0]]
        );

        // RIGHT / LEFT+100% / MIDDLE with 64x48 icon on 15x15 (480x480)
        assert_eq!(
            parse_screen_positions_for_icon("RIGHT,TOP", 15, 15, 64.0, 48.0),
            vec![[416.0, 432.0]]
        );
        assert_eq!(
            parse_screen_positions_for_icon("LEFT+100%,BOTTOM+100%", 15, 15, 64.0, 48.0),
            vec![[416.0, 432.0]]
        );
        assert_eq!(
            parse_screen_positions_for_icon("MIDDLE", 15, 15, 64.0, 48.0),
            vec![[208.0, 216.0]]
        );
        assert_eq!(
            parse_screen_positions_for_icon("TOPRIGHT", 15, 15, 64.0, 48.0),
            vec![[416.0, 432.0]]
        );
        assert_eq!(
            parse_screen_positions_for_icon("BOTTOMLEFT", 15, 15, 64.0, 48.0),
            vec![[0.0, 0.0]]
        );
        assert_eq!(
            parse_screen_positions_for_icon("NORTHEAST", 15, 15, 64.0, 48.0),
            vec![[448.0, 448.0]]
        );

        // Grid keywords & bare percentages ignore icon size
        assert_eq!(
            parse_screen_positions_for_icon("WEST+50%,SOUTH+50%", 15, 15, 512.0, 512.0),
            vec![[224.0, 224.0]]
        );
        assert_eq!(
            parse_screen_positions_for_icon("50%,100%", 15, 15, 512.0, 512.0),
            vec![[224.0, 448.0]]
        );
        assert_eq!(
            parse_screen_positions_for_icon("0%,0%", 15, 15, 512.0, 512.0),
            vec![[0.0, 0.0]]
        );

        // Reject malformed percentage expressions
        for bad in [
            "LEFT50%,BOTTOM",
            "LEFT+%,BOTTOM",
            "LEFT+50%%,BOTTOM",
            "50%1,BOTTOM",
            "CENTER:50%,SOUTH",
            "MIDDLEED,SOUTH",
            "TOPLEFTED",
        ] {
            assert!(
                parse_screen_positions(bad, 15, 15).is_empty(),
                "expected malformed screen_loc `{bad}` to be rejected"
            );
        }
    }
}
