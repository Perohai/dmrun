//! Pure math & GPU uniform builders for all 14 BYOND plane/sprite appearance filters.
//!
//! Filter sizes use BYOND logical pixels, independent of the display scale.

use crate::protocol::{AppearanceFilter, ThresholdValue, WireColor};
use crate::render::pipeline::{ColorFilterUniformRaw, ColorMatrixGpu, PostUniformRaw};
use crate::scene::color::{parse_color, parse_hex_color};
use crate::scene::transform::Affine2D;

/// Separable Gaussian blur parameters for `fs_blur_separable` & `fs_drop_shadow`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GaussianKernelParams {
    pub radius: u32,
    pub ratio: f32,
    pub total_weight: f32,
}

/// Separable Gaussian parameters in sampling steps.
pub fn compute_gaussian_kernel(sigma_px: f32) -> GaussianKernelParams {
    gaussian_kernel(sigma_px, (sigma_px * 2.5).ceil())
}

/// A negative drop_shadow casts an inner shadow. In BYOND 516.1689 its
/// falloff stops 18 logical pixels from the edge even for larger sigmas.
/// Downsampled planes use fewer taps. Magnified sprites use logical steps.
pub fn drop_shadow_kernel(size: f32, texels_per_pixel: f32) -> GaussianKernelParams {
    let density = texels_per_pixel.min(1.0);
    if size >= 0.0 {
        return compute_gaussian_kernel(size * density);
    }
    let sigma = -size * density;
    gaussian_kernel(sigma, (sigma * 3.0).ceil().min((18.0 * density).round()))
}

fn gaussian_kernel(sigma_px: f32, radius: f32) -> GaussianKernelParams {
    let s = sigma_px.max(0.0);
    if s < 0.05 {
        return GaussianKernelParams {
            radius: 0,
            ratio: 1.0,
            total_weight: 1.0,
        };
    }
    let sigma = s.max(0.35);
    let radius = (radius as u32).clamp(1, 32);
    let ratio = (-1.0 / (2.0 * sigma * sigma)).exp();
    let step_ratio = ratio * ratio;
    let mut r = ratio;
    let mut w = 1.0f32;
    let mut total = 1.0f32;
    for _ in 1..=radius {
        w *= r;
        r *= step_ratio;
        total += 2.0 * w;
    }
    GaussianKernelParams {
        radius,
        ratio,
        total_weight: total,
    }
}

/// Parse an optional BYOND filter `color` (hex string or matrix) into straight RGBA `[0..1]`.
pub fn parse_filter_rgba(color: Option<&WireColor>, default: [f32; 4]) -> [f32; 4] {
    let Some(c) = color else {
        return default;
    };
    match c {
        WireColor::Hex(s) => {
            if let Some(v) = parse_hex_color(s) {
                return [
                    v.first().copied().unwrap_or(default[0]),
                    v.get(1).copied().unwrap_or(default[1]),
                    v.get(2).copied().unwrap_or(default[2]),
                    v.get(3).copied().unwrap_or(default[3]),
                ];
            }
            default
        }
        WireColor::Matrix(_) => {
            if let Some(m) = parse_color(c) {
                [
                    (m[0] + m[16]).clamp(0.0, 1.0),
                    (m[5] + m[17]).clamp(0.0, 1.0),
                    (m[10] + m[18]).clamp(0.0, 1.0),
                    (m[15] + m[19]).clamp(0.0, 1.0),
                ]
            } else {
                default
            }
        }
    }
}

/// Parse BYOND bloom `threshold` (`ThresholdValue::Color` or `ThresholdValue::Num`) into RGB `[0..1]`.
pub fn parse_bloom_threshold(f: &AppearanceFilter) -> [f32; 3] {
    let Some(val) = &f.threshold else {
        return [0.0, 0.0, 0.0];
    };
    match val {
        ThresholdValue::Color(c) => {
            let rgba = parse_filter_rgba(Some(c), [0.0, 0.0, 0.0, 1.0]);
            [rgba[0], rgba[1], rgba[2]]
        }
        ThresholdValue::Num(n) => {
            // Numeric thresholds are packed colors, even when the high bytes are zero.
            let rgb = n.abs() as u32;
            [16, 8, 0].map(|shift| ((rgb >> shift) & 255u32) as f32 / 255.)
        }
    }
}

/// Invert the linear 2×2 part `[a, b, d, e]` of a BYOND 2D affine transform `[a, b, c, d, e, f]`.
/// Returns `[inv_a, inv_b, inv_d, inv_e]` (identity if singular).
pub fn invert_linear_2x2(tr: Affine2D) -> [f32; 4] {
    let [a, b, _c, d, e, _f] = tr;
    let det = a * e - b * d;
    if det.abs() < 1e-6 || !det.is_finite() {
        return [1.0, 0.0, 0.0, 1.0];
    }
    let inv = 1.0 / det;
    [e * inv, -b * inv, -d * inv, a * inv]
}

/// Build a `ColorFilterUniformRaw` from a BYOND `"color"` filter (supporting `space`: 0=RGB, 1=HSV, 2=HSL, 3=HCY).
pub fn build_color_filter_uniform(f: &AppearanceFilter) -> Option<ColorFilterUniformRaw> {
    let mat = f.color.as_ref().and_then(parse_color)?;
    let space = u32::from(f.space.unwrap_or(0));
    Some(ColorFilterUniformRaw::from_byond_matrix(&mat, space))
}

/// Build `PostUniformRaw` for a `blur` filter axis pass (`axis = 0` horizontal, `1` vertical).
pub fn build_blur_uniform(
    logical_size: [f32; 2],
    kernel: GaussianKernelParams,
    axis: u8,
) -> PostUniformRaw {
    PostUniformRaw {
        logical_size,
        offset_xy: [0.0, 0.0],
        p0: [
            kernel.radius as f32,
            kernel.ratio,
            kernel.total_weight,
            f32::from(axis),
        ],
        p1: [0.0; 4],
        color: [1.0; 4],
    }
}

/// Build `PostUniformRaw` for a `drop_shadow` pass (`mode`: 0=dilate, 1=H blur, 2=V blur+composite).
pub fn build_drop_shadow_uniform(
    logical_size: [f32; 2],
    f: &AppearanceFilter,
    kernel: GaussianKernelParams,
    mode: u8,
    radius_override: Option<u32>,
) -> PostUniformRaw {
    // An opaque color may arrive as #RRGGBB with a separate alpha. For
    // #RRGGBBAA the two fields encode the same opacity, so don't multiply.
    let alpha = f.alpha.map_or(0.5, |a| (a / 255.0).clamp(0.0, 1.0));
    let color = parse_filter_rgba(f.color.as_ref(), [0.0, 0.0, 0.0, alpha]);
    let flags = f.flags.unwrap_or(0);
    let shadow_only = (flags & 1) != 0;
    PostUniformRaw {
        logical_size,
        offset_xy: [f.x.unwrap_or(0.0), f.y.unwrap_or(0.0)],
        p0: [
            radius_override.unwrap_or(kernel.radius) as f32,
            kernel.ratio,
            kernel.total_weight,
            f32::from(mode),
        ],
        // y and z are reserved for the downsampling pass.
        p1: [
            f32::from(shadow_only),
            0.0,
            0.0,
            f32::from(f.size.is_some_and(|s| s < 0.0)),
        ],
        color,
    }
}

