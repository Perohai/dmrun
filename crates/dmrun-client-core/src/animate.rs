//! Pure-Rust BYOND `animate()` runtime shared between Native Rust and Web WASM clients.
//!
//! Faithfully ports `client/src/animate.ts` with zero `serde_json` or `wgpu` dependencies:
//! - All 8 BYOND easing curves (`LINEAR`..`JUMP`) with `EASE_IN` (`64`) / `EASE_OUT` (`128`) flags
//! - Polar-decomposition 2D affine matrix rotation interpolation (`transform_lerp`) for
//!   smooth constant-radius ghost `orbit()` / `SpinAnimation()` rotations
//! - Linear hex color & color-matrix interpolation and `ANIMATION_PARALLEL` relative composition
//! - Native BYOND bridge track modes (`Base`, `Parallel`, `Replace`) and DMRun server tracks,
//!   including infinite loops (`l = -1`), explicit `l = 0` normalized to `1`, and `AnimSlice`.

use std::collections::{HashMap, HashSet};

// ── BYOND Easing Curves ────────────────────────────────────────────────────────

pub const LINEAR_EASING: u32 = 0;
pub const SINE_EASING: u32 = 1;
pub const CIRCULAR_EASING: u32 = 2;
pub const CUBIC_EASING: u32 = 3;
pub const BOUNCE_EASING: u32 = 4;
pub const ELASTIC_EASING: u32 = 5;
pub const BACK_EASING: u32 = 6;
pub const QUAD_EASING: u32 = 7;
pub const JUMP_EASING: u32 = 8;

pub const EASE_IN: u32 = 64;
pub const EASE_OUT: u32 = 128;

// ── BYOND Animation Step Flags ─────────────────────────────────────────────────

pub const ANIMATION_END_NOW: u32 = 1;
pub const ANIMATION_LINEAR_TRANSFORM: u32 = 2;
pub const ANIMATION_PARALLEL: u32 = 4;
pub const ANIMATION_RELATIVE: u32 = 256;
pub const ANIMATION_CONTINUE: u32 = 512;

/// Identity 2D BYOND affine matrix `[a, b, c, d, e, f]` where `x' = ax + by + c`, `y' = dx + ey + f`.
pub const AFFINE_IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];

/// Native BYOND bridge animation track composition mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimTrackMode {
    Base,
    Parallel,
    Replace,
}

impl AnimTrackMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "base" => Some(Self::Base),
            "parallel" => Some(Self::Parallel),
            "replace" => Some(Self::Replace),
            _ => None,
        }
    }
}

/// Typed value inside an animation step's `(key, from, to)` tuple.
#[derive(Debug, Clone, PartialEq)]
pub enum AnimValue {
    Null,
    Num(f32),
    Str(String),
    Vec(Vec<f32>),
    /// Inline 2D BYOND affine transform `[a, b, c, d, e, f]` (zero heap allocation).
    Affine([f32; 6]),
    /// Inline pre-parsed straight `[r, g, b, a]` color (zero heap allocation).
    Rgba([u8; 4]),
}

/// Single step in an `animate()` track (`t` deciseconds, `e` easing, optional `f` flags, `v` changes).
#[derive(Debug, Clone, PartialEq)]
pub struct CoreAnimStep {
    /// Step duration in deciseconds.
    pub t: f32,
    /// BYOND easing curve (`0..=8`) combined with `EASE_IN` (`64`) / `EASE_OUT` (`128`).
    pub e: u32,
    /// Step flags (e.g., `ANIMATION_LINEAR_TRANSFORM = 2`). `None` defaults to `0` (polar rotation).
    pub f: Option<u32>,
    /// `(key, from, to)` tuples using wire keys (`"x"`, `"y"`, `"w"`, `"z"`, `"a"`, `"c"`, `"tr"`,
    /// `"d"`, `"i"`, `"s"`, `"l"`, `"mt"`, `"mw"`, `"mh"`, `"mx"`, `"my"`).
    pub v: Vec<(String, AnimValue, AnimValue)>,
}

/// One animation timeline attached to an appearance (`app.an[]`).
#[derive(Debug, Clone, PartialEq)]
pub struct CoreAnimTrack {
    /// Start `world.time` in deciseconds.
    pub s: f64,
    /// Loop count (`-1` = infinite, `0` normalized to `1`, `> 0` = finite repeats).
    pub l: i32,
    /// Ordered animation steps.
    pub st: Vec<CoreAnimStep>,
    /// DMRun server `ANIMATION_PARALLEL` flag for additive pixel offsets.
    pub parallel: bool,
    /// Native BYOND bridge composition mode (`base` / `parallel` / `replace`).
    pub mode: Option<AnimTrackMode>,
}

/// Optional playback slice window (`app.as`) emitted by the BYOND bridge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CoreAnimSlice {
    pub start: f64,
    pub phase: f64,
    pub duration: f64,
    pub loops: i32,
}

/// Parent `App` pixel offsets used as baseline when combining legacy DMRun `parallel` tracks.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AnimBaseOffsets {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub z: f32,
}

/// Sampled color value from an animation track (`#rrggbb[aa]` hex or numeric color matrix).
#[derive(Debug, Clone, PartialEq)]
pub enum AnimColor {
    Hex(String),
    Matrix(Vec<f32>),
}

/// Sampled appearance overrides produced by [`sample_tracks`] at a given `world_time`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SampledAnim {
    pub pixel_x: Option<f32>,
    pub pixel_y: Option<f32>,
    pub pixel_w: Option<f32>,
    pub pixel_z: Option<f32>,
    pub alpha: Option<f32>,
    pub color: Option<AnimColor>,
    pub transform: Option<[f32; 6]>,
    pub dir: Option<u8>,
    pub icon: Option<String>,
    pub icon_state: Option<String>,
    pub layer: Option<f32>,
    pub maptext: Option<String>,
    pub maptext_width: Option<f32>,
    pub maptext_height: Option<f32>,
    pub maptext_x: Option<f32>,
    pub maptext_y: Option<f32>,
}

impl SampledAnim {
    pub fn is_empty(&self) -> bool {
        self.pixel_x.is_none()
            && self.pixel_y.is_none()
            && self.pixel_w.is_none()
            && self.pixel_z.is_none()
            && self.alpha.is_none()
            && self.color.is_none()
            && self.transform.is_none()
            && self.dir.is_none()
            && self.icon.is_none()
            && self.icon_state.is_none()
            && self.layer.is_none()
            && self.maptext.is_none()
            && self.maptext_width.is_none()
            && self.maptext_height.is_none()
            && self.maptext_x.is_none()
            && self.maptext_y.is_none()
    }
}

#[inline]
fn loop_count(loops: i32) -> i32 {
    if loops == 0 { 1 } else { loops }
}

#[inline]
fn is_discrete_key(key: &str) -> bool {
    matches!(key, "d" | "i" | "s" | "mt")
}

/// BYOND's 8 easing curves (`LINEAR`..`JUMP`) with `EASE_IN` (`64`) / `EASE_OUT` (`128`) flags,
/// matching the DM reference & `client/src/animate.ts`.
pub fn easing(t: f32, ease: u32) -> f32 {
    easing_inner(f64::from(t), ease, false) as f32
}

fn easing_inner(t: f64, ease: u32, doubled: bool) -> f64 {
    let mut ease_in = (ease & EASE_IN) != 0;
    let mut ease_out = (ease & EASE_OUT) != 0;
    let curve = ease & 63;
    let t = t.clamp(0.0, 1.0);
    if curve == 0 {
        return t;
    }
    if !ease_in && !ease_out {
        if curve == BOUNCE_EASING || curve == ELASTIC_EASING || curve == JUMP_EASING {
            ease_out = true;
        } else {
            ease_in = true;
            ease_out = true;
        }
    }
    if ease_in && ease_out {
        if curve == JUMP_EASING {
            return if t <= 0.5 { 0.0 } else { 1.0 };
        }
        return if t <= 0.5 {
            easing_inner(t * 2.0, curve | EASE_IN, true) * 0.5
        } else {
            (easing_inner(t * 2.0 - 1.0, curve | EASE_OUT, true) + 1.0) * 0.5
        };
    }
    if ease_in {
        return 1.0 - easing_inner(1.0 - t, curve | EASE_OUT, doubled);
    }
    match curve {
        SINE_EASING => (t * std::f64::consts::FRAC_PI_2).sin(),
        CIRCULAR_EASING => {
            let u = 1.0 - t;
            (1.0 - u * u).max(0.0).sqrt()
        }
        CUBIC_EASING => {
            let u = 1.0 - t;
            1.0 - u * u * u
        }
        BOUNCE_EASING => {
            let b = t * 2.75;
            if b < 1.0 {
                b * b
            } else if b < 2.0 {
                let b = b - 1.5;
                b * b + 0.75
            } else if b < 2.5 {
                let b = b - 2.25;
                b * b + 0.9375
            } else {
                let b = b - 2.625;
                b * b + 0.984375
            }
        }
        ELASTIC_EASING => {
            1.0 - 2.0_f64.powf(-10.0 * t) * (t * std::f64::consts::PI / 0.15).cos()
        }
        BACK_EASING => {
            let b = if doubled { 2.59491 } else { 1.70158 };
            let u = 1.0 - t;
            1.0 - u * u * ((b + 1.0) * u - b)
        }
        QUAD_EASING => {
            let u = 1.0 - t;
            1.0 - u * u
        }
        JUMP_EASING => {
            if t < 1.0 {
                0.0
            } else {
                1.0
            }
        }
        _ => t,
    }
}

/// Compose two 2D BYOND affine transforms: apply `child`, then `parent`.
#[inline]
pub fn compose_affine(child: [f32; 6], parent: [f32; 6]) -> [f32; 6] {
    let [a, b, c, d, e, f] = child;
    let [g, h, i, j, k, l] = parent;
    [
        g * a + h * d,
        g * b + h * e,
        g * c + h * f + i,
        j * a + k * d,
        j * b + k * e,
        j * c + k * f + l,
    ]
}

