use crate::protocol::{WireColor, WireColorEntry};

/// Row-major BYOND 4×5 color matrix (4 input rows × 4 output channels + 1 constant row).
pub type ColorMatrix = [f32; 20];

pub use dmrun_client_core::scene_math::COLOR_IDENTITY;

pub fn parse_hex_color(value: &str) -> Option<Vec<f32>> {
    let raw = value.strip_prefix('#').unwrap_or(value);
    if !matches!(raw.len(), 3 | 4 | 6 | 8) || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let expanded: String = if raw.len() <= 4 {
        raw.chars().flat_map(|c| [c, c]).collect()
    } else {
        raw.to_string()
    };
    let mut out = Vec::with_capacity(expanded.len() / 2);
    for pair in expanded.as_bytes().chunks_exact(2) {
        let s = std::str::from_utf8(pair).ok()?;
        let byte = u8::from_str_radix(s, 16).ok()?;
        out.push(f32::from(byte) / 255.0);
    }
    Some(out)
}

pub fn parse_color(color: &WireColor) -> Option<ColorMatrix> {
    match color {
        WireColor::Hex(s) => {
            let rgba = parse_hex_color(s)?;
            let mut m = COLOR_IDENTITY;
            for (i, &c) in rgba.iter().take(4).enumerate() {
                m[i * 4 + i] = c;
            }
            Some(m)
        }
        WireColor::Matrix(entries) => {
            let mut m = COLOR_IDENTITY;
            if entries.iter().all(|e| matches!(e, WireColorEntry::Num(_))) {
                let nums: Vec<f32> = entries
                    .iter()
                    .map(|e| match e {
                        WireColorEntry::Num(v) => *v,
                        _ => 0.0,
                    })
                    .collect();
                match nums.len() {
                    9..=12 => {
                        for (i, &v) in nums.iter().enumerate() {
                            let row = if i < 9 { i / 3 } else { 4 };
                            let col = i % 3;
                            m[row * 4 + col] = v;
                        }
                        Some(m)
                    }
                    16..=20 => {
                        for (i, &v) in nums.iter().enumerate() {
                            m[i] = v;
                        }
                        Some(m)
                    }
                    _ => None,
                }
            } else if (3..=5).contains(&entries.len()) {
                let mut parsed: Vec<Option<Vec<f32>>> = Vec::with_capacity(entries.len());
                let mut has_alpha = false;
                for entry in entries {
                    match entry {
                        WireColorEntry::Null => parsed.push(None),
                        WireColorEntry::Str(s) => {
                            let rgba = parse_hex_color(s)?;
                            if rgba.len() == 4 {
                                has_alpha = true;
                            }
                            parsed.push(Some(rgba));
                        }
                        WireColorEntry::Num(_) => return None,
                    }
                }
                if parsed.len() == 4 && !has_alpha {
                    // 4 RGB strings without alpha: 3x3 RGB matrix + constant RGB offset row;
                    // row 3 (alpha) remains identity [0, 0, 0, 1].
                    for (row, rgba) in parsed[..3].iter().enumerate() {
                        if let Some(rgba) = rgba {
                            for col in 0..3 {
                                m[row * 4 + col] = rgba[col];
                            }
                            m[row * 4 + 3] = 0.0;
                        }
                    }
                    if let Some(offset) = &parsed[3] {
                        for col in 0..3 {
                            m[16 + col] = offset[col];
                        }
                        m[19] = 0.0;
                    }
                } else {
                    for (row, rgba) in parsed.iter().enumerate() {
                        if let Some(rgba) = rgba {
                            for col in 0..4 {
                                m[row * 4 + col] = rgba.get(col).copied().unwrap_or(0.0);
                            }
                        }
                    }
                }
                Some(m)
            } else {
                None
            }
        }
    }
}

/// Compose a chain of color matrices sequentially (`first`, then `second`, ...).
pub fn compose_color_matrices(matrices: &[ColorMatrix]) -> ColorMatrix {
    let mut acc = COLOR_IDENTITY;
    for next in matrices {
        let prev = acc;
        let mut out = [0.0f32; 20];
        for r in 0..4 {
            for c in 0..4 {
                out[r * 4 + c] = prev[r * 4] * next[c]
                    + prev[r * 4 + 1] * next[4 + c]
                    + prev[r * 4 + 2] * next[8 + c]
                    + prev[r * 4 + 3] * next[12 + c];
            }
        }
        for c in 0..4 {
            out[16 + c] = prev[16] * next[c]
                + prev[17] * next[4 + c]
                + prev[18] * next[8 + c]
                + prev[19] * next[12 + c]
                + next[16 + c];
        }
        acc = out;
    }
    acc
}

/// Apply a BYOND color matrix to a single straight-alpha RGBA8 pixel.
pub fn apply_color_matrix_rgba(px: &mut [u8; 4], m: &ColorMatrix) {
    apply_color_chain_rgba(px, std::slice::from_ref(m));
}