/// Build `PostUniformRaw` for an `outline` filter.
pub fn build_outline_uniform(logical_size: [f32; 2], f: &AppearanceFilter) -> PostUniformRaw {
    let radius = f.size.unwrap_or(1.0).round().clamp(1.0, 16.0);
    let flags = f.flags.unwrap_or(0);
    let color = parse_filter_rgba(f.color.as_ref(), [0.0, 0.0, 0.0, 1.0]);
    PostUniformRaw {
        logical_size,
        offset_xy: [0.0, 0.0],
        p0: [radius, flags as f32, 0.0, 0.0],
        p1: [0.0; 4],
        color,
    }
}

/// Compute the offset from viewport center (`logical_size * 0.5`) to an optional sprite-local
/// `filter_origin` (`group.pivot`). Plane masters pass `None` (`[0.0, 0.0]`), anchoring spatial
/// filters on viewport center; sprite/group filters pass `Some(group.pivot)`, anchoring spatial
/// filters on the sprite's own center instead of viewport center.
#[inline]
pub fn filter_origin_shift(
    logical_size: [f32; 2],
    filter_origin: Option<[f32; 2]>,
) -> [f32; 2] {
    match filter_origin {
        Some(origin) => [
            origin[0] - logical_size[0] * 0.5,
            origin[1] - logical_size[1] * 0.5,
        ],
        None => [0.0, 0.0],
    }
}

/// Compute `origin_shift` for `alpha` / `displace` filters reading a sprite-local `render_source`.
///
/// Unlike full-viewport plane targets, sprite render targets occupy a full-viewport `PlaneTarget`
/// texture centered at `src_pivot` (e.g. `[16, 16]` for a 32×32 `*`-prefixed target shifted to
/// `[0, 0]`, or `[sx + 16, sy + 16]` for a non-`*` sprite target at `[sx, sy]`). Aligns
/// `src_pivot` onto the consumer's center (`filter_origin`, or viewport center for plane filters).
#[inline]
pub fn sprite_source_filter_shift(
    logical_size: [f32; 2],
    filter_origin: Option<[f32; 2]>,
    src_pivot: [f32; 2],
) -> [f32; 2] {
    let dst_center = filter_origin.unwrap_or([logical_size[0] * 0.5, logical_size[1] * 0.5]);
    [dst_center[0] - src_pivot[0], dst_center[1] - src_pivot[1]]
}

/// Compute `origin_shift` for `layer` filters reading a sprite-local `render_source`,
/// preserving rotation/scale around `src_pivot` in `fs_layer_filter`.
#[inline]
pub fn sprite_source_layer_shift(
    logical_size: [f32; 2],
    filter_origin: Option<[f32; 2]>,
    src_pivot: [f32; 2],
    transform: Option<Affine2D>,
) -> [f32; 2] {
    let dst_center = filter_origin.unwrap_or([logical_size[0] * 0.5, logical_size[1] * 0.5]);
    let half = [logical_size[0] * 0.5, logical_size[1] * 0.5];
    let [a, b, _c, d, e, _f] = transform.unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let vx = src_pivot[0] - half[0];
    let vy = src_pivot[1] - half[1];
    [
        (dst_center[0] - half[0]) - (a * vx + b * vy),
        (dst_center[1] - half[1]) - (d * vx + e * vy),
    ]
}

/// Build `PostUniformRaw` for `alpha` mask filter (`fs_alpha_mask`).
/// Pass `origin_shift` for `icon=` masks, `sprite_source_filter_shift` for sprite-local
/// `render_source` masks, and `[0.0, 0.0]` for viewport-aligned plane `render_source` masks.
pub fn build_alpha_mask_uniform(
    logical_size: [f32; 2],
    f: &AppearanceFilter,
    mask_size: [f32; 2],
    origin_shift: [f32; 2],
) -> PostUniformRaw {
    let flags = f.flags.unwrap_or(0);
    let inverse = (flags & 1) != 0;
    let swap = (flags & 2) != 0;
    PostUniformRaw {
        logical_size,
        offset_xy: [
            origin_shift[0] + f.x.unwrap_or(0.0),
            origin_shift[1] + f.y.unwrap_or(0.0),
        ],
        p0: [
            if inverse { 1.0 } else { 0.0 },
            if swap { 1.0 } else { 0.0 },
            mask_size[0].max(1.0),
            mask_size[1].max(1.0),
        ],
        p1: [0.0; 4],
        color: [1.0; 4],
    }
}

/// Build `PostUniformRaw` for `rays` filter.
pub fn build_rays_uniform(
    logical_size: [f32; 2],
    f: &AppearanceFilter,
    is_plane: bool,
    origin_shift: [f32; 2],
) -> PostUniformRaw {
    let color = parse_filter_rgba(f.color.as_ref(), [1.0, 1.0, 1.0, 1.0]);
    let flags = f.flags.unwrap_or(3);
    PostUniformRaw {
        logical_size,
        offset_xy: [
            origin_shift[0] + f.x.unwrap_or(0.0),
            origin_shift[1] + f.y.unwrap_or(0.0),
        ],
        p0: [
            f.size.unwrap_or(16.0).max(1.0),
            f.density.unwrap_or(10.0).max(1.0),
            match &f.threshold {
                Some(ThresholdValue::Num(n)) => n.clamp(0.0, 0.999),
                _ => 0.5,
            },
            f.offset.unwrap_or(0.0),
        ],
        p1: [
            flags as f32,
            f.factor.unwrap_or(0.0),
            if is_plane { 1.0 } else { 0.0 },
            0.0,
        ],
        color,
    }
}

/// Build `PostUniformRaw` for `wave` filter.
pub fn build_wave_uniform(
    logical_size: [f32; 2],
    f: &AppearanceFilter,
    origin_shift: [f32; 2],
) -> PostUniformRaw {
    PostUniformRaw {
        logical_size,
        offset_xy: origin_shift,
        p0: [
            f.x.unwrap_or(0.0),
            f.y.unwrap_or(0.0),
            f.size.unwrap_or(1.0),
            f.offset.unwrap_or(0.0),
        ],
        p1: [f.flags.unwrap_or(0) as f32, 0.0, 0.0, 0.0],
        color: [1.0; 4],
    }
}

/// Build `PostUniformRaw` for `ripple` filter.
pub fn build_ripple_uniform(
    logical_size: [f32; 2],
    f: &AppearanceFilter,
    origin_shift: [f32; 2],
) -> PostUniformRaw {
    PostUniformRaw {
        logical_size,
        offset_xy: [
            origin_shift[0] + f.x.unwrap_or(0.0),
            origin_shift[1] + f.y.unwrap_or(0.0),
        ],
        p0: [
            f.size.unwrap_or(1.0),
            f.repeat.unwrap_or(2.0).max(0.01),
            f.radius.unwrap_or(0.0),
            f.falloff.unwrap_or(1.0).max(0.0),
        ],
        p1: [f.flags.unwrap_or(0) as f32, 0.0, 0.0, 0.0],
        color: [1.0; 4],
    }
}

/// Build `PostUniformRaw` for `angular_blur` (0), `radial_blur` (1), or `motion_blur` (2).
/// `origin_shift` applies only to spatial-center modes (`angular_blur`, `radial_blur`);
/// `motion_blur` (`mode == 2`) uses `offset_xy` strictly as a velocity vector.
pub fn build_directional_blur_uniform(
    logical_size: [f32; 2],
    f: &AppearanceFilter,
    mode: u8,
    origin_shift: [f32; 2],
) -> PostUniformRaw {
    let shift = if mode == 2 { [0.0, 0.0] } else { origin_shift };
    PostUniformRaw {
        logical_size,
        offset_xy: [
            shift[0] + f.x.unwrap_or(0.0),
            shift[1] + f.y.unwrap_or(0.0),
        ],
        p0: [f.size.unwrap_or(1.0), f32::from(mode), 0.0, 0.0],
        p1: [0.0; 4],
        color: [1.0; 4],
    }
}