#[inline]
fn compose_affine64(child: [f64; 6], parent: [f64; 6]) -> [f64; 6] {
    let [a, b, c, d, e, f] = child;
    let [g, h, i, j, k, l] = parent;
    [
        g * a + h * d,
        g * b + h * e,
        g * c + h * f + i,
        j * a + k * d,
        j * b + k * e,
        j * c + k * f + l,
    ]
}

/// Polar-decomposition 2D affine matrix interpolation for nonsingular orientation-preserving
/// transforms (`det > 1e-10`). Strips each matrix's rotation angle, linearly interpolates the
/// symmetric stretch/shear component, reapplies the shortest-arc interpolated rotation, and
/// linearly interpolates translation `(c, f)`.
///
/// This is how BYOND smoothly spins & orbits sprites with 3-segment 120° `Turn()` animations
/// (`SpinAnimation` / TG ghost `orbit()`) without collapsing scale mid-arc.
pub fn transform_lerp(a: [f32; 6], b: [f32; 6], f: f32) -> [f32; 6] {
    let a64 = a.map(f64::from);
    let b64 = b.map(f64::from);
    let t = f64::from(f);

    let angle = |m: [f64; 6]| (m[3] - m[1]).atan2(m[0] + m[4]);
    let rotation = |x: f64| [x.cos(), -x.sin(), 0.0, x.sin(), x.cos(), 0.0];

    let aa = angle(a64);
    let ba = angle(b64);
    let diff = (ba - aa).sin().atan2((ba - aa).cos());

    let aa0 = compose_affine64(a64, rotation(-aa));
    let ba0 = compose_affine64(b64, rotation(-ba));

    let mut interp = [0.0f64; 6];
    for i in 0..6 {
        interp[i] = aa0[i] + (ba0[i] - aa0[i]) * t;
    }

    let mut result = compose_affine64(interp, rotation(aa + diff * t));
    result[2] = a64[2] + (b64[2] - a64[2]) * t;
    result[5] = a64[5] + (b64[5] - a64[5]) * t;
    result.map(|v| v as f32)
}

/// Parse `#rgb`, `#rgba`, `#rrggbb`, or `#rrggbbaa` into `[r, g, b, a]` bytes.
pub fn parse_hex_color(s: &str) -> Option<[u8; 4]> {
    let hex = s.trim().strip_prefix('#')?;
    let bytes = hex.as_bytes();
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let byte2 = |hi: u8, lo: u8| -> Option<u8> { Some((nibble(hi)? << 4) | nibble(lo)?) };
    match bytes.len() {
        3 => {
            let r = nibble(bytes[0])? * 17;
            let g = nibble(bytes[1])? * 17;
            let b = nibble(bytes[2])? * 17;
            Some([r, g, b, 255])
        }
        4 => {
            let r = nibble(bytes[0])? * 17;
            let g = nibble(bytes[1])? * 17;
            let b = nibble(bytes[2])? * 17;
            let a = nibble(bytes[3])? * 17;
            Some([r, g, b, a])
        }
        6 => Some([
            byte2(bytes[0], bytes[1])?,
            byte2(bytes[2], bytes[3])?,
            byte2(bytes[4], bytes[5])?,
            255,
        ]),
        8 => Some([
            byte2(bytes[0], bytes[1])?,
            byte2(bytes[2], bytes[3])?,
            byte2(bytes[4], bytes[5])?,
            byte2(bytes[6], bytes[7])?,
        ]),
        _ => None,
    }
}

fn format_hex_rgba(c: [u8; 4]) -> String {
    if c[3] < 255 {
        format!("#{:02x}{:02x}{:02x}{:02x}", c[0], c[1], c[2], c[3])
    } else {
        format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
    }
}

/// Linearly interpolate two `#rrggbb[aa]` hex colors at factor `f`.
pub fn lerp_hex_color(from: &str, to: &str, f: f32) -> Option<String> {
    let a = parse_hex_color(from)?;
    let b = parse_hex_color(to)?;
    let t = f64::from(f);
    let mut out = [0u8; 4];
    for i in 0..4 {
        let v = f64::from(a[i]) + (f64::from(b[i]) - f64::from(a[i])) * t;
        out[i] = v.round().clamp(0.0, 255.0) as u8;
    }
    Some(format_hex_rgba(out))
}

fn value_as_hex_rgba(v: &AnimValue) -> Option<[u8; 4]> {
    match v {
        AnimValue::Null => Some([255, 255, 255, 255]),
        AnimValue::Rgba(c) => Some(*c),
        AnimValue::Str(s) => parse_hex_color(s),
        _ => None,
    }
}

fn value_as_explicit_rgba(v: &AnimValue) -> Option<[u8; 4]> {
    match v {
        AnimValue::Rgba(c) => Some(*c),
        AnimValue::Str(s) => parse_hex_color(s),
        _ => None,
    }
}

fn vec_as_affine(v: &[f32]) -> Option<[f32; 6]> {
    if v.len() == 6 {
        Some([v[0], v[1], v[2], v[3], v[4], v[5]])
    } else {
        None
    }
}

#[inline]
fn value_as_affine(v: &AnimValue) -> Option<[f32; 6]> {
    match v {
        AnimValue::Affine(m) => Some(*m),
        AnimValue::Vec(v) => vec_as_affine(v),
        _ => None,
    }
}

#[inline]
fn lerp_affine(ma: [f32; 6], mb: [f32; 6], f: f32, flags: u32) -> [f32; 6] {
    if (flags & ANIMATION_LINEAR_TRANSFORM) == 0 {
        let det_a = f64::from(ma[0]) * f64::from(ma[4]) - f64::from(ma[1]) * f64::from(ma[3]);
        let det_b = f64::from(mb[0]) * f64::from(mb[4]) - f64::from(mb[1]) * f64::from(mb[3]);
        if det_a > 1e-10 && det_b > 1e-10 {
            return transform_lerp(ma, mb, f);
        }
    }
    [
        ma[0] + (mb[0] - ma[0]) * f,
        ma[1] + (mb[1] - ma[1]) * f,
        ma[2] + (mb[2] - ma[2]) * f,
        ma[3] + (mb[3] - ma[3]) * f,
        ma[4] + (mb[4] - ma[4]) * f,
        ma[5] + (mb[5] - ma[5]) * f,
    ]
}

#[inline]
fn compose_relative_affine(bm: [f32; 6], fm: [f32; 6], tm: [f32; 6]) -> [f32; 6] {
    let [a, b, c, d, e, f] = fm.map(f64::from);
    let det = a * e - b * d;
    if det.abs() > 1e-10 {
        let inv = [
            e / det,
            -b / det,
            (b * f - e * c) / det,
            -d / det,
            a / det,
            (d * c - a * f) / det,
        ];
        compose_affine64(bm.map(f64::from), compose_affine64(inv, tm.map(f64::from)))
            .map(|v| v as f32)
    } else {
        tm
    }
}

#[inline]
fn lerp_rgba(a: [u8; 4], b: [u8; 4], f: f32) -> [u8; 4] {
    let t = f64::from(f);
    let mut out = [0u8; 4];
    for i in 0..4 {
        let v = f64::from(a[i]) + (f64::from(b[i]) - f64::from(a[i])) * t;
        out[i] = v.round().clamp(0.0, 255.0) as u8;
    }
    out
}

#[inline]
fn compose_relative_rgba(c: [u8; 4], a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    let mut out = [0u8; 4];
    out[3] = 255;
    for i in 0..3 {
        let v = if a[i] != 0 {
            (f64::from(c[i]) * f64::from(b[i]) / f64::from(a[i])).round()
        } else {
            f64::from(c[i]) + f64::from(b[i])
        };
        out[i] = v.clamp(0.0, 255.0) as u8;
    }
    out
}

fn lerp_value(key: &str, from: &AnimValue, to: &AnimValue, f: f32, flags: u32) -> AnimValue {
    match (from, to) {
        (AnimValue::Num(a), AnimValue::Num(b)) => AnimValue::Num(a + (b - a) * f),
        (AnimValue::Affine(ma), AnimValue::Affine(mb)) => {
            if key == "tr" {
                AnimValue::Affine(lerp_affine(*ma, *mb, f, flags))
            } else {
                AnimValue::Affine([
                    ma[0] + (mb[0] - ma[0]) * f,
                    ma[1] + (mb[1] - ma[1]) * f,
                    ma[2] + (mb[2] - ma[2]) * f,
                    ma[3] + (mb[3] - ma[3]) * f,
                    ma[4] + (mb[4] - ma[4]) * f,
                    ma[5] + (mb[5] - ma[5]) * f,
                ])
            }
        }
        (AnimValue::Vec(a), AnimValue::Vec(b)) if a.len() == b.len() => {
            if key == "tr" {
                if let (Some(ma), Some(mb)) = (vec_as_affine(a), vec_as_affine(b)) {
                    return AnimValue::Vec(lerp_affine(ma, mb, f, flags).to_vec());
                }
            }
            let out: Vec<f32> = a
                .iter()
                .zip(b.iter())
                .map(|(&va, &vb)| va + (vb - va) * f)
                .collect();
            AnimValue::Vec(out)
        }
        _ if key == "tr" => {
            if let (Some(ma), Some(mb)) = (value_as_affine(from), value_as_affine(to)) {
                return AnimValue::Affine(lerp_affine(ma, mb, f, flags));
            }
            if f < 1.0 {
                from.clone()
            } else {
                to.clone()
            }
        }
        _ if key == "c" => {
            if let (Some(a), Some(b)) = (value_as_hex_rgba(from), value_as_hex_rgba(to)) {
                let out = lerp_rgba(a, b, f);
                if matches!(from, AnimValue::Rgba(_)) || matches!(to, AnimValue::Rgba(_)) {
                    return AnimValue::Rgba(out);
                }
                return AnimValue::Str(format_hex_rgba(out));
            }
            if f < 1.0 {
                from.clone()
            } else {
                to.clone()
            }
        }
        _ => {
            if f < 1.0 {
                from.clone()
            } else {
                to.clone()
            }
        }
    }
}