/// Clamp every straight-alpha stage, retaining invisible RGB until final quantization.
pub fn apply_color_chain_rgba(px: &mut [u8; 4], matrices: &[ColorMatrix]) {
    let rgba = px.map(|v| f32::from(v) / 255.);
    *px = dmrun_client_core::scene_math::apply_color_matrix_chain(rgba, matrices, true)
        .map(|v| (v * 255.).round() as u8);
}

#[test]
fn cutoff_stages_cannot_be_folded() {
    let mut low = COLOR_IDENTITY;
    let mut high = COLOR_IDENTITY;
    low[16] = -0.2;
    high[16] = 0.2;
    let mut px = [0; 4];
    apply_color_chain_rgba(&mut px, &[low, high]);
    assert_eq!(px, [51, 0, 0, 0]);
}

#[test]
fn four_rgb_string_matrix_preserves_alpha_and_maps_constant_offset() {
    // FB-321: TianGuan13 freon_color_matrix = list("#2E5E69", "#60A2A8", "#A1AFB1", "#000000")
    let freon = WireColor::Matrix(vec![
        WireColorEntry::Str("#2E5E69".into()),
        WireColorEntry::Str("#60A2A8".into()),
        WireColorEntry::Str("#A1AFB1".into()),
        WireColorEntry::Str("#000000".into()),
    ]);
    let m = parse_color(&freon).expect("freon matrix must parse");
    assert_eq!(&m[12..16], &[0.0, 0.0, 0.0, 1.0]);
    assert_eq!(&m[16..20], &[0.0, 0.0, 0.0, 0.0]);
    assert_eq!(m[3], 0.0);
    assert_eq!(m[7], 0.0);
    assert_eq!(m[11], 0.0);
    let mut px = [255, 128, 64, 255];
    apply_color_matrix_rgba(&mut px, &m);
    assert_eq!(px[3], 255);

    // Non-zero constant offset in 4-RGB-string matrix writes m[16..19].
    let with_offset = WireColor::Matrix(vec![
        WireColorEntry::Str("#2E5E69".into()),
        WireColorEntry::Str("#60A2A8".into()),
        WireColorEntry::Str("#A1AFB1".into()),
        WireColorEntry::Str("#102030".into()),
    ]);
    let m_off = parse_color(&with_offset).expect("offset matrix must parse");
    assert_eq!(&m_off[12..16], &[0.0, 0.0, 0.0, 1.0]);
    assert!((m_off[16] - 0x10 as f32 / 255.0).abs() < 1e-6);
    assert!((m_off[17] - 0x20 as f32 / 255.0).abs() < 1e-6);
    assert!((m_off[18] - 0x30 as f32 / 255.0).abs() < 1e-6);
    assert_eq!(m_off[19], 0.0);

    // Null rows in 4-entry RGB list keep rows 0..3 identity and set offset row.
    let null_offset = WireColor::Matrix(vec![
        WireColorEntry::Null,
        WireColorEntry::Null,
        WireColorEntry::Null,
        WireColorEntry::Str("#102030".into()),
    ]);
    let m_null = parse_color(&null_offset).expect("null+offset matrix must parse");
    assert_eq!(&m_null[0..16], &COLOR_IDENTITY[0..16]);
    let mut px_null = [0, 0, 0, 200];
    apply_color_matrix_rgba(&mut px_null, &m_null);
    assert_eq!(px_null, [0x10, 0x20, 0x30, 200]);

    // 4 RGBA strings with explicit alpha still write row 3 (m[12..16]).
    let rgba4 = WireColor::Matrix(vec![
        WireColorEntry::Str("#ff0000ff".into()),
        WireColorEntry::Str("#00ff0000".into()),
        WireColorEntry::Str("#0000ff00".into()),
        WireColorEntry::Str("#00000080".into()),
    ]);
    let m_rgba = parse_color(&rgba4).expect("4-RGBA matrix must parse");
    assert_eq!(m_rgba[3], 1.0);
    assert!((m_rgba[15] - 0x80 as f32 / 255.0).abs() < 1e-6);
    assert_eq!(&m_rgba[16..20], &[0.0, 0.0, 0.0, 0.0]);

    // 3 RGB strings keep col 3 = 0, alpha row identity, and offset row zero.
    let rgb3 = WireColor::Matrix(vec![
        WireColorEntry::Str("#2E5E69".into()),
        WireColorEntry::Null,
        WireColorEntry::Str("#A1AFB1".into()),
    ]);
    let m_rgb3 = parse_color(&rgb3).expect("3-RGB matrix must parse");
    assert_eq!(m_rgb3[3], 0.0);
    assert_eq!(&m_rgb3[4..8], &[0.0, 1.0, 0.0, 0.0]);
    assert_eq!(m_rgb3[11], 0.0);
    assert_eq!(&m_rgb3[12..16], &[0.0, 0.0, 0.0, 1.0]);
    assert_eq!(&m_rgb3[16..20], &[0.0, 0.0, 0.0, 0.0]);
}