/// Build `PostUniformRaw` for `displace` filter.
/// Pass `origin_shift` for `icon=` maps and `[0.0, 0.0]` for viewport-aligned `render_source`.
pub fn build_displace_uniform(
    logical_size: [f32; 2],
    f: &AppearanceFilter,
    mask_size: [f32; 2],
    origin_shift: [f32; 2],
) -> PostUniformRaw {
    PostUniformRaw {
        logical_size,
        offset_xy: [
            origin_shift[0] + f.x.unwrap_or(0.0),
            origin_shift[1] + f.y.unwrap_or(0.0),
        ],
        p0: [
            f.size.unwrap_or(1.0),
            f.flags.unwrap_or(0) as f32,
            mask_size[0].max(1.0),
            mask_size[1].max(1.0),
        ],
        p1: [0.0; 4],
        color: [1.0; 4],
    }
}

/// CPU-cached premultiplied RGBA8 mask extracted from a static DMI `icon=` filter mask
/// (identical to `WgpuCompositor::ensure_filter_icon_texture`).
#[derive(Debug, Clone)]
pub struct CpuFilterMask {
    pub width: u32,
    pub height: u32,
    pub premul_rgba: Vec<u8>,
}

/// Extract the default `""` state frame (or frame 0) from `sheet` and premultiply RGB by alpha,
/// matching `WgpuCompositor::ensure_filter_icon_texture` bit-for-bit.
pub fn extract_filter_icon_premul(sheet: &crate::scene::DecodedSpriteSheet) -> CpuFilterMask {
    let (w, h, mut rgba) = if !sheet.meta.states.is_empty()
        && sheet.meta.width > 0
        && sheet.meta.height > 0
        && sheet.meta.width <= sheet.width
        && sheet.meta.height <= sheet.height
    {
        let cw = sheet.meta.width;
        let ch = sheet.meta.height;
        let cols = (sheet.width / cw).max(1) as usize;
        let slot = sheet.meta.states.get("").map_or(0, |st| st.first_frame);
        let col = (slot % cols) as u32;
        let row0 = (slot / cols) as u32;
        let x0 = if (col + 1) * cw <= sheet.width { col * cw } else { 0 };
        let y0 = if (row0 + 1) * ch <= sheet.height { row0 * ch } else { 0 };
        let mut out = vec![0u8; (cw as usize) * (ch as usize) * 4];
        for row in 0..ch as usize {
            let src_off = ((y0 as usize + row) * (sheet.width as usize) + x0 as usize) * 4;
            let dst_off = row * (cw as usize) * 4;
            let row_bytes = (cw as usize) * 4;
            if src_off + row_bytes <= sheet.rgba.len() {
                out[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&sheet.rgba[src_off..src_off + row_bytes]);
            }
        }
        (cw, ch, out)
    } else {
        (sheet.width.max(1), sheet.height.max(1), sheet.rgba.clone())
    };
    for px in rgba.chunks_exact_mut(4) {
        let a = u16::from(px[3]);
        px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
        px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
        px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
    }
    CpuFilterMask {
        width: w,
        height: h,
        premul_rgba: rgba,
    }
}

/// Parameters for one static-icon `displace` filter stage evaluated on CPU.
#[derive(Clone, Copy)]
pub struct CpuDisplaceSpec<'a> {
    pub mask: &'a CpuFilterMask,
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub flags: u32,
}

#[inline]
fn sample_bilinear_u8_clamp(rgba: &[u8], w: u32, h: u32, px: f32, py: f32) -> [f32; 4] {
    let wf = w as f32;
    let hf = h as f32;
    let fx = (px - 0.5).clamp(0.0, (wf - 1.0).max(0.0));
    let fy = (py - 0.5).clamp(0.0, (hf - 1.0).max(0.0));
    let x0 = fx.floor() as u32;
    let y0 = fy.floor() as u32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;

    let load = |x: u32, y: u32| -> [f32; 4] {
        let o = ((y as usize) * (w as usize) + (x as usize)) * 4;
        [
            f32::from(rgba[o]) * (1.0 / 255.0),
            f32::from(rgba[o + 1]) * (1.0 / 255.0),
            f32::from(rgba[o + 2]) * (1.0 / 255.0),
            f32::from(rgba[o + 3]) * (1.0 / 255.0),
        ]
    };
    let c00 = load(x0, y0);
    let c10 = load(x1, y0);
    let c01 = load(x0, y1);
    let c11 = load(x1, y1);
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    [
        c00[0] * w00 + c10[0] * w10 + c01[0] * w01 + c11[0] * w11,
        c00[1] * w00 + c10[1] * w10 + c01[1] * w01 + c11[1] * w11,
        c00[2] * w00 + c10[2] * w10 + c01[2] * w01 + c11[2] * w11,
        c00[3] * w00 + c10[3] * w10 + c01[3] * w01 + c11[3] * w11,
    ]
}

#[inline]
fn sample_bilinear_f32_clamp(buf: &[[f32; 4]], w: u32, h: u32, px: f32, py: f32) -> [f32; 4] {
    let wf = w as f32;
    let hf = h as f32;
    let fx = (px - 0.5).clamp(0.0, (wf - 1.0).max(0.0));
    let fy = (py - 0.5).clamp(0.0, (hf - 1.0).max(0.0));
    let x0 = fx.floor() as u32;
    let y0 = fy.floor() as u32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;

    let wu = w as usize;
    let c00 = buf[(y0 as usize) * wu + (x0 as usize)];
    let c10 = buf[(y0 as usize) * wu + (x1 as usize)];
    let c01 = buf[(y1 as usize) * wu + (x0 as usize)];
    let c11 = buf[(y1 as usize) * wu + (x1 as usize)];
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    [
        c00[0] * w00 + c10[0] * w10 + c01[0] * w01 + c11[0] * w11,
        c00[1] * w00 + c10[1] * w10 + c01[1] * w01 + c11[1] * w11,
        c00[2] * w00 + c10[2] * w10 + c01[2] * w01 + c11[2] * w11,
        c00[3] * w00 + c10[3] * w10 + c01[3] * w01 + c11[3] * w11,
    ]
}

/// A single static-icon CPU-baked filter stage (`displace` or `layer`), matching `fs_displace`
/// and `fs_layer_filter` in `shaders.wgsl` bit-for-bit.
pub enum CpuFilterStage<'a> {
    Displace(CpuDisplaceSpec<'a>),
    Layer {
        mask: &'a CpuFilterMask,
        x: f32,
        y: f32,
        blend_mode: u8,
        underlay: bool,
        color: [f32; 4],
    },
}

/// Input sprite descriptor for [`cpu_composite_small_group`] (used to CPU-bake 2..=8 sprite
/// `KEEP_TOGETHER` / `BLEND_INSET_OVERLAY` groups such as bloody clothes into a single Mega-Atlas sprite).
pub struct CpuCompositeSprite<'a> {
    pub straight_rgba: &'a [u8],
    pub width: u32,
    pub height: u32,
    /// Relative offset in Y-up logical pixels from the group's bounding-box bottom-left `(min_x, min_y)`.
    pub offset_x: u32,
    pub offset_y: u32,
    /// Hardware blend pipeline bucket (`0=Normal, 1=Add, 2=Subtract, 3=Multiply, 4=Inset`).
    pub blend_bucket: u8,
    pub tint_rgba: u32,
    pub color_matrices: &'a [ColorMatrixGpu],
    pub alpha: f32,
}