/// Compose a parallel track's relative delta `(from -> to)` onto `base`, matching `animate.ts::relative`.
pub fn compose_relative_value(
    key: &str,
    base: &AnimValue,
    from: &AnimValue,
    to: &AnimValue,
) -> AnimValue {
    if let (AnimValue::Num(b), AnimValue::Num(f), AnimValue::Num(t)) = (base, from, to) {
        return AnimValue::Num(b + (t - f));
    }
    if key == "tr" {
        if let (Some(bm), Some(fm), Some(tm)) = (
            value_as_affine(base),
            value_as_affine(from),
            value_as_affine(to),
        ) {
            let rel = compose_relative_affine(bm, fm, tm);
            if matches!(base, AnimValue::Vec(_))
                && matches!(from, AnimValue::Vec(_))
                && matches!(to, AnimValue::Vec(_))
            {
                return AnimValue::Vec(rel.to_vec());
            }
            return AnimValue::Affine(rel);
        }
    }
    if key == "c" {
        if let (Some(c), Some(a), Some(b)) = (
            value_as_explicit_rgba(base),
            value_as_explicit_rgba(from),
            value_as_explicit_rgba(to),
        ) {
            let out = compose_relative_rgba(c, a, b);
            if matches!(base, AnimValue::Rgba(_))
                || matches!(from, AnimValue::Rgba(_))
                || matches!(to, AnimValue::Rgba(_))
            {
                return AnimValue::Rgba(out);
            }
            return AnimValue::Str(format_hex_rgba(out));
        }
    }
    to.clone()
}

fn sample_native(tracks: &[CoreAnimTrack], wt: f64) -> HashMap<String, AnimValue> {
    let mut replaced: HashMap<usize, HashMap<String, AnimValue>> = HashMap::new();

    fn through(
        tracks: &[CoreAnimTrack],
        time: f64,
        count: usize,
        replaced: &mut HashMap<usize, HashMap<String, AnimValue>>,
    ) -> HashMap<String, AnimValue> {
        let mut out: HashMap<String, AnimValue> = HashMap::new();
        for (n, track) in tracks.iter().enumerate().take(count) {
            let mode = track.mode.unwrap_or(AnimTrackMode::Base);
            if mode != AnimTrackMode::Base && time < track.s {
                continue;
            }
            if mode == AnimTrackMode::Replace {
                let at_start = if let Some(cached) = replaced.get(&n) {
                    cached.clone()
                } else {
                    let computed = through(tracks, track.s, n, replaced);
                    replaced.insert(n, computed.clone());
                    computed
                };
                out = at_start;
            }
            let duration: f64 = track.st.iter().map(|step| f64::from(step.t)).sum();
            let elapsed = time - track.s;
            let loops = loop_count(track.l);
            let end = loops > 0 && elapsed >= f64::from(loops) * duration;
            let at = if end {
                duration
            } else if elapsed >= duration && duration > 0.0 {
                elapsed % duration
            } else {
                elapsed
            };

            let mut first: HashMap<&str, AnimValue> = HashMap::new();
            let mut values: HashMap<&str, AnimValue> = HashMap::new();
            let mut start = 0.0f64;
            for step in &track.st {
                let started = at >= start;
                let step_t = f64::from(step.t);
                let f = if step.t == 0.0 {
                    1.0f32
                } else {
                    easing(((at - start) / step_t) as f32, step.e)
                };
                let step_flags = step.f.unwrap_or(0);
                for (key, original, to) in &step.v {
                    let k = key.as_str();
                    let unseen = !first.contains_key(k);
                    let from_val = if unseen && mode == AnimTrackMode::Replace {
                        out.get(k).unwrap_or(original).clone()
                    } else {
                        original.clone()
                    };
                    if unseen {
                        first.insert(k, from_val.clone());
                    }
                    if started {
                        let val = if is_discrete_key(k) || at >= start + step_t {
                            to.clone()
                        } else {
                            lerp_value(k, &from_val, to, f, step_flags)
                        };
                        values.insert(k, val);
                    } else if unseen {
                        values.insert(k, from_val);
                    }
                }
                start += step_t;
            }

            for (key, value) in values {
                let next_val = if mode == AnimTrackMode::Parallel && !is_discrete_key(key) {
                    let first_val = first.get(key).unwrap_or(&AnimValue::Null);
                    let base_val = out.get(key).unwrap_or(first_val);
                    compose_relative_value(key, base_val, first_val, &value)
                } else {
                    value
                };
                out.insert(key.to_string(), next_val);
            }
        }
        out
    }

    through(tracks, wt, tracks.len(), &mut replaced)
}

#[cfg(test)]
fn map_to_sampled(raw: HashMap<String, AnimValue>) -> Option<SampledAnim> {
    if raw.is_empty() {
        return None;
    }
    let mut out = SampledAnim::default();
    for (key, val) in raw {
        match (key.as_str(), val) {
            ("x", AnimValue::Num(n)) => out.pixel_x = Some(n),
            ("y", AnimValue::Num(n)) => out.pixel_y = Some(n),
            ("w", AnimValue::Num(n)) => out.pixel_w = Some(n),
            ("z", AnimValue::Num(n)) => out.pixel_z = Some(n),
            ("a", AnimValue::Num(n)) => out.alpha = Some(n),
            ("l", AnimValue::Num(n)) => out.layer = Some(n),
            ("d", AnimValue::Num(n)) => out.dir = Some(n.round().clamp(0.0, 255.0) as u8),
            ("i", AnimValue::Str(s)) => out.icon = Some(s),
            ("s", AnimValue::Str(s)) => out.icon_state = Some(s),
            ("mt", AnimValue::Str(s)) => out.maptext = Some(s),
            ("mw", AnimValue::Num(n)) => out.maptext_width = Some(n),
            ("mh", AnimValue::Num(n)) => out.maptext_height = Some(n),
            ("mx", AnimValue::Num(n)) => out.maptext_x = Some(n),
            ("my", AnimValue::Num(n)) => out.maptext_y = Some(n),
            ("tr", AnimValue::Affine(m)) => out.transform = Some(m),
            ("tr", AnimValue::Vec(v)) => {
                if let Some(m) = vec_as_affine(&v) {
                    out.transform = Some(m);
                }
            }
            ("c", AnimValue::Rgba(rgba)) => out.color = Some(AnimColor::Hex(format_hex_rgba(rgba))),
            ("c", AnimValue::Str(s)) => out.color = Some(AnimColor::Hex(s)),
            ("c", AnimValue::Vec(v)) => out.color = Some(AnimColor::Matrix(v)),
            _ => {}
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Sample all running animation tracks at `world_time` (in deciseconds), returning
/// the raw interpolated property map (including filter fields like `size`, `offset`, `radius`).
pub fn sample_tracks_raw(
    tracks: &[CoreAnimTrack],
    world_time: f64,
    slice: Option<CoreAnimSlice>,
    base_offsets: Option<AnimBaseOffsets>,
) -> Option<HashMap<String, AnimValue>> {
    if tracks.is_empty() {
        return None;
    }

    if tracks[0].mode.is_some() {
        let mut wt = world_time;
        if let Some(sl) = slice {
            if sl.duration > 0.0 {
                let elapsed = (wt - sl.start).max(0.0);
                let loops = loop_count(sl.loops);
                let phase = if loops > 0 && elapsed >= sl.duration * f64::from(loops) {
                    sl.duration
                } else {
                    elapsed % sl.duration
                };
                wt = sl.phase + phase;
            }
        }
        let raw = sample_native(tracks, wt);
        return if raw.is_empty() { None } else { Some(raw) };
    }

    let mut out: HashMap<String, AnimValue> = HashMap::new();
    let additive = base_offsets.is_some() && tracks.iter().any(|t| t.parallel);
    let mut remaining: HashMap<&str, f32> = HashMap::new();
    let mut parallel_keys: HashSet<&str> = HashSet::new();

    for tr in tracks {
        let total: f64 = tr.st.iter().map(|s| f64::from(s.t)).sum();
        let raw_el = world_time - tr.s;
        let mut el = raw_el;
        let loops = loop_count(tr.l);
        let finished = loops > 0 && el >= total * f64::from(loops);
        if finished && !(additive && tr.parallel) {
            continue;
        }
        let before_start = raw_el < 0.0;
        if el < 0.0 {
            el = 0.0;
        }
        if el >= total && total > 0.0 {
            el %= total;
        }

        let mut values: HashMap<&str, AnimValue> = HashMap::new();
        let mut at = 0.0f64;
        for st in &tr.st {
            let st_t = f64::from(st.t);
            let f = if before_start {
                0.0
            } else if st.t > 0.0 {
                (el - at) / st_t
            } else if el >= at {
                1.0
            } else {
                0.0
            };
            let step_flags = st.f.unwrap_or(0);
            for (k, from, to) in &st.v {
                let ks = k.as_str();
                if f >= 1.0 {
                    values.insert(ks, to.clone());
                } else if f > 0.0 {
                    let eased = easing(f as f32, st.e);
                    values.insert(ks, lerp_value(ks, from, to, eased, step_flags));
                } else if !values.contains_key(ks) {
                    values.insert(ks, from.clone());
                }
            }
            at += st_t;
        }

        if additive {
            let mut ends: HashMap<&str, f32> = HashMap::new();
            for step in &tr.st {
                for (key, _, end) in &step.v {
                    let ks = key.as_str();
                    if matches!(ks, "x" | "y" | "w" | "z") {
                        if let AnimValue::Num(end_n) = *end {
                            ends.insert(ks, end_n);
                            if tr.parallel {
                                parallel_keys.insert(ks);
                            }
                        }
                    }
                }
            }
            if finished {
                continue;
            }
            for (key, end_n) in ends {
                if let Some(AnimValue::Num(cur_n)) = values.get(key) {
                    *remaining.entry(key).or_insert(0.0) += cur_n - end_n;
                }
            }
        }

        for (k, v) in values {
            if before_start && out.contains_key(k) {
                continue;
            }
            out.insert(k.to_string(), v);
        }
    }

    if !out.is_empty() && additive {
        if let Some(base) = base_offsets {
            for key in parallel_keys {
                let base_val = match key {
                    "x" => base.x,
                    "y" => base.y,
                    "w" => base.w,
                    "z" => base.z,
                    _ => 0.0,
                };
                let rem = remaining.get(key).copied().unwrap_or(0.0);
                out.insert(key.to_string(), AnimValue::Num(base_val + rem));
            }
        }
    }

    if out.is_empty() { None } else { Some(out) }
}

/// Compact typed key for appearance properties supported by [`SampledAnim`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum AnimKey {
    X = 0,
    Y = 1,
    W = 2,
    Z = 3,
    Alpha = 4,
    Color = 5,
    Transform = 6,
    Dir = 7,
    Icon = 8,
    IconState = 9,
    Layer = 10,
    Maptext = 11,
    MaptextW = 12,
    MaptextH = 13,
    MaptextX = 14,
    MaptextY = 15,
}

impl AnimKey {
    #[inline]
    fn parse(k: &str) -> Option<Self> {
        match k.as_bytes() {
            b"x" => Some(Self::X),
            b"y" => Some(Self::Y),
            b"w" => Some(Self::W),
            b"z" => Some(Self::Z),
            b"a" => Some(Self::Alpha),
            b"c" => Some(Self::Color),
            b"tr" => Some(Self::Transform),
            b"d" => Some(Self::Dir),
            b"i" => Some(Self::Icon),
            b"s" => Some(Self::IconState),
            b"l" => Some(Self::Layer),
            b"mt" => Some(Self::Maptext),
            b"mw" => Some(Self::MaptextW),
            b"mh" => Some(Self::MaptextH),
            b"mx" => Some(Self::MaptextX),
            b"my" => Some(Self::MaptextY),
            _ => None,
        }
    }

    #[inline]
    const fn bit(self) -> u16 {
        1u16 << (self as u8)
    }

    #[inline]
    const fn is_discrete(self) -> bool {
        matches!(self, Self::Dir | Self::Icon | Self::IconState | Self::Maptext)
    }
}

#[derive(Clone, Default)]
enum StackColor<'a> {
    #[default]
    None,
    Null,
    Rgba([u8; 4]),
    Str(&'a str),
    MatrixRef(&'a [f32]),
    MatrixOwned(Vec<f32>),
}

impl<'a> StackColor<'a> {
    #[inline]
    fn from_value(v: &'a AnimValue) -> Self {
        match v {
            AnimValue::Null => Self::Null,
            AnimValue::Rgba(c) => Self::Rgba(*c),
            AnimValue::Str(s) => Self::Str(s.as_str()),
            AnimValue::Vec(v) => Self::MatrixRef(v.as_slice()),
            _ => Self::None,
        }
    }

    #[inline]
    fn as_hex_rgba(&self) -> Option<[u8; 4]> {
        match self {
            Self::Null => Some([255, 255, 255, 255]),
            Self::Rgba(c) => Some(*c),
            Self::Str(s) => parse_hex_color(s),
            _ => None,
        }
    }

    #[inline]
    fn as_explicit_rgba(&self) -> Option<[u8; 4]> {
        match self {
            Self::Rgba(c) => Some(*c),
            Self::Str(s) => parse_hex_color(s),
            _ => None,
        }
    }

    #[inline]
    fn as_matrix(&self) -> Option<&[f32]> {
        match self {
            Self::MatrixRef(s) => Some(s),
            Self::MatrixOwned(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    fn lerp(from: &Self, to: &Self, f: f32) -> Self {
        if let (Some(ma), Some(mb)) = (from.as_matrix(), to.as_matrix()) {
            if ma.len() == mb.len() {
                let out: Vec<f32> = ma
                    .iter()
                    .zip(mb.iter())
                    .map(|(&va, &vb)| va + (vb - va) * f)
                    .collect();
                return Self::MatrixOwned(out);
            }
        }
        if let (Some(a), Some(b)) = (from.as_hex_rgba(), to.as_hex_rgba()) {
            return Self::Rgba(lerp_rgba(a, b, f));
        }
        if f < 1.0 {
            from.clone()
        } else {
            to.clone()
        }
    }

    fn compose_relative(base: &Self, first: &Self, val: &Self) -> Self {
        if let (Some(c), Some(a), Some(b)) = (
            base.as_explicit_rgba(),
            first.as_explicit_rgba(),
            val.as_explicit_rgba(),
        ) {
            return Self::Rgba(compose_relative_rgba(c, a, b));
        }
        val.clone()
    }

    fn into_anim_color(self) -> Option<AnimColor> {
        match self {
            Self::Rgba(c) => Some(AnimColor::Hex(format_hex_rgba(c))),
            Self::Str(s) => Some(AnimColor::Hex(s.to_string())),
            Self::MatrixRef(s) => Some(AnimColor::Matrix(s.to_vec())),
            Self::MatrixOwned(v) => Some(AnimColor::Matrix(v)),
            Self::None | Self::Null => None,
        }
    }
}

/// Zero-allocation stack accumulator for [`sample_tracks`].
/// Tracks all 16 appearance properties using two `u16` bitmasks (`seen_mask`, `valid_mask`)
/// instead of `HashMap<String, AnimValue>` / `HashSet<&str>` / `Vec<f32>`.
#[derive(Clone)]
struct StackAnimState<'a> {
    seen_mask: u16,
    valid_mask: u16,
    any_seen: bool,
    nums: [f32; 16],
    transform: [f32; 6],
    color: StackColor<'a>,
    icon: &'a str,
    icon_state: &'a str,
    maptext: &'a str,
}

impl Default for StackAnimState<'_> {
    #[inline]
    fn default() -> Self {
        Self {
            seen_mask: 0,
            valid_mask: 0,
            any_seen: false,
            nums: [0.0; 16],
            transform: AFFINE_IDENTITY,
            color: StackColor::None,
            icon: "",
            icon_state: "",
            maptext: "",
        }
    }
}

impl<'a> StackAnimState<'a> {
    #[inline]
    fn set_from_value(&mut self, key: AnimKey, v: &'a AnimValue) {
        let bit = key.bit();
        self.seen_mask |= bit;
        self.any_seen = true;
        match key {
            AnimKey::X
            | AnimKey::Y
            | AnimKey::W
            | AnimKey::Z
            | AnimKey::Alpha
            | AnimKey::Dir
            | AnimKey::Layer
            | AnimKey::MaptextW
            | AnimKey::MaptextH
            | AnimKey::MaptextX
            | AnimKey::MaptextY => {
                if let AnimValue::Num(n) = *v {
                    self.nums[key as usize] = n;
                    self.valid_mask |= bit;
                } else {
                    self.valid_mask &= !bit;
                }
            }
            AnimKey::Transform => {
                if let Some(m) = value_as_affine(v) {
                    self.transform = m;
                    self.valid_mask |= bit;
                } else {
                    self.valid_mask &= !bit;
                }
            }
            AnimKey::Color => {
                self.color = StackColor::from_value(v);
                if matches!(
                    self.color,
                    StackColor::Rgba(_)
                        | StackColor::Str(_)
                        | StackColor::MatrixRef(_)
                        | StackColor::MatrixOwned(_)
                ) {
                    self.valid_mask |= bit;
                } else {
                    self.valid_mask &= !bit;
                }
            }
            AnimKey::Icon => {
                if let AnimValue::Str(s) = v {
                    self.icon = s.as_str();
                    self.valid_mask |= bit;
                } else {
                    self.valid_mask &= !bit;
                }
            }
            AnimKey::IconState => {
                if let AnimValue::Str(s) = v {
                    self.icon_state = s.as_str();
                    self.valid_mask |= bit;
                } else {
                    self.valid_mask &= !bit;
                }
            }
            AnimKey::Maptext => {
                if let AnimValue::Str(s) = v {
                    self.maptext = s.as_str();
                    self.valid_mask |= bit;
                } else {
                    self.valid_mask &= !bit;
                }
            }
        }
    }

    #[inline]
    fn set_lerped(&mut self, key: AnimKey, from: &'a AnimValue, to: &'a AnimValue, f: f32, flags: u32) {
        let bit = key.bit();
        self.seen_mask |= bit;
        self.any_seen = true;
        match key {
            AnimKey::X
            | AnimKey::Y
            | AnimKey::W
            | AnimKey::Z
            | AnimKey::Alpha
            | AnimKey::Dir
            | AnimKey::Layer
            | AnimKey::MaptextW
            | AnimKey::MaptextH
            | AnimKey::MaptextX
            | AnimKey::MaptextY => match (from, to) {
                (AnimValue::Num(a), AnimValue::Num(b)) => {
                    self.nums[key as usize] = a + (b - a) * f;
                    self.valid_mask |= bit;
                }
                _ => {
                    let chosen = if f < 1.0 { from } else { to };
                    self.set_from_value(key, chosen);
                }
            },
            AnimKey::Transform => match (value_as_affine(from), value_as_affine(to)) {
                (Some(ma), Some(mb)) => {
                    self.transform = lerp_affine(ma, mb, f, flags);
                    self.valid_mask |= bit;
                }
                _ => {
                    let chosen = if f < 1.0 { from } else { to };
                    self.set_from_value(key, chosen);
                }
            },
            AnimKey::Color => {
                let fc = StackColor::from_value(from);
                let tc = StackColor::from_value(to);
                let lerped = StackColor::lerp(&fc, &tc, f);
                if matches!(
                    lerped,
                    StackColor::Rgba(_)
                        | StackColor::Str(_)
                        | StackColor::MatrixRef(_)
                        | StackColor::MatrixOwned(_)
                ) {
                    self.valid_mask |= bit;
                } else {
                    self.valid_mask &= !bit;
                }
                self.color = lerped;
            }
            AnimKey::Icon | AnimKey::IconState | AnimKey::Maptext => {
                let chosen = if f < 1.0 { from } else { to };
                self.set_from_value(key, chosen);
            }
        }
    }

    #[inline]
    fn copy_key_from(&mut self, key: AnimKey, src: &Self) {
        let bit = key.bit();
        self.seen_mask |= bit;
        self.any_seen = true;
        if (src.valid_mask & bit) == 0 {
            self.valid_mask &= !bit;
            if key == AnimKey::Color {
                self.color = src.color.clone();
            }
            return;
        }
        self.valid_mask |= bit;
        match key {
            AnimKey::X
            | AnimKey::Y
            | AnimKey::W
            | AnimKey::Z
            | AnimKey::Alpha
            | AnimKey::Dir
            | AnimKey::Layer
            | AnimKey::MaptextW
            | AnimKey::MaptextH
            | AnimKey::MaptextX
            | AnimKey::MaptextY => {
                self.nums[key as usize] = src.nums[key as usize];
            }
            AnimKey::Transform => {
                self.transform = src.transform;
            }
            AnimKey::Color => {
                self.color = src.color.clone();
            }
            AnimKey::Icon => self.icon = src.icon,
            AnimKey::IconState => self.icon_state = src.icon_state,
            AnimKey::Maptext => self.maptext = src.maptext,
        }
    }

    #[inline]
    fn lerp_from_state_to_val(
        &mut self,
        key: AnimKey,
        from_state: &Self,
        to: &'a AnimValue,
        f: f32,
        flags: u32,
    ) {
        let bit = key.bit();
        self.seen_mask |= bit;
        self.any_seen = true;
        match key {
            AnimKey::X
            | AnimKey::Y
            | AnimKey::W
            | AnimKey::Z
            | AnimKey::Alpha
            | AnimKey::Dir
            | AnimKey::Layer
            | AnimKey::MaptextW
            | AnimKey::MaptextH
            | AnimKey::MaptextX
            | AnimKey::MaptextY => {
                if (from_state.valid_mask & bit) != 0 {
                    if let AnimValue::Num(b) = *to {
                        let a = from_state.nums[key as usize];
                        self.nums[key as usize] = a + (b - a) * f;
                        self.valid_mask |= bit;
                        return;
                    }
                }
                if f < 1.0 {
                    self.copy_key_from(key, from_state);
                } else {
                    self.set_from_value(key, to);
                }
            }
            AnimKey::Transform => {
                if (from_state.valid_mask & bit) != 0 {
                    if let Some(mb) = value_as_affine(to) {
                        self.transform = lerp_affine(from_state.transform, mb, f, flags);
                        self.valid_mask |= bit;
                        return;
                    }
                }
                if f < 1.0 {
                    self.copy_key_from(key, from_state);
                } else {
                    self.set_from_value(key, to);
                }
            }
            AnimKey::Color => {
                let tc = StackColor::from_value(to);
                let lerped = StackColor::lerp(&from_state.color, &tc, f);
                if matches!(
                    lerped,
                    StackColor::Rgba(_)
                        | StackColor::Str(_)
                        | StackColor::MatrixRef(_)
                        | StackColor::MatrixOwned(_)
                ) {
                    self.valid_mask |= bit;
                } else {
                    self.valid_mask &= !bit;
                }
                self.color = lerped;
            }
            AnimKey::Icon | AnimKey::IconState | AnimKey::Maptext => {
                if f < 1.0 {
                    self.copy_key_from(key, from_state);
                } else {
                    self.set_from_value(key, to);
                }
            }
        }
    }

    #[inline]
    fn apply_parallel_key(&mut self, key: AnimKey, first: &Self, val: &Self) {
        let bit = key.bit();
        let has_base = (self.seen_mask & bit) != 0;
        let base_valid = if has_base {
            (self.valid_mask & bit) != 0
        } else {
            (first.valid_mask & bit) != 0
        };
        let first_valid = (first.valid_mask & bit) != 0;
        let val_valid = (val.valid_mask & bit) != 0;

        self.seen_mask |= bit;
        self.any_seen = true;
        match key {
            AnimKey::X
            | AnimKey::Y
            | AnimKey::W
            | AnimKey::Z
            | AnimKey::Alpha
            | AnimKey::Dir
            | AnimKey::Layer
            | AnimKey::MaptextW
            | AnimKey::MaptextH
            | AnimKey::MaptextX
            | AnimKey::MaptextY => {
                if base_valid && first_valid && val_valid {
                    let b = if has_base {
                        self.nums[key as usize]
                    } else {
                        first.nums[key as usize]
                    };
                    self.nums[key as usize] =
                        b + (val.nums[key as usize] - first.nums[key as usize]);
                    self.valid_mask |= bit;
                } else {
                    self.copy_key_from(key, val);
                }
            }
            AnimKey::Transform => {
                if base_valid && first_valid && val_valid {
                    let bm = if has_base {
                        self.transform
                    } else {
                        first.transform
                    };
                    self.transform =
                        compose_relative_affine(bm, first.transform, val.transform);
                    self.valid_mask |= bit;
                } else {
                    self.copy_key_from(key, val);
                }
            }
            AnimKey::Color => {
                let base_c = if has_base { &self.color } else { &first.color };
                let res = StackColor::compose_relative(base_c, &first.color, &val.color);
                if matches!(
                    res,
                    StackColor::Rgba(_)
                        | StackColor::Str(_)
                        | StackColor::MatrixRef(_)
                        | StackColor::MatrixOwned(_)
                ) {
                    self.valid_mask |= bit;
                } else {
                    self.valid_mask &= !bit;
                }
                self.color = res;
            }
            AnimKey::Icon | AnimKey::IconState | AnimKey::Maptext => {
                self.copy_key_from(key, val);
            }
        }
    }

    fn into_sampled(self) -> Option<SampledAnim> {
        let vm = self.valid_mask;
        if vm == 0 {
            return None;
        }
        let has = |k: AnimKey| (vm & k.bit()) != 0;
        let out = SampledAnim {
            pixel_x: has(AnimKey::X).then_some(self.nums[AnimKey::X as usize]),
            pixel_y: has(AnimKey::Y).then_some(self.nums[AnimKey::Y as usize]),
            pixel_w: has(AnimKey::W).then_some(self.nums[AnimKey::W as usize]),
            pixel_z: has(AnimKey::Z).then_some(self.nums[AnimKey::Z as usize]),
            alpha: has(AnimKey::Alpha).then_some(self.nums[AnimKey::Alpha as usize]),
            color: if has(AnimKey::Color) {
                self.color.into_anim_color()
            } else {
                None
            },
            transform: has(AnimKey::Transform).then_some(self.transform),
            dir: has(AnimKey::Dir)
                .then_some(self.nums[AnimKey::Dir as usize].round().clamp(0.0, 255.0) as u8),
            icon: has(AnimKey::Icon).then(|| self.icon.to_string()),
            icon_state: has(AnimKey::IconState).then(|| self.icon_state.to_string()),
            layer: has(AnimKey::Layer).then_some(self.nums[AnimKey::Layer as usize]),
            maptext: has(AnimKey::Maptext).then(|| self.maptext.to_string()),
            maptext_width: has(AnimKey::MaptextW).then_some(self.nums[AnimKey::MaptextW as usize]),
            maptext_height: has(AnimKey::MaptextH).then_some(self.nums[AnimKey::MaptextH as usize]),
            maptext_x: has(AnimKey::MaptextX).then_some(self.nums[AnimKey::MaptextX as usize]),
            maptext_y: has(AnimKey::MaptextY).then_some(self.nums[AnimKey::MaptextY as usize]),
        };
        if out.is_empty() { None } else { Some(out) }
    }
}

#[inline]
const fn anim_key_from_index(idx: u32) -> AnimKey {
    match idx {
        0 => AnimKey::X,
        1 => AnimKey::Y,
        2 => AnimKey::W,
        3 => AnimKey::Z,
        4 => AnimKey::Alpha,
        5 => AnimKey::Color,
        6 => AnimKey::Transform,
        7 => AnimKey::Dir,
        8 => AnimKey::Icon,
        9 => AnimKey::IconState,
        10 => AnimKey::Layer,
        11 => AnimKey::Maptext,
        12 => AnimKey::MaptextW,
        13 => AnimKey::MaptextH,
        14 => AnimKey::MaptextX,
        _ => AnimKey::MaptextY,
    }
}

fn sample_native_stack<'a>(tracks: &'a [CoreAnimTrack], wt: f64) -> StackAnimState<'a> {
    let has_replace = tracks
        .iter()
        .any(|t| t.mode == Some(AnimTrackMode::Replace));
    let mut replaced: Vec<Option<StackAnimState<'a>>> = if has_replace {
        vec![None; tracks.len()]
    } else {
        Vec::new()
    };

    fn through<'a>(
        tracks: &'a [CoreAnimTrack],
        time: f64,
        count: usize,
        replaced: &mut Vec<Option<StackAnimState<'a>>>,
    ) -> StackAnimState<'a> {
        let mut out = StackAnimState::default();
        for (n, track) in tracks.iter().enumerate().take(count) {
            let mode = track.mode.unwrap_or(AnimTrackMode::Base);
            if mode != AnimTrackMode::Base && time < track.s {
                continue;
            }
            if mode == AnimTrackMode::Replace {
                let at_start = if let Some(cached) = replaced[n].as_ref() {
                    cached.clone()
                } else {
                    let computed = through(tracks, track.s, n, replaced);
                    replaced[n] = Some(computed.clone());
                    computed
                };
                out = at_start;
            }
            let duration: f64 = track.st.iter().map(|step| f64::from(step.t)).sum();
            let elapsed = time - track.s;
            let loops = loop_count(track.l);
            let end = loops > 0 && elapsed >= f64::from(loops) * duration;
            let at = if end {
                duration
            } else if elapsed >= duration && duration > 0.0 {
                elapsed % duration
            } else {
                elapsed
            };

            let mut first = StackAnimState::default();
            let mut values = StackAnimState::default();
            let mut start = 0.0f64;
            for step in &track.st {
                let started = at >= start;
                let step_t = f64::from(step.t);
                let f = if step.t == 0.0 {
                    1.0f32
                } else {
                    easing(((at - start) / step_t) as f32, step.e)
                };
                let step_flags = step.f.unwrap_or(0);
                for (key, original, to) in &step.v {
                    let Some(ak) = AnimKey::parse(key.as_str()) else {
                        continue;
                    };
                    let bit = ak.bit();
                    let unseen = (first.seen_mask & bit) == 0;
                    let use_out_from =
                        unseen && mode == AnimTrackMode::Replace && (out.seen_mask & bit) != 0;
                    if unseen {
                        if use_out_from {
                            first.copy_key_from(ak, &out);
                        } else {
                            first.set_from_value(ak, original);
                        }
                    }
                    if started {
                        if ak.is_discrete() || at >= start + step_t {
                            values.set_from_value(ak, to);
                        } else if use_out_from {
                            values.lerp_from_state_to_val(ak, &out, to, f, step_flags);
                        } else {
                            values.set_lerped(ak, original, to, f, step_flags);
                        }
                    } else if unseen {
                        if use_out_from {
                            values.copy_key_from(ak, &out);
                        } else {
                            values.set_from_value(ak, original);
                        }
                    }
                }
                start += step_t;
            }

            let mut pending = values.seen_mask;
            while pending != 0 {
                let idx = pending.trailing_zeros();
                pending &= pending - 1;
                let ak = anim_key_from_index(idx);
                if mode == AnimTrackMode::Parallel && !ak.is_discrete() {
                    out.apply_parallel_key(ak, &first, &values);
                } else {
                    out.copy_key_from(ak, &values);
                }
            }
        }
        out
    }

    through(tracks, wt, tracks.len(), &mut replaced)
}