#[inline]
fn premul_to_straight_rgba8(cur: &[[f32; 4]]) -> Vec<u8> {
    let mut out_rgba = vec![0u8; cur.len() * 4];
    for (i, p) in cur.iter().enumerate() {
        let a = p[3].clamp(0.0, 1.0);
        let a_u8 = (a * 255.0 + 0.5) as u8;
        let o = i * 4;
        if a > 1e-5 && a_u8 > 0 {
            out_rgba[o] = ((p[0] / a).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            out_rgba[o + 1] = ((p[1] / a).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            out_rgba[o + 2] = ((p[2] / a).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            out_rgba[o + 3] = a_u8;
        }
    }
    out_rgba
}

/// Composite 1..=8 leaf sprites into a premultiplied `canvas_w × canvas_h` top-down f32 buffer,
/// matching `fs_sprite_atlas` + `WgpuCompositor::BLEND_STATES` bit-for-bit.
pub fn cpu_composite_small_group_premul(
    canvas_w: u32,
    canvas_h: u32,
    sprites: &[CpuCompositeSprite<'_>],
) -> Option<Vec<[f32; 4]>> {
    if canvas_w == 0 || canvas_h == 0 || canvas_w > 128 || canvas_h > 128 || sprites.is_empty() {
        return None;
    }
    let cw = canvas_w as usize;
    let ch = canvas_h as usize;
    let mut canvas = vec![[0.0f32; 4]; cw * ch];

    for sp in sprites {
        if sp.width == 0
            || sp.height == 0
            || sp.offset_x.checked_add(sp.width)? > canvas_w
            || sp.offset_y.checked_add(sp.height)? > canvas_h
        {
            return None;
        }
        let sw = sp.width as usize;
        let sh = sp.height as usize;
        if sp.straight_rgba.len() < sw.checked_mul(sh)?.checked_mul(4)? {
            return None;
        }
        let tr = f32::from((sp.tint_rgba & 0xFF) as u8) * (1.0 / 255.0);
        let tg = f32::from(((sp.tint_rgba >> 8) & 0xFF) as u8) * (1.0 / 255.0);
        let tb = f32::from(((sp.tint_rgba >> 16) & 0xFF) as u8) * (1.0 / 255.0);
        let ta = f32::from(((sp.tint_rgba >> 24) & 0xFF) as u8) * (1.0 / 255.0);
        let has_cm = !sp.color_matrices.is_empty();
        let sp_alpha = sp.alpha.clamp(0.0, 1.0);
        let top_y = (canvas_h - sp.offset_y - sp.height) as usize;
        let left_x = sp.offset_x as usize;

        for sy in 0..sh {
            let cy = top_y + sy;
            let dst_row = cy * cw + left_x;
            let src_row = sy * sw;
            for sx in 0..sw {
                let so = (src_row + sx) * 4;
                let mut c = [
                    f32::from(sp.straight_rgba[so]) * (1.0 / 255.0),
                    f32::from(sp.straight_rgba[so + 1]) * (1.0 / 255.0),
                    f32::from(sp.straight_rgba[so + 2]) * (1.0 / 255.0),
                    f32::from(sp.straight_rgba[so + 3]) * (1.0 / 255.0),
                ];
                if has_cm {
                    for cm in sp.color_matrices {
                        let nr = (c[0] * cm.cm0[0]
                            + c[1] * cm.cm1[0]
                            + c[2] * cm.cm2[0]
                            + c[3] * cm.cm3[0]
                            + cm.cm_offset[0])
                            .clamp(0.0, 1.0);
                        let ng = (c[0] * cm.cm0[1]
                            + c[1] * cm.cm1[1]
                            + c[2] * cm.cm2[1]
                            + c[3] * cm.cm3[1]
                            + cm.cm_offset[1])
                            .clamp(0.0, 1.0);
                        let nb = (c[0] * cm.cm0[2]
                            + c[1] * cm.cm1[2]
                            + c[2] * cm.cm2[2]
                            + c[3] * cm.cm3[2]
                            + cm.cm_offset[2])
                            .clamp(0.0, 1.0);
                        let na = (c[0] * cm.cm0[3]
                            + c[1] * cm.cm1[3]
                            + c[2] * cm.cm2[3]
                            + c[3] * cm.cm3[3]
                            + cm.cm_offset[3])
                            .clamp(0.0, 1.0);
                        c = [
                            (nr * 255.0 + 0.5).floor() * (1.0 / 255.0),
                            (ng * 255.0 + 0.5).floor() * (1.0 / 255.0),
                            (nb * 255.0 + 0.5).floor() * (1.0 / 255.0),
                            (na * 255.0 + 0.5).floor() * (1.0 / 255.0),
                        ];
                    }
                } else {
                    c = [c[0] * tr, c[1] * tg, c[2] * tb, c[3] * ta];
                }
                let sa = (c[3] * sp_alpha).clamp(0.0, 1.0);
                if sa <= 0.0 && sp.blend_bucket != 0 {
                    continue;
                }
                let src = [c[0] * sa, c[1] * sa, c[2] * sa, sa];
                let dst = &mut canvas[dst_row + sx];
                match sp.blend_bucket {
                    1 => {
                        // BLEND_ADD
                        dst[0] = (dst[0] + src[0]).clamp(0.0, 1.0);
                        dst[1] = (dst[1] + src[1]).clamp(0.0, 1.0);
                        dst[2] = (dst[2] + src[2]).clamp(0.0, 1.0);
                        dst[3] = (dst[3] + src[3]).clamp(0.0, 1.0);
                    }
                    2 => {
                        // BLEND_SUBTRACT
                        dst[0] = (dst[0] - src[0]).clamp(0.0, 1.0);
                        dst[1] = (dst[1] - src[1]).clamp(0.0, 1.0);
                        dst[2] = (dst[2] - src[2]).clamp(0.0, 1.0);
                    }
                    3 => {
                        // BLEND_MULTIPLY (Dst * src.rgb + OneMinusSrcAlpha * dst.rgb)
                        let inv_a = 1.0 - src[3];
                        dst[0] = (src[0] * dst[0] + dst[0] * inv_a).clamp(0.0, 1.0);
                        dst[1] = (src[1] * dst[1] + dst[1] * inv_a).clamp(0.0, 1.0);
                        dst[2] = (src[2] * dst[2] + dst[2] * inv_a).clamp(0.0, 1.0);
                    }
                    4 => {
                        // BLEND_INSET_OVERLAY (source-atop: src.rgb * dst.a + dst.rgb * (1 - src.a))
                        let inv_a = 1.0 - src[3];
                        let da = dst[3];
                        dst[0] = (src[0] * da + dst[0] * inv_a).clamp(0.0, 1.0);
                        dst[1] = (src[1] * da + dst[1] * inv_a).clamp(0.0, 1.0);
                        dst[2] = (src[2] * da + dst[2] * inv_a).clamp(0.0, 1.0);
                    }
                    _ => {
                        // Normal premultiplied source-over
                        let inv_a = 1.0 - src[3];
                        dst[0] = src[0] + dst[0] * inv_a;
                        dst[1] = src[1] + dst[1] * inv_a;
                        dst[2] = src[2] + dst[2] * inv_a;
                        dst[3] = src[3] + dst[3] * inv_a;
                    }
                }
            }
        }
    }
    Some(canvas)
}

/// Evaluate a chain of static-icon `displace` and `layer` filters on a premultiplied top-down
/// `src_w × src_h` buffer, matching `fs_displace` and `fs_layer_filter` (`shaders.wgsl`) bit-for-bit.
///
/// If `stages` is empty, unpremultiplies `src_premul` directly with `pad = 0`.
/// Returns `(out_w, out_h, pad, straight_rgba8)` where the output quad sits at
/// `[pos_x - pad, pos_y - pad, out_w, out_h]`.
pub fn cpu_eval_static_icon_filter_chain_premul(
    src_premul: &[[f32; 4]],
    src_w: u32,
    src_h: u32,
    pivot_rel: [f32; 2],
    stages: &[CpuFilterStage<'_>],
) -> Option<(u32, u32, u32, Vec<u8>)> {
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let expected = (src_w as usize).checked_mul(src_h as usize)?;
    if src_premul.len() < expected {
        return None;
    }
    if stages.is_empty() {
        return Some((src_w, src_h, 0, premul_to_straight_rgba8(&src_premul[..expected])));
    }

    let mut displace_pad = 0.0f32;
    let mut layer_overhang = 0.0f32;
    let src_wf = src_w as f32;
    let src_hf = src_h as f32;
    for st in stages {
        match st {
            CpuFilterStage::Displace(s) => {
                if !s.size.is_finite() || !s.x.is_finite() || !s.y.is_finite() || s.size.abs() > 32.0 {
                    return None;
                }
                displace_pad += s.size.abs();
            }
            CpuFilterStage::Layer {
                mask,
                x,
                y,
                blend_mode,
                underlay,
                ..
            } => {
                if !x.is_finite() || !y.is_finite() || x.abs() > 32.0 || y.abs() > 32.0 {
                    return None;
                }
                if *underlay || *blend_mode <= 2 {
                    let mw = mask.width.max(1) as f32;
                    let mh = mask.height.max(1) as f32;
                    let min_x = pivot_rel[0] + *x - mw * 0.5;
                    let max_x = pivot_rel[0] + *x + mw * 0.5;
                    let min_y = pivot_rel[1] + *y - mh * 0.5;
                    let max_y = pivot_rel[1] + *y + mh * 0.5;
                    layer_overhang = layer_overhang
                        .max(-min_x)
                        .max(max_x - src_wf)
                        .max(-min_y)
                        .max(max_y - src_hf);
                }
            }
        }
    }
    let pad = ((displace_pad + layer_overhang.max(0.0)).ceil() as u32).min(32);
    let out_w = src_w.checked_add(pad.saturating_mul(2))?;
    let out_h = src_h.checked_add(pad.saturating_mul(2))?;
    if out_w > 256 || out_h > 256 {
        return None;
    }

    let n_px = (out_w as usize) * (out_h as usize);
    let mut cur = vec![[0.0f32; 4]; n_px];
    let mut next = vec![[0.0f32; 4]; n_px];

    for sy in 0..src_h as usize {
        let src_off = sy * (src_w as usize);
        let dst_off = (sy + pad as usize) * (out_w as usize) + (pad as usize);
        cur[dst_off..dst_off + src_w as usize]
            .copy_from_slice(&src_premul[src_off..src_off + src_w as usize]);
    }

    let pad_fl = pad as f32;
    let out_wf = out_w as f32;
    let out_hf = out_h as f32;

    for stage in stages {
        match stage {
            CpuFilterStage::Displace(spec) => {
                let mask_w = spec.mask.width.max(1);
                let mask_h = spec.mask.height.max(1);
                let mask_wf = mask_w as f32;
                let mask_hf = mask_h as f32;
                let mask_rgba = &spec.mask.premul_rgba;
                if mask_rgba.len() < (mask_w as usize) * (mask_h as usize) * 4 {
                    return None;
                }
                let overlay_flag = (spec.flags & 1) != 0;

                for oy in 0..out_h {
                    let oyf = oy as f32 + 0.5;
                    let ry = (src_hf + pad_fl) - oyf;
                    let my = mask_hf - ((ry - pivot_rel[1]) + mask_hf * 0.5 - spec.y);
                    let row_base = (oy as usize) * (out_w as usize);
                    for ox in 0..out_w {
                        let oxf = ox as f32 + 0.5;
                        let rx = oxf - pad_fl;
                        let mx = (rx - pivot_rel[0]) + mask_wf * 0.5 - spec.x;

                        let (pull_x, pull_y) =
                            if mx >= 0.0 && mx <= mask_wf && my >= 0.0 && my <= mask_hf {
                                let raw =
                                    sample_bilinear_u8_clamp(mask_rgba, mask_w, mask_h, mx, my);
                                let ms = if raw[3] > 1e-5 {
                                    [raw[0] / raw[3], raw[1] / raw[3], raw[2] / raw[3], raw[3]]
                                } else {
                                    [0.0; 4]
                                };
                                let scale = (255.0 / 128.0) * spec.size * ms[3];
                                (
                                    (ms[0] - 128.0 / 255.0) * scale,
                                    -(ms[1] - 128.0 / 255.0) * scale,
                                )
                            } else {
                                (0.0, 0.0)
                            };

                        let src_ox = oxf + pull_x;
                        let src_oy = oyf - pull_y;
                        let disp = if src_ox >= 0.0
                            && src_ox <= out_wf
                            && src_oy >= 0.0
                            && src_oy <= out_hf
                        {
                            sample_bilinear_f32_clamp(&cur, out_w, out_h, src_ox, src_oy)
                        } else {
                            [0.0; 4]
                        };

                        let idx = row_base + ox as usize;
                        next[idx] = if overlay_flag {
                            let orig = cur[idx];
                            let inv_a = 1.0 - disp[3];
                            [
                                disp[0] + orig[0] * inv_a,
                                disp[1] + orig[1] * inv_a,
                                disp[2] + orig[2] * inv_a,
                                disp[3] + orig[3] * inv_a,
                            ]
                        } else {
                            disp
                        };
                    }
                }
            }
            CpuFilterStage::Layer {
                mask,
                x,
                y,
                blend_mode,
                underlay,
                color,
            } => {
                let mask_w = mask.width.max(1);
                let mask_h = mask.height.max(1);
                let mask_wf = mask_w as f32;
                let mask_hf = mask_h as f32;
                let mask_rgba = &mask.premul_rgba;
                if mask_rgba.len() < (mask_w as usize) * (mask_h as usize) * 4 {
                    return None;
                }
                let bm = *blend_mode;
                let is_underlay = *underlay;
                let col = *color;

                for oy in 0..out_h {
                    let oyf = oy as f32 + 0.5;
                    let ry = (src_hf + pad_fl) - oyf;
                    let my = mask_hf - ((ry - pivot_rel[1]) + mask_hf * 0.5 - *y);
                    let row_base = (oy as usize) * (out_w as usize);
                    let y_in = my >= 0.0 && my <= mask_hf;
                    for ox in 0..out_w {
                        let idx = row_base + ox as usize;
                        let base = cur[idx];
                        let oxf = ox as f32 + 0.5;
                        let rx = oxf - pad_fl;
                        let mx = (rx - pivot_rel[0]) + mask_wf * 0.5 - *x;
                        let lraw = if y_in && mx >= 0.0 && mx <= mask_wf {
                            sample_bilinear_u8_clamp(mask_rgba, mask_w, mask_h, mx, my)
                        } else {
                            [0.0; 4]
                        };
                        let lp = [
                            lraw[0] * col[0] * col[3],
                            lraw[1] * col[1] * col[3],
                            lraw[2] * col[2] * col[3],
                            (lraw[3] * col[3]).clamp(0.0, 1.0),
                        ];
                        next[idx] = if is_underlay {
                            let inv = 1.0 - base[3];
                            [
                                base[0] + lp[0] * inv,
                                base[1] + lp[1] * inv,
                                base[2] + lp[2] * inv,
                                base[3] + lp[3] * inv,
                            ]
                        } else if bm == 2 {
                            [
                                (base[0] + lp[0]).clamp(0.0, 1.0),
                                (base[1] + lp[1]).clamp(0.0, 1.0),
                                (base[2] + lp[2]).clamp(0.0, 1.0),
                                (base[3] + lp[3]).clamp(0.0, 1.0),
                            ]
                        } else if bm == 3 {
                            [
                                (base[0] - lp[0]).clamp(0.0, 1.0),
                                (base[1] - lp[1]).clamp(0.0, 1.0),
                                (base[2] - lp[2]).clamp(0.0, 1.0),
                                base[3],
                            ]
                        } else if bm == 4 {
                            let da = base[3];
                            if da <= 1e-5 {
                                [0.0; 4]
                            } else {
                                let sa = lp[3];
                                let s = if sa > 1e-5 {
                                    [
                                        (lp[0] / sa).clamp(0.0, 1.0),
                                        (lp[1] / sa).clamp(0.0, 1.0),
                                        (lp[2] / sa).clamp(0.0, 1.0),
                                    ]
                                } else {
                                    [0.0; 3]
                                };
                                let d = [
                                    (base[0] / da).clamp(0.0, 1.0),
                                    (base[1] / da).clamp(0.0, 1.0),
                                    (base[2] / da).clamp(0.0, 1.0),
                                ];
                                let m0 = d[0] + (d[0] * s[0] - d[0]) * sa;
                                let m1 = d[1] + (d[1] * s[1] - d[1]) * sa;
                                let m2 = d[2] + (d[2] * s[2] - d[2]) * sa;
                                [m0 * da, m1 * da, m2 * da, da]
                            }
                        } else if bm == 5 {
                            let inv = 1.0 - lp[3];
                            let da = base[3];
                            [
                                lp[0] * da + base[0] * inv,
                                lp[1] * da + base[1] * inv,
                                lp[2] * da + base[2] * inv,
                                da,
                            ]
                        } else {
                            let inv = 1.0 - lp[3];
                            [
                                lp[0] + base[0] * inv,
                                lp[1] + base[1] * inv,
                                lp[2] + base[2] * inv,
                                lp[3] + base[3] * inv,
                            ]
                        };
                    }
                }
            }
        }
        std::mem::swap(&mut cur, &mut next);
    }

    Some((out_w, out_h, pad, premul_to_straight_rgba8(&cur)))
}

/// Evaluate a chain of static-icon `displace` filters on a straight-RGBA8 sprite cell,
/// matching `fs_displace` (`shaders.wgsl`) bit-for-bit so the displaced bitmap can be
/// cached in Mega-Atlas and rendered in the single instanced sprite batch (eliminating
/// thousands of per-overlay offscreen `VkRenderPass`es on custom-height SS13 humans).
///
/// Returns `(out_w, out_h, pad, straight_rgba8)` where the output quad sits at
/// `[pos_x - pad, pos_y - pad, out_w, out_h]`.
pub fn cpu_eval_displace_chain(
    src_straight_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    pivot_rel: [f32; 2],
    specs: &[CpuDisplaceSpec<'_>],
) -> Option<(u32, u32, u32, Vec<u8>)> {
    if src_w == 0 || src_h == 0 || specs.is_empty() {
        return None;
    }
    let expected_len = (src_w as usize).checked_mul(src_h as usize)?.checked_mul(4)?;
    if src_straight_rgba.len() < expected_len {
        return None;
    }
    let mut premul = Vec::with_capacity((src_w as usize) * (src_h as usize));
    for px in src_straight_rgba[..expected_len].chunks_exact(4) {
        let a = f32::from(px[3]) * (1.0 / 255.0);
        premul.push([
            f32::from(px[0]) * (1.0 / 255.0) * a,
            f32::from(px[1]) * (1.0 / 255.0) * a,
            f32::from(px[2]) * (1.0 / 255.0) * a,
            a,
        ]);
    }
    let stages: Vec<CpuFilterStage<'_>> = specs
        .iter()
        .map(|s| {
            CpuFilterStage::Displace(CpuDisplaceSpec {
                mask: s.mask,
                x: s.x,
                y: s.y,
                size: s.size,
                flags: s.flags,
            })
        })
        .collect();
    cpu_eval_static_icon_filter_chain_premul(&premul, src_w, src_h, pivot_rel, &stages)
}

/// Build `PostUniformRaw` for `layer` filter.
/// Pass `origin_shift` for `icon=` layers and `[0.0, 0.0]` for viewport-aligned `render_source`.
pub fn build_layer_filter_uniform(
    logical_size: [f32; 2],
    f: &AppearanceFilter,
    layer_size: [f32; 2],
    origin_shift: [f32; 2],
) -> PostUniformRaw {
    let tr = f.transform.unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let inv = invert_linear_2x2(tr);
    let color = parse_filter_rgba(f.color.as_ref(), [1.0, 1.0, 1.0, 1.0]);
    let blend = f.blend_mode.unwrap_or(0);
    let underlay = (f.flags.unwrap_or(0) & 2) != 0;
    PostUniformRaw {
        logical_size,
        offset_xy: [
            origin_shift[0] + f.x.unwrap_or(0.0) + tr[2],
            origin_shift[1] + f.y.unwrap_or(0.0) + tr[5],
        ],
        p0: inv,
        p1: [
            layer_size[0].max(1.0),
            layer_size[1].max(1.0),
            f32::from(blend),
            if underlay { 1.0 } else { 0.0 },
        ],
        color,
    }
}

/// Build `PostUniformRaw` for `fs_transformed_relay`.
pub fn build_transformed_relay_uniform(
    logical_size: [f32; 2],
    offset_xy: [f32; 2],
    pivot: [f32; 2],
    transform: Option<Affine2D>,
    alpha: f32,
) -> PostUniformRaw {
    build_transformed_relay_uniform_aa(logical_size, offset_xy, pivot, transform, alpha, false)
}

/// Build `PostUniformRaw` for `fs_transformed_relay` with optional analytical pixel-art AA.
pub fn build_transformed_relay_uniform_aa(
    logical_size: [f32; 2],
    offset_xy: [f32; 2],
    pivot: [f32; 2],
    transform: Option<Affine2D>,
    alpha: f32,
    pixel_art_aa: bool,
) -> PostUniformRaw {
    let tr = transform.unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let inv = invert_linear_2x2(tr);
    // An affine map that collapses a quad to a line or a point covers no
    // pixels. The inverse helper's identity fallback would draw it full size.
    let det = tr[0] * tr[4] - tr[1] * tr[3];
    let alpha = if det.abs() < 1e-6 || !det.is_finite() {
        0.0
    } else {
        alpha
    };
    PostUniformRaw {
        logical_size,
        offset_xy: [offset_xy[0] + tr[2], offset_xy[1] + tr[5]],
        p0: inv,
        p1: [
            pivot[0],
            pivot[1],
            alpha.clamp(0.0, 1.0),
            if pixel_art_aa { 1.0 } else { 0.0 },
        ],
        color: [1.0; 4],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_relay_is_transparent_even_with_an_offset() {
        let alpha = |tr| {
            build_transformed_relay_uniform([480.0; 2], [0.0; 2], [240.0; 2], Some(tr), 0.8).p1[2]
        };
        assert_eq!(alpha([0., 0., -112., 0., 0., -112.]), 0.0);
        assert_eq!(alpha([1., 2., 0., 2., 4., 0.]), 0.0);
        assert_eq!(alpha([1e-4, 0., 0., 0., 1e-4, 0.]), 0.0);
        assert_eq!(alpha([f32::NAN, 0., 0., 0., 1., 0.]), 0.0);
        assert_eq!(alpha([-1., 0., 0., 0., 1., 0.]), 0.8);
        assert_eq!(alpha([0., -1., 0., 1., 0., 0.]), 0.8);
    }

    #[test]
    fn fractional_blur_matches_byond_edge() {
        // 516.1689: the first white pixel against #707070 is 221 after blur(0.75).
        let kernel = compute_gaussian_kernel(0.75);
        let coverage = 0.5 + 0.5 / kernel.total_weight;
        // The intermediate RGBA8 target quantizes alpha before compositing.
        let alpha = (255.0 * coverage).round() / 255.0;
        assert_eq!((112.0 + 143.0 * alpha).round(), 221.0);
    }

    #[test]
    fn inner_shadow_falloff_is_bounded_in_logical_pixels() {
        // An opaque 128 px square with a centered black inner shadow of
        // size -10 has intensity 133 at the edge and 255 at pixel 18.
        for scale in [1.0, 2.0, 3.0] {
            let k = drop_shadow_kernel(-10.0, scale);
            assert_eq!(k.radius, 18);
            let edge = 0.5 + 0.5 / k.total_weight;
            assert_eq!((edge * 255.0).round(), 133.0);
            assert_eq!(drop_shadow_kernel(10.0, scale).radius, 25);
        }
        assert_eq!(drop_shadow_kernel(-20.0, 0.5).radius, 9);
        assert_eq!(drop_shadow_kernel(-1.0, 1.0).radius, 3);
    }

    #[test]
    fn shadow_sign_and_opacity_survive_both_composite_paths() {
        let kernel = compute_gaussian_kernel(10.0);
        for size in [-10.0, 10.0] {
            let mut filter = AppearanceFilter {
                size: Some(size),
                color: Some(WireColor::Hex("#000000".into())),
                alpha: Some(255.0),
                ..Default::default()
            };
            for mode in [2, 4] {
                let u = build_drop_shadow_uniform([480.0; 2], &filter, kernel, mode, None);
                assert_eq!(u.p1[3] != 0.0, size < 0.0);
                assert_eq!(u.color[3], 1.0);
            }
            filter.color = Some(WireColor::Hex("#04080faa".into()));
            filter.alpha = Some(170.0);
            let u = build_drop_shadow_uniform([480.0; 2], &filter, kernel, 4, None);
            assert_eq!(u.color[3], 170.0 / 255.0);
        }
    }

    #[test]
    fn gaussian_kernel_weights_normalize_and_scale() {
        let k0 = compute_gaussian_kernel(0.0);
        assert_eq!(k0.radius, 0);
        assert_eq!(k0.total_weight, 1.0);

        let k4 = compute_gaussian_kernel(4.0);
        assert!(k4.radius >= 3 && k4.radius <= 32);
        assert!(k4.total_weight > 1.0);
        assert!(k4.ratio > 0.0 && k4.ratio < 1.0);
    }

    #[test]
    fn invert_linear_2x2_inverts_90_degree_rotation() {
        let rot90: Affine2D = [0.0, -1.0, 5.0, 1.0, 0.0, -3.0];
        let inv = invert_linear_2x2(rot90);
        assert!((inv[0] - 0.0).abs() < 1e-5);
        assert!((inv[1] - 1.0).abs() < 1e-5);
        assert!((inv[2] + 1.0).abs() < 1e-5);
        assert!((inv[3] - 0.0).abs() < 1e-5);
    }

    #[test]
    fn color_filter_uniform_preserves_color_space_code() {
        let f = AppearanceFilter {
            filter_type: Some("color".into()),
            color: Some(WireColor::Hex("#ff8040".into())),
            space: Some(2), // HSL
            ..Default::default()
        };
        let u = build_color_filter_uniform(&f).expect("valid color filter");
        assert!((u.params[0] - 2.0).abs() < 1e-5);
        assert!((u.cm0[0] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn spatial_filter_uniforms_anchor_on_sprite_origin_not_viewport_center() {
        let logical = [480.0, 480.0];
        let pivot = [80.0, 144.0];
        let shift = filter_origin_shift(logical, Some(pivot));
        assert_eq!(shift, [-160.0, -96.0]);
        assert_eq!(filter_origin_shift(logical, None), [0.0, 0.0]);

        let f_xy = AppearanceFilter {
            x: Some(4.0),
            y: Some(-6.0),
            size: Some(32.0),
            ..Default::default()
        };
        assert_eq!(
            build_rays_uniform(logical, &f_xy, false, shift).offset_xy,
            [-156.0, -102.0]
        );
        assert_eq!(
            build_alpha_mask_uniform(logical, &f_xy, [32.0, 32.0], shift).offset_xy,
            [-156.0, -102.0]
        );
        assert_eq!(
            build_alpha_mask_uniform(logical, &f_xy, logical, [0.0, 0.0]).offset_xy,
            [4.0, -6.0]
        );
        assert_eq!(
            build_displace_uniform(logical, &f_xy, [32.0, 32.0], shift).offset_xy,
            [-156.0, -102.0]
        );
        assert_eq!(
            build_layer_filter_uniform(logical, &f_xy, [32.0, 32.0], shift).offset_xy,
            [-156.0, -102.0]
        );
        assert_eq!(
            build_ripple_uniform(logical, &f_xy, shift).offset_xy,
            [-156.0, -102.0]
        );
        assert_eq!(
            build_wave_uniform(logical, &f_xy, shift).offset_xy,
            [-160.0, -96.0]
        );
        assert_eq!(
            build_directional_blur_uniform(logical, &f_xy, 0, shift).offset_xy,
            [-156.0, -102.0]
        );
        assert_eq!(
            build_directional_blur_uniform(logical, &f_xy, 1, shift).offset_xy,
            [-156.0, -102.0]
        );
        // motion_blur (mode 2) encodes velocity in offset_xy and MUST NOT add origin_shift!
        assert_eq!(
            build_directional_blur_uniform(logical, &f_xy, 2, shift).offset_xy,
            [4.0, -6.0]
        );
    }

    #[test]
    fn sprite_render_source_alpha_mask_aligns_star_scanline_onto_hologram_position() {
        // Reproduces TianGuan13 `/atom/proc/makeHologram()` on a 480x480 viewport:
        // - `*HoloScanline 0` (32x32) is shifted to [0..32, 0..32] in its offscreen slot (`src_pivot = [16, 16]`).
        // - `holo_pad_hologram` (32x32) stands at [240..272, 180..212] (`filter_origin = Some([256, 196])`).
        let logical = [480.0, 480.0];
        let src_pivot = [16.0, 16.0];
        let holo_origin = [240.0, 180.0];
        let holo_pivot = [holo_origin[0] + 16.0, holo_origin[1] + 16.0];
        let f = AppearanceFilter {
            filter_type: Some("alpha".into()),
            render_source: Some("*HoloScanline 0".into()),
            ..Default::default()
        };

        let shift = sprite_source_filter_shift(logical, Some(holo_pivot), src_pivot);
        assert_eq!(shift, [240.0, 180.0]);
        let u = build_alpha_mask_uniform(logical, &f, logical, shift);
        assert_eq!(u.offset_xy, [240.0, 180.0]);

        // Mirror `fs_alpha_mask` WGSL coordinate math:
        //   center_shift = (logical_size - mask_size) * 0.5
        //   mask_px = logical_px - center_shift - offset_xy
        let sample_mask_px = |offset_xy: [f32; 2], logical_px: [f32; 2]| -> [f32; 2] {
            let center_shift = [
                (u.logical_size[0] - u.p0[2]) * 0.5,
                (u.logical_size[1] - u.p0[3]) * 0.5,
            ];
            [
                logical_px[0] - center_shift[0] - offset_xy[0],
                logical_px[1] - center_shift[1] - offset_xy[1],
            ]
        };

        // Every pixel inside the hologram [240..272, 180..212] maps 1:1 onto `*HoloScanline 0` [0..32, 0..32].
        assert_eq!(sample_mask_px(u.offset_xy, [240.5, 180.5]), [0.5, 0.5]);
        assert_eq!(sample_mask_px(u.offset_xy, [256.0, 196.0]), [16.0, 16.0]);
        assert_eq!(sample_mask_px(u.offset_xy, [271.5, 211.5]), [31.5, 31.5]);

        // Oversized 64x64 hologram centers the 32x32 scanline on its [hx+32, hy+32] center.
        let shift_64 = sprite_source_filter_shift(logical, Some([272.0, 212.0]), src_pivot);
        assert_eq!(shift_64, [256.0, 196.0]);
        assert_eq!(sample_mask_px(shift_64, [272.0, 212.0]), [16.0, 16.0]);

        // Non-star sprite target at [100, 50] (`src_pivot = [116, 66]`) aligns onto hologram at [240, 180].
        let shift_nonstar = sprite_source_filter_shift(logical, Some(holo_pivot), [116.0, 66.0]);
        assert_eq!(shift_nonstar, [140.0, 130.0]);
        assert_eq!(sample_mask_px(shift_nonstar, [240.5, 180.5]), [100.5, 50.5]);

        // Plane-level consumer (`filter_origin = None`) centers the sprite target on viewport center.
        let shift_plane = sprite_source_filter_shift(logical, None, src_pivot);
        assert_eq!(shift_plane, [224.0, 224.0]);
        assert_eq!(sample_mask_px(shift_plane, [240.0, 240.0]), [16.0, 16.0]);

        // Rotated `layer` filter on a sprite target preserves `src_pivot` at `holo_pivot` in `fs_layer_filter`.
        let rot90 = [0.0, -1.0, 0.0, 1.0, 0.0, 0.0];
        let layer_shift = sprite_source_layer_shift(logical, Some(holo_pivot), src_pivot, Some(rot90));
        let fl = AppearanceFilter {
            filter_type: Some("layer".into()),
            render_source: Some("*HoloScanline 0".into()),
            transform: Some(rot90),
            ..Default::default()
        };
        let ul = build_layer_filter_uniform(logical, &fl, logical, layer_shift);
        // Mirror `fs_layer_filter`:
        //   center = logical_size * 0.5 + offset_xy
        //   local = inv * (logical_px - center) + layer_size * 0.5
        let layer_local = |logical_px: [f32; 2]| -> [f32; 2] {
            let center = [logical[0] * 0.5 + ul.offset_xy[0], logical[1] * 0.5 + ul.offset_xy[1]];
            let rel = [logical_px[0] - center[0], logical_px[1] - center[1]];
            [
                ul.p0[0] * rel[0] + ul.p0[1] * rel[1] + ul.p1[0] * 0.5,
                ul.p0[2] * rel[0] + ul.p0[3] * rel[1] + ul.p1[1] * 0.5,
            ]
        };
        assert_eq!(layer_local(holo_pivot), src_pivot);
        // Stepping +4 in X on destination rotates to -4 in Y on source (inv of 90° CCW).
        assert_eq!(layer_local([holo_pivot[0] + 4.0, holo_pivot[1]]), [16.0, 12.0]);
    }
}

#[test]
fn packed_bloom_threshold_preserves_leading_zeroes() {
    for (n, expected) in [
        (255., [0., 0., 1.]),
        (-65535., [0., 1., 1.]),
        (16711680., [1., 0., 0.]),
    ] {
        let f = AppearanceFilter {
            threshold: Some(ThresholdValue::Num(n)),
            ..Default::default()
        };
        assert_eq!(parse_bloom_threshold(&f), expected);
    }
}

#[test]
fn cpu_eval_displace_chain_matches_shader_pull_signs_and_chaining() {
    // Build a 4x4 sprite with a single bright red pixel at top-down (1, 2).
    let mut src = vec![0u8; 4 * 4 * 4];
    let set_px = |buf: &mut [u8], w: usize, x: usize, y: usize, rgba: [u8; 4]| {
        let o = (y * w + x) * 4;
        buf[o..o + 4].copy_from_slice(&rgba);
    };
    set_px(&mut src, 4, 1, 2, [255, 0, 0, 255]);

    // 1. Neutral mask (R=128, G=128, A=255) leaves the pixel at its exact padded position.
    let neutral_mask = CpuFilterMask {
        width: 4,
        height: 4,
        premul_rgba: [128u8, 128, 0, 255].repeat(16),
    };
    let (ow, oh, pad, out) = cpu_eval_displace_chain(
        &src,
        4,
        4,
        [2.0, 2.0],
        &[CpuDisplaceSpec {
            mask: &neutral_mask,
            x: 0.0,
            y: 0.0,
            size: 1.0,
            flags: 0,
        }],
    )
    .expect("neutral displace");
    assert_eq!((ow, oh, pad), (6, 6, 1));
    let px_at = |buf: &[u8], w: usize, x: usize, y: usize| -> [u8; 4] {
        let o = (y * w + x) * 4;
        [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
    };
    assert_eq!(px_at(&out, 6, 1 + 1, 2 + 1), [255, 0, 0, 255]);

    // 2. Green = 255 mask (size = 1): matches fs_displace pull_y = -(1 - 128/255)*(255/128)*1 ~= -1,
    //    so uv2.y = in.uv.y + 1/h (samples LOWER row oy+1, shifting the sprite UP by 1 row!).
    let shift_up_mask = CpuFilterMask {
        width: 4,
        height: 4,
        premul_rgba: [128u8, 255, 0, 255].repeat(16),
    };
    let (ow2, oh2, pad2, out2) = cpu_eval_displace_chain(
        &src,
        4,
        4,
        [2.0, 2.0],
        &[CpuDisplaceSpec {
            mask: &shift_up_mask,
            x: 0.0,
            y: 0.0,
            size: 1.0,
            flags: 0,
        }],
    )
    .expect("shift-up displace");
    assert_eq!((ow2, oh2, pad2), (6, 6, 1));
    // Output pixel at (2, 2) samples src_oy = 2.5 - (-1) = 3.5 -> row 3 (orig row 2)!
    let shifted = px_at(&out2, 6, 2, 2);
    assert!(shifted[0] > 240 && shifted[3] > 240, "expected red pixel shifted up 1 row, got {shifted:?}");

    // 3. Chaining two size=1 masks shifts UP by 2 rows (total pad=2, out=8x8).
    let (ow3, oh3, pad3, out3) = cpu_eval_displace_chain(
        &src,
        4,
        4,
        [2.0, 2.0],
        &[
            CpuDisplaceSpec {
                mask: &shift_up_mask,
                x: 0.0,
                y: 0.0,
                size: 1.0,
                flags: 0,
            },
            CpuDisplaceSpec {
                mask: &shift_up_mask,
                x: 0.0,
                y: 0.0,
                size: 1.0,
                flags: 0,
            },
        ],
    )
    .expect("chained displace");
    assert_eq!((ow3, oh3, pad3), (8, 8, 2));
    // Original pixel at (1+2, 2+2) = (3, 4) shifts up 2 rows -> (3, 2)!
    let chained = px_at(&out3, 8, 3, 2);
    assert!(chained[0] > 235 && chained[3] > 235, "expected red pixel shifted up 2 rows, got {chained:?}");
}