/// Sample all running animation tracks at `world_time` (in deciseconds), returning
/// animated overrides or `None` when nothing is running.
///
/// Stack-allocated fast path: performs zero `HashMap`, `HashSet`, `String`, or `Vec<f32>`
/// heap allocations per call for numeric, transform (`tr`), and parallel/looping tracks.
pub fn sample_tracks(
    tracks: &[CoreAnimTrack],
    world_time: f64,
    slice: Option<CoreAnimSlice>,
    base_offsets: Option<AnimBaseOffsets>,
) -> Option<SampledAnim> {
    if tracks.is_empty() {
        return None;
    }

    if tracks[0].mode.is_some() {
        let mut wt = world_time;
        if let Some(sl) = slice {
            if sl.duration > 0.0 {
                let elapsed = (wt - sl.start).max(0.0);
                let loops = loop_count(sl.loops);
                let phase = if loops > 0 && elapsed >= sl.duration * f64::from(loops) {
                    sl.duration
                } else {
                    elapsed % sl.duration
                };
                wt = sl.phase + phase;
            }
        }
        return sample_native_stack(tracks, wt).into_sampled();
    }

    let mut out = StackAnimState::default();
    let additive = base_offsets.is_some() && tracks.iter().any(|t| t.parallel);
    let mut remaining = [0.0f32; 4];
    let mut parallel_mask: u8 = 0;

    for tr in tracks {
        let total: f64 = tr.st.iter().map(|s| f64::from(s.t)).sum();
        let raw_el = world_time - tr.s;
        let mut el = raw_el;
        let loops = loop_count(tr.l);
        let finished = loops > 0 && el >= total * f64::from(loops);
        if finished && !(additive && tr.parallel) {
            continue;
        }
        let before_start = raw_el < 0.0;
        if el < 0.0 {
            el = 0.0;
        }
        if el >= total && total > 0.0 {
            el %= total;
        }

        let mut values = StackAnimState::default();
        let mut at = 0.0f64;
        for st in &tr.st {
            let st_t = f64::from(st.t);
            let f = if before_start {
                0.0
            } else if st.t > 0.0 {
                (el - at) / st_t
            } else if el >= at {
                1.0
            } else {
                0.0
            };
            let step_flags = st.f.unwrap_or(0);
            for (k, from, to) in &st.v {
                let Some(ak) = AnimKey::parse(k.as_str()) else {
                    values.any_seen = true;
                    continue;
                };
                let bit = ak.bit();
                if f >= 1.0 {
                    values.set_from_value(ak, to);
                } else if f > 0.0 {
                    let eased = easing(f as f32, st.e);
                    values.set_lerped(ak, from, to, eased, step_flags);
                } else if (values.seen_mask & bit) == 0 {
                    values.set_from_value(ak, from);
                }
            }
            at += st_t;
        }

        if additive {
            let mut ends = [0.0f32; 4];
            let mut ends_mask: u8 = 0;
            for step in &tr.st {
                for (key, _, end) in &step.v {
                    if let AnimValue::Num(end_n) = *end {
                        let idx = match key.as_bytes() {
                            b"x" => 0,
                            b"y" => 1,
                            b"w" => 2,
                            b"z" => 3,
                            _ => continue,
                        };
                        ends[idx] = end_n;
                        ends_mask |= 1u8 << idx;
                        if tr.parallel {
                            parallel_mask |= 1u8 << idx;
                        }
                    }
                }
            }
            if finished {
                continue;
            }
            for idx in 0..4 {
                let bit = 1u8 << idx;
                if (ends_mask & bit) != 0 && (values.valid_mask & (1u16 << idx)) != 0 {
                    remaining[idx] += values.nums[idx] - ends[idx];
                }
            }
        }

        if values.any_seen {
            out.any_seen = true;
        }
        let mut pending = values.seen_mask;
        while pending != 0 {
            let idx = pending.trailing_zeros();
            pending &= pending - 1;
            let ak = anim_key_from_index(idx);
            if before_start && (out.seen_mask & ak.bit()) != 0 {
                continue;
            }
            out.copy_key_from(ak, &values);
        }
    }

    if out.any_seen && additive {
        if let Some(base) = base_offsets {
            let bases = [base.x, base.y, base.w, base.z];
            for idx in 0..4 {
                if (parallel_mask & (1u8 << idx)) != 0 {
                    let bit = 1u16 << idx;
                    out.seen_mask |= bit;
                    out.valid_mask |= bit;
                    out.nums[idx] = bases[idx] + remaining[idx];
                }
            }
        }
    }

    out.into_sampled()
}

/// World time (deciseconds) when the last track finishes, or `f64::INFINITY` if any active
/// track loops forever (`l < 0`), or `f64::NEG_INFINITY` when `tracks` is empty.
pub fn tracks_end_time(tracks: &[CoreAnimTrack], slice: Option<CoreAnimSlice>) -> f64 {
    if let Some(sl) = slice {
        let loops = loop_count(sl.loops);
        return if loops > 0 {
            sl.start + sl.duration * f64::from(loops)
        } else {
            f64::INFINITY
        };
    }
    if tracks.is_empty() {
        return f64::NEG_INFINITY;
    }
    let slice_tracks = if tracks[0].mode.is_some() {
        let mut replacement = 0usize;
        for (i, t) in tracks.iter().enumerate().skip(1) {
            if t.mode == Some(AnimTrackMode::Replace) {
                replacement = i;
            }
        }
        &tracks[replacement..]
    } else {
        tracks
    };

    let mut end = f64::NEG_INFINITY;
    for tr in slice_tracks {
        let total: f64 = tr.st.iter().map(|s| f64::from(s.t)).sum();
        let loops = loop_count(tr.l);
        let tr_end = if loops > 0 {
            tr.s + total * f64::from(loops)
        } else {
            f64::INFINITY
        };
        if tr_end > end {
            end = tr_end;
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() <= eps
    }

    fn turn_matrix(deg: f32) -> [f32; 6] {
        // BYOND Turn(deg) rotates clockwise by deg: x' = x*cos + y*sin, y' = -x*sin + y*cos
        let rad = deg.to_radians();
        let c = rad.cos();
        let s = rad.sin();
        [c, s, 0.0, -s, c, 0.0]
    }

    #[test]
    fn all_eight_byond_easing_curves_and_in_out_flags() {
        let curves = [
            LINEAR_EASING,
            SINE_EASING,
            CIRCULAR_EASING,
            CUBIC_EASING,
            BOUNCE_EASING,
            ELASTIC_EASING,
            BACK_EASING,
            QUAD_EASING,
            JUMP_EASING,
        ];
        for &c in &curves {
            let eps = if c == ELASTIC_EASING { 1e-3 } else { 1e-4 };
            for &flag in &[0, EASE_IN, EASE_OUT, EASE_IN | EASE_OUT] {
                let e = c | flag;
                let v0 = easing(0.0, e);
                let v1 = easing(1.0, e);
                assert!(
                    approx(v0, 0.0, eps),
                    "curve={c} flag={flag}: easing(0) = {v0}"
                );
                assert!(
                    approx(v1, 1.0, eps),
                    "curve={c} flag={flag}: easing(1) = {v1}"
                );
            }
        }

        // Exact curve spot checks matching client/src/animate.ts:
        assert!(approx(easing(0.5, LINEAR_EASING), 0.5, 1e-6));
        // SINE_EASING default is EASE_IN|EASE_OUT -> symmetric at 0.5
        assert!(approx(easing(0.5, SINE_EASING), 0.5, 1e-5));
        assert!(approx(
            easing(0.5, SINE_EASING | EASE_OUT),
            std::f32::consts::FRAC_PI_4.sin(),
            1e-5
        ));
        assert!(approx(
            easing(0.5, CIRCULAR_EASING | EASE_OUT),
            0.75f32.sqrt(),
            1e-5
        ));
        // CUBIC_EASING | EASE_IN: t^3 = 0.125 at t=0.5
        assert!(approx(easing(0.5, CUBIC_EASING | EASE_IN), 0.125, 1e-5));
        // CUBIC_EASING | EASE_OUT: 1 - (0.5)^3 = 0.875
        assert!(approx(easing(0.5, CUBIC_EASING | EASE_OUT), 0.875, 1e-5));
        // QUAD_EASING | EASE_IN: 0.25 at t=0.5
        assert!(approx(easing(0.5, QUAD_EASING | EASE_IN), 0.25, 1e-5));
        // BOUNCE default is EASE_OUT; at t=0.5 -> b=1.375 -> (1.375-1.5)^2 + 0.75 = 0.765625
        assert!(approx(easing(0.5, BOUNCE_EASING), 0.765625, 1e-5));
        // BACK | EASE_OUT overshoots > 1.0 mid-curve
        assert!(easing(0.5, BACK_EASING | EASE_OUT) > 1.0);
        // ELASTIC default is EASE_OUT; finite & oscillates around 1.0
        let el_mid = easing(0.3, ELASTIC_EASING);
        assert!(el_mid.is_finite() && (el_mid - 1.0).abs() < 0.2);
        // JUMP default is EASE_OUT (0 until t==1); EASE_IN|EASE_OUT jumps at 0.5
        assert_eq!(easing(0.99, JUMP_EASING), 0.0);
        assert_eq!(easing(1.0, JUMP_EASING), 1.0);
        assert_eq!(easing(0.5, JUMP_EASING | EASE_IN | EASE_OUT), 0.0);
        assert_eq!(easing(0.51, JUMP_EASING | EASE_IN | EASE_OUT), 1.0);
    }

    #[test]
    fn polar_transform_lerp_preserves_unit_scale_for_ghost_orbit_spin() {
        // TG ghost orbit / SpinAnimation: 3 segments of 120° each (0 -> 120 -> 240 -> 360), loop = -1
        let radius = 16.0f32;
        let orbit_mat = |deg: f32| -> [f32; 6] {
            let m = turn_matrix(deg);
            let rad = deg.to_radians();
            // Translate(0, radius) then Turn(deg) places (0, radius) at (radius*sin(deg), radius*cos(deg))
            [m[0], m[1], radius * rad.sin(), m[3], m[4], radius * rad.cos()]
        };

        let m0 = orbit_mat(0.0);
        let m120 = orbit_mat(120.0);
        let m240 = orbit_mat(240.0);

        let track = CoreAnimTrack {
            s: 100.0,
            l: -1, // infinite loop
            parallel: false,
            mode: None,
            st: vec![
                CoreAnimStep {
                    t: 10.0,
                    e: LINEAR_EASING,
                    f: None,
                    v: vec![(
                        "tr".into(),
                        AnimValue::Vec(m0.to_vec()),
                        AnimValue::Vec(m120.to_vec()),
                    )],
                },
                CoreAnimStep {
                    t: 10.0,
                    e: LINEAR_EASING,
                    f: None,
                    v: vec![(
                        "tr".into(),
                        AnimValue::Vec(m120.to_vec()),
                        AnimValue::Vec(m240.to_vec()),
                    )],
                },
                CoreAnimStep {
                    t: 10.0,
                    e: LINEAR_EASING,
                    f: None,
                    v: vec![(
                        "tr".into(),
                        AnimValue::Vec(m240.to_vec()),
                        AnimValue::Vec(m0.to_vec()),
                    )],
                },
            ],
        };

        assert_eq!(tracks_end_time(&[track.clone()], None), f64::INFINITY);

        // Midpoint of step 0 (t = 105.0 => 60°): determinant MUST stay 1.0 (not 0.25 from linear lerp!)
        let mid60 = sample_tracks(&[track.clone()], 105.0, None, None)
            .unwrap()
            .transform
            .unwrap();
        let det60 = mid60[0] * mid60[4] - mid60[1] * mid60[3];
        assert!(
            approx(det60, 1.0, 1e-4),
            "polar lerp at 60° must preserve area/scale det=1.0, got {det60} ({mid60:?})"
        );
        let expected60 = turn_matrix(60.0);
        assert!(approx(mid60[0], expected60[0], 1e-4));
        assert!(approx(mid60[1], expected60[1], 1e-4));
        assert!(approx(mid60[3], expected60[3], 1e-4));
        assert!(approx(mid60[4], expected60[4], 1e-4));

        // Verify infinite loop wraps seamlessly across 10 full revolutions (100 + 30*10 + 15 = 415 => 180°)!
        let rev10_180 = sample_tracks(&[track], 415.0, None, None)
            .unwrap()
            .transform
            .unwrap();
        let det180 = rev10_180[0] * rev10_180[4] - rev10_180[1] * rev10_180[3];
        assert!(approx(det180, 1.0, 1e-4));
        let expected180 = turn_matrix(180.0);
        assert!(approx(rev10_180[0], expected180[0], 1e-4));
        assert!(approx(rev10_180[4], expected180[4], 1e-4));
    }

    #[test]
    fn color_lerp_and_native_parallel_relative_transforms() {
        // Color lerp from #000000 to #ff8040 at 50% -> #804020
        let hex = lerp_hex_color("#000000", "#ff8040", 0.5).unwrap();
        assert_eq!(hex, "#804020");

        // Native base + parallel track composing relative pixel_x and transform!
        let base_track = CoreAnimTrack {
            s: 10.0,
            l: 1,
            parallel: false,
            mode: Some(AnimTrackMode::Base),
            st: vec![CoreAnimStep {
                t: 10.0,
                e: LINEAR_EASING,
                f: Some(0),
                v: vec![
                    ("x".into(), AnimValue::Num(0.0), AnimValue::Num(20.0)),
                    (
                        "c".into(),
                        AnimValue::Str("#000000".into()),
                        AnimValue::Str("#ffffff".into()),
                    ),
                ],
            }],
        };
        let par_track = CoreAnimTrack {
            s: 10.0,
            l: 1,
            parallel: true,
            mode: Some(AnimTrackMode::Parallel),
            st: vec![CoreAnimStep {
                t: 10.0,
                e: LINEAR_EASING,
                f: Some(0),
                v: vec![("x".into(), AnimValue::Num(0.0), AnimValue::Num(10.0))],
            }],
        };

        let sampled = sample_tracks(&[base_track, par_track], 15.0, None, None).unwrap();
        // Base is at 10.0, parallel adds +5.0 -> 15.0
        assert!(approx(sampled.pixel_x.unwrap(), 15.0, 1e-4));
        assert_eq!(sampled.color, Some(AnimColor::Hex("#808080".into())));

        // Relative transform composition: scale(2, 2) * translate(5, 0)
        let base_m = AnimValue::Vec([2.0, 0.0, 0.0, 0.0, 2.0, 0.0].to_vec());
        let from_m = AnimValue::Vec(AFFINE_IDENTITY.to_vec());
        let to_m = AnimValue::Vec([1.0, 0.0, 5.0, 0.0, 1.0, 0.0].to_vec());
        let composed = compose_relative_value("tr", &base_m, &from_m, &to_m);
        let AnimValue::Vec(cv) = composed else {
            panic!("expected Vec transform");
        };
        assert!(approx(cv[0], 2.0, 1e-5));
        assert!(approx(cv[2], 5.0, 1e-5));
        assert!(approx(cv[4], 2.0, 1e-5));
    }

    #[test]
    fn dmrun_parallel_additive_pixel_offsets_and_explicit_zero_loop() {
        let t1 = CoreAnimTrack {
            s: 0.0,
            l: 0, // explicit loop=0 normalized to 1 play
            parallel: false,
            mode: None,
            st: vec![CoreAnimStep {
                t: 10.0,
                e: LINEAR_EASING,
                f: None,
                v: vec![("x".into(), AnimValue::Num(0.0), AnimValue::Num(10.0))],
            }],
        };
        let t2 = CoreAnimTrack {
            s: 0.0,
            l: 1,
            parallel: true,
            mode: None,
            st: vec![CoreAnimStep {
                t: 10.0,
                e: LINEAR_EASING,
                f: None,
                v: vec![("x".into(), AnimValue::Num(10.0), AnimValue::Num(20.0))],
            }],
        };
        let base = AnimBaseOffsets {
            x: 20.0,
            y: 0.0,
            w: 0.0,
            z: 0.0,
        };
        // At t=5: t1 remaining = 5 - 10 = -5; t2 remaining = 15 - 20 = -5; base(20) - 10 = 10
        let mid = sample_tracks(&[t1.clone(), t2.clone()], 5.0, None, Some(base)).unwrap();
        assert!(approx(mid.pixel_x.unwrap(), 10.0, 1e-4));
        // After t=10 both finished -> returns None!
        assert!(sample_tracks(&[t1, t2], 12.0, None, Some(base)).is_none());
    }

    #[test]
    fn chained_parallel_multi_turf_projectile_interpolates_smoothly_across_full_tick() {
        // 3-segment multi-turf shot: 16px (0.125 ds) + 32px (0.25 ds) + 16px (0.125 ds) = 64px over 0.5 ds,
        // with trailing 0-time alpha=0 deletion step at the end of segment 3.
        let tracks = vec![
            CoreAnimTrack {
                s: 20.0,
                l: 1,
                parallel: true,
                mode: None,
                st: vec![CoreAnimStep {
                    t: 0.125,
                    e: LINEAR_EASING,
                    f: None,
                    v: vec![("x".into(), AnimValue::Num(-32.0), AnimValue::Num(-16.0))],
                }],
            },
            CoreAnimTrack {
                s: 20.125,
                l: 1,
                parallel: true,
                mode: None,
                st: vec![CoreAnimStep {
                    t: 0.25,
                    e: LINEAR_EASING,
                    f: None,
                    v: vec![("x".into(), AnimValue::Num(-48.0), AnimValue::Num(-16.0))],
                }],
            },
            CoreAnimTrack {
                s: 20.375,
                l: 1,
                parallel: true,
                mode: None,
                st: vec![
                    CoreAnimStep {
                        t: 0.125,
                        e: LINEAR_EASING,
                        f: None,
                        v: vec![("x".into(), AnimValue::Num(-16.0), AnimValue::Num(0.0))],
                    },
                    CoreAnimStep {
                        t: 0.0,
                        e: LINEAR_EASING,
                        f: None,
                        v: vec![("a".into(), AnimValue::Num(255.0), AnimValue::Num(0.0))],
                    },
                ],
            },
        ];
        // Final turf is (4,2) (world_x = 96), app.x = 0, app.a = 0.
        let base = AnimBaseOffsets { x: 0.0, y: 0.0, w: 0.0, z: 0.0 };
        for (wt, expected_world_x) in [
            (20.0, 32.0),
            (20.0625, 40.0),
            (20.125, 48.0),
            (20.25, 64.0),
            (20.375, 80.0),
            (20.4375, 88.0),
        ] {
            let s = sample_tracks(&tracks, wt, None, Some(base)).unwrap();
            let world_x = 96.0 + s.pixel_x.unwrap();
            assert!(
                approx(world_x, expected_world_x, 1e-3),
                "wt={wt}: expected world_x={expected_world_x}, got {world_x}"
            );
            assert_eq!(s.alpha, Some(255.0), "wt={wt}: projectile must remain visible until impact");
        }
        // At wt=20.5 all tracks finish -> None (falls back to app x=0, alpha=0).
        assert!(sample_tracks(&tracks, 20.5, None, Some(base)).is_none());
    }

    #[test]
    fn shuttle_parallax_zero_time_reset_loops_seamlessly_without_flash() {
        // Matches `code/_onclick/hud/parallax/parallax.dm:111-112`:
        //   animate(layer, transform = matrix(1,0,0,0,1,480), time = 0, loop = -1, flags = ANIMATION_END_NOW)
        //   animate(transform = matrix(), time = 20)
        let top = vec![1.0, 0.0, 0.0, 0.0, 1.0, 480.0];
        let zero = vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let steps = vec![
            CoreAnimStep {
                t: 0.0,
                e: LINEAR_EASING,
                f: Some(ANIMATION_END_NOW),
                v: vec![("tr".into(), AnimValue::Vec(zero.clone()), AnimValue::Vec(top.clone()))],
            },
            CoreAnimStep {
                t: 20.0,
                e: LINEAR_EASING,
                f: None,
                v: vec![("tr".into(), AnimValue::Vec(top.clone()), AnimValue::Vec(zero.clone()))],
            },
        ];

        for mode in [None, Some(AnimTrackMode::Base)] {
            let track = CoreAnimTrack {
                s: 100.0,
                l: -1,
                parallel: false,
                mode,
                st: steps.clone(),
            };
            let f_at = |wt: f64| -> f32 {
                let s = sample_tracks(&[track.clone()], wt, None, None)
                    .expect("infinite parallax track must always sample");
                s.transform.expect("must produce transform")[5]
            };
            assert!(approx(f_at(100.0), 480.0, 1e-3), "start must be at +480");
            assert!(approx(f_at(110.0), 240.0, 1e-3), "midpoint must be at +240");
            assert!(f_at(119.999) >= 0.0 && f_at(119.999) < 0.1, "just before wrap near 0");
            assert!(approx(f_at(120.0), 480.0, 1e-3), "exact wrap must jump cleanly to +480");
            assert!(approx(f_at(120.001), 479.976, 0.05), "just after wrap continues from +480");
            assert!(approx(f_at(140.0), 480.0, 1e-3), "second wrap must jump cleanly to +480");
        }
    }

    #[test]
    fn stack_sample_tracks_matches_sample_tracks_raw_across_all_modes_and_inline_variants() {
        let m0 = turn_matrix(0.0);
        let m90 = turn_matrix(90.0);
        let m180 = turn_matrix(180.0);

        // 1. DMRun mode with inline Affine + Rgba + parallel additive offsets + chained tracks + color matrix.
        let dmrun_tracks = vec![
            CoreAnimTrack {
                s: 10.0,
                l: -1,
                parallel: false,
                mode: None,
                st: vec![
                    CoreAnimStep {
                        t: 10.0,
                        e: SINE_EASING,
                        f: None,
                        v: vec![
                            ("tr".into(), AnimValue::Affine(m0), AnimValue::Affine(m90)),
                            ("c".into(), AnimValue::Rgba([255, 0, 0, 255]), AnimValue::Rgba([0, 128, 255, 128])),
                            ("x".into(), AnimValue::Num(0.0), AnimValue::Num(16.0)),
                            ("a".into(), AnimValue::Num(255.0), AnimValue::Num(64.0)),
                            ("d".into(), AnimValue::Num(2.0), AnimValue::Num(4.0)),
                            ("i".into(), AnimValue::Str("a.dmi".into()), AnimValue::Str("b.dmi".into())),
                        ],
                    },
                    CoreAnimStep {
                        t: 10.0,
                        e: LINEAR_EASING,
                        f: Some(ANIMATION_LINEAR_TRANSFORM),
                        v: vec![
                            ("tr".into(), AnimValue::Affine(m90), AnimValue::Affine(m180)),
                            ("x".into(), AnimValue::Num(16.0), AnimValue::Num(32.0)),
                        ],
                    },
                ],
            },
            CoreAnimTrack {
                s: 12.0,
                l: 1,
                parallel: true,
                mode: None,
                st: vec![CoreAnimStep {
                    t: 8.0,
                    e: QUAD_EASING | EASE_OUT,
                    f: None,
                    v: vec![
                        ("x".into(), AnimValue::Num(-8.0), AnimValue::Num(0.0)),
                        ("y".into(), AnimValue::Num(4.0), AnimValue::Num(-4.0)),
                        ("w".into(), AnimValue::Num(1.0), AnimValue::Num(5.0)),
                        ("z".into(), AnimValue::Num(-2.0), AnimValue::Num(2.0)),
                    ],
                }],
            },
        ];
        let base = AnimBaseOffsets { x: 12.0, y: -3.0, w: 2.0, z: 7.0 };
        for wt in [5.0, 10.0, 12.0, 15.0, 19.5, 20.0, 25.0, 35.0, 55.0] {
            let fast = sample_tracks(&dmrun_tracks, wt, None, Some(base));
            let reference = sample_tracks_raw(&dmrun_tracks, wt, None, Some(base)).and_then(map_to_sampled);
            assert_eq!(fast, reference, "DMRun mismatch at wt={wt}");
        }

        // 2. Native Base + Parallel + Replace + CoreAnimSlice with Affine & Rgba variants.
        let native_tracks = vec![
            CoreAnimTrack {
                s: 10.0,
                l: 2,
                parallel: false,
                mode: Some(AnimTrackMode::Base),
                st: vec![CoreAnimStep {
                    t: 10.0,
                    e: LINEAR_EASING,
                    f: Some(0),
                    v: vec![
                        ("x".into(), AnimValue::Num(0.0), AnimValue::Num(20.0)),
                        ("tr".into(), AnimValue::Affine(m0), AnimValue::Affine(m90)),
                        ("c".into(), AnimValue::Rgba([100, 100, 100, 255]), AnimValue::Rgba([200, 50, 150, 255])),
                        ("s".into(), AnimValue::Str("idle".into()), AnimValue::Str("walk".into())),
                    ],
                }],
            },
            CoreAnimTrack {
                s: 12.0,
                l: 1,
                parallel: true,
                mode: Some(AnimTrackMode::Parallel),
                st: vec![CoreAnimStep {
                    t: 8.0,
                    e: LINEAR_EASING,
                    f: Some(0),
                    v: vec![
                        ("x".into(), AnimValue::Num(0.0), AnimValue::Num(10.0)),
                        ("tr".into(), AnimValue::Affine(AFFINE_IDENTITY), AnimValue::Affine([1.0, 0.0, 6.0, 0.0, 1.0, -4.0])),
                        ("c".into(), AnimValue::Rgba([100, 100, 100, 255]), AnimValue::Rgba([150, 200, 50, 255])),
                    ],
                }],
            },
            CoreAnimTrack {
                s: 16.0,
                l: 1,
                parallel: false,
                mode: Some(AnimTrackMode::Replace),
                st: vec![CoreAnimStep {
                    t: 8.0,
                    e: CUBIC_EASING,
                    f: Some(0),
                    v: vec![
                        ("x".into(), AnimValue::Num(0.0), AnimValue::Num(40.0)),
                        ("c".into(), AnimValue::Null, AnimValue::Rgba([255, 255, 0, 255])),
                    ],
                }],
            },
        ];
        let slice = Some(CoreAnimSlice {
            start: 10.0,
            phase: 10.0,
            duration: 15.0,
            loops: 2,
        });
        for wt in [9.0, 10.0, 13.0, 15.0, 16.0, 20.0, 24.0, 30.0, 45.0] {
            for sl in [None, slice] {
                let fast = sample_tracks(&native_tracks, wt, sl, None);
                let reference = sample_tracks_raw(&native_tracks, wt, sl, None).and_then(map_to_sampled);
                assert_eq!(fast, reference, "Native mismatch at wt={wt} sl={sl:?}");
            }
        }
    }
}
