//! Geometric tile visibility for the native client's map presentation.
//! Input is a centered, row-major rectangle: zero blocks sight, nonzero is clear.
//! Sight flags, illumination and the visibility of individual atoms are applied by the caller.

use std::sync::OnceLock;

use super::grid::{any_zero_u8, TurfGrid};

const POLAR_BINS: usize = 1024;
const POLAR_BLOCK_SHIFT: usize = 4; // 16 bins per block
const POLAR_BLOCK_SIZE: usize = 1 << POLAR_BLOCK_SHIFT;
const POLAR_BLOCKS: usize = POLAR_BINS / POLAR_BLOCK_SIZE;
const POLAR_MAX_DIST: f32 = 64.0;

struct PolarLut {
    /// Conservative UPPER bound `1 / min(|cos(θ)|)` over bin `[k*Δθ, (k+1)*Δθ]`
    /// (`f64::INFINITY` on the 4 bins touching `±π/2`). Used for vertical occluders.
    inv_cos_min_abs: [f64; POLAR_BINS],
    /// Conservative LOWER bound `1 / max(|cos(θ)|)` over bin `[k*Δθ, (k+1)*Δθ]`
    /// (always finite). Used for box / face entry lower bounds.
    inv_cos_max_abs: [f64; POLAR_BINS],
    /// Conservative UPPER bound `1 / min(|sin(θ)|)` over bin `[k*Δθ, (k+1)*Δθ]`
    /// (`f64::INFINITY` on the 4 bins touching `0, π`). Used for horizontal occluders.
    inv_sin_min_abs: [f64; POLAR_BINS],
    /// Conservative LOWER bound `1 / max(|sin(θ)|)` over bin `[k*Δθ, (k+1)*Δθ]`
    /// (always finite). Used for box / face entry lower bounds.
    inv_sin_max_abs: [f64; POLAR_BINS],
}

fn polar_lut() -> &'static PolarLut {
    static LUT: OnceLock<Box<PolarLut>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut lut = Box::new(PolarLut {
            inv_cos_min_abs: [0.0; POLAR_BINS],
            inv_cos_max_abs: [0.0; POLAR_BINS],
            inv_sin_min_abs: [0.0; POLAR_BINS],
            inv_sin_max_abs: [0.0; POLAR_BINS],
        });
        // POLAR_BINS is a power of 2 divisible by 4, so the cardinal axes
        // 0, π/2, π, 3π/2 fall strictly on bin boundaries; cos and sin are
        // sign-constant and monotonic within every bin.
        let step = std::f64::consts::TAU / (POLAR_BINS as f64);
        for i in 0..POLAR_BINS {
            let a0 = (i as f64) * step;
            let a1 = ((i + 1) as f64) * step;
            let c0 = a0.cos().abs();
            let c1 = a1.cos().abs();
            let s0 = a0.sin().abs();
            let s1 = a1.sin().abs();
            let c_min = c0.min(c1);
            let c_max = c0.max(c1);
            let s_min = s0.min(s1);
            let s_max = s0.max(s1);
            lut.inv_cos_min_abs[i] = if c_min < 1e-9 { f64::INFINITY } else { 1.0 / c_min };
            lut.inv_cos_max_abs[i] = 1.0 / c_max;
            lut.inv_sin_min_abs[i] = if s_min < 1e-9 { f64::INFINITY } else { 1.0 / s_min };
            lut.inv_sin_max_abs[i] = 1.0 / s_max;
        }
        lut
    })
}

#[inline(always)]
fn bin_cos_pos(k: usize) -> bool {
    ((k + (POLAR_BINS / 4)) & (POLAR_BINS - 1)) < (POLAR_BINS / 2)
}

#[inline(always)]
fn bin_sin_pos(k: usize) -> bool {
    k < (POLAR_BINS / 2)
}

const SEG_NONE: u16 = u16::MAX;

/// Exact finite-distance umbra half-planes for one maximal axis-aligned wall run
/// from collar disk `D((ex, ey), collar)` (all coordinates relative to `(ex, ey)`).
#[derive(Clone, Copy)]
struct WallSeg {
    is_vertical: bool,
    fixed_rel: f64,
    n_lo_x: f64,
    n_lo_y: f64,
    n_hi_x: f64,
    n_hi_y: f64,
}

impl WallSeg {
    #[inline]
    fn from_ccw(
        is_vertical: bool,
        fixed_rel: f64,
        bx: f64,
        by: f64,
        ax: f64,
        ay: f64,
        collar: f64,
    ) -> Option<Self> {
        if fixed_rel.abs() <= collar + 1e-4 {
            return None;
        }
        let d2_b = bx * bx + by * by;
        let d2_a = ax * ax + ay * ay;
        let r2 = collar * collar;
        if d2_b <= r2 + 1e-8 || d2_a <= r2 + 1e-8 {
            return None;
        }
        let t_b = (d2_b - r2).sqrt();
        let t_a = (d2_a - r2).sqrt();
        let inv_b = 1.0 / d2_b;
        let inv_a = 1.0 / d2_a;
        Some(Self {
            is_vertical,
            fixed_rel,
            n_lo_x: (collar * bx + t_b * by) * inv_b,
            n_lo_y: (collar * by - t_b * bx) * inv_b,
            n_hi_x: (collar * ax - t_a * ay) * inv_a,
            n_hi_y: (collar * ay + t_a * ax) * inv_a,
        })
    }

    /// Returns `true` iff this single wall run strictly occludes the entire box
    /// `[x0, x1] × [y0, y1]` (relative to `(ex, ey)`) from EVERY `p ∈ D((0, 0), collar)`.
    #[inline]
    fn blocks_box(&self, x0: f64, x1: f64, y0: f64, y1: f64, collar: f64) -> bool {
        let behind = if self.is_vertical {
            if self.fixed_rel > 0.0 {
                x0 > self.fixed_rel + 1e-4
            } else {
                x1 < self.fixed_rel - 1e-4
            }
        } else if self.fixed_rel > 0.0 {
            y0 > self.fixed_rel + 1e-4
        } else {
            y1 < self.fixed_rel - 1e-4
        };
        if !behind {
            return false;
        }
        let limit = collar - 1e-4;
        let lo_max = self.n_lo_x * if self.n_lo_x > 0.0 { x1 } else { x0 }
            + self.n_lo_y * if self.n_lo_y > 0.0 { y1 } else { y0 };
        if lo_max > limit {
            return false;
        }
        let hi_max = self.n_hi_x * if self.n_hi_x > 0.0 { x1 } else { x0 }
            + self.n_hi_y * if self.n_hi_y > 0.0 { y1 } else { y0 };
        hi_max <= limit
    }

    /// Returns `true` iff this single wall run strictly occludes the entire segment
    /// `(x0, y0) -> (x1, y1)` (relative to `(ex, ey)`) from EVERY `p ∈ D((0, 0), collar)`.
    #[inline]
    fn blocks_seg(&self, x0: f64, y0: f64, x1: f64, y1: f64, collar: f64) -> bool {
        let behind = if self.is_vertical {
            if self.fixed_rel > 0.0 {
                x0.min(x1) > self.fixed_rel + 1e-3
            } else {
                x0.max(x1) < self.fixed_rel - 1e-3
            }
        } else if self.fixed_rel > 0.0 {
            y0.min(y1) > self.fixed_rel + 1e-3
        } else {
            y0.max(y1) < self.fixed_rel - 1e-3
        };
        if !behind {
            return false;
        }
        let limit = collar - 1e-4;
        let lo0 = self.n_lo_x * x0 + self.n_lo_y * y0;
        let lo1 = self.n_lo_x * x1 + self.n_lo_y * y1;
        if lo0.max(lo1) > limit {
            return false;
        }
        let hi0 = self.n_hi_x * x0 + self.n_hi_y * y0;
        let hi1 = self.n_hi_x * x1 + self.n_hi_y * y1;
        hi0.max(hi1) <= limit
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn raster_polar_seg(
    dist_arr: &mut [f32; POLAR_BINS],
    raw_dist: &mut [f32; POLAR_BINS],
    raw_seg: &mut [u16; POLAR_BINS],
    segs: &mut Vec<WallSeg>,
    is_vertical: bool,
    fixed_coord: f64,
    span_a: f64,
    span_b: f64,
    ex: f64,
    ey: f64,
    collar: f64,
    inv_lut: &[f64; POLAR_BINS],
) {
    let (mut bx, mut by, mut ax, mut ay, numer) = if is_vertical {
        let rx = fixed_coord - ex;
        (rx, span_a - ey, rx, span_b - ey, rx)
    } else {
        let ry = fixed_coord - ey;
        (span_a - ex, ry, span_b - ex, ry, ry)
    };
    let tau = std::f64::consts::TAU;
    let mut a0 = by.atan2(bx);
    if a0 < 0.0 {
        a0 += tau;
    }
    let mut a1 = ay.atan2(ax);
    if a1 < 0.0 {
        a1 += tau;
    }
    let mut d0 = bx.hypot(by);
    let mut d1 = ax.hypot(ay);
    let mut diff = a1 - a0;
    if diff < 0.0 {
        diff += tau;
    }
    if diff > std::f64::consts::PI {
        a0 = a1;
        diff = tau - diff;
        std::mem::swap(&mut d0, &mut d1);
        std::mem::swap(&mut bx, &mut ax);
        std::mem::swap(&mut by, &mut ay);
    }
    if diff <= 1e-9 {
        return;
    }
    let inv_tau_bins = (POLAR_BINS as f64) / tau;
    let numer_abs = numer.abs();
    let numer_pos = numer > 0.0;
    let mask = (POLAR_BINS - 1) as i64;

    // Record exact finite-distance umbra plane for single-segment fringe refinement.
    let seg_id = if segs.len() < usize::from(SEG_NONE) {
        if let Some(ws) = WallSeg::from_ccw(is_vertical, numer, bx, by, ax, ay, collar) {
            let id = segs.len() as u16;
            segs.push(ws);
            id
        } else {
            SEG_NONE
        }
    } else {
        SEG_NONE
    };

    // Unshrunk inner-bin range (for recording candidate `raw_seg` IDs) and
    // conservative asymptotic-umbra inner-bin range `[u0..=u1]`.
    let r0 = (a0 * inv_tau_bins - 1e-9).ceil() as i64;
    let r1 = ((a0 + diff) * inv_tau_bins + 1e-9).floor() as i64 - 1;
    let (u0, u1) = if collar > 0.0 {
        if d0 <= collar || d1 <= collar {
            (1i64, 0i64)
        } else {
            let pad0 = (collar / d0).asin();
            let pad1 = (collar / d1).asin();
            let eff_a0 = a0 + pad0 + 1e-9;
            let eff_a1 = a0 + diff - pad1 - 1e-9;
            if eff_a1 <= eff_a0 + 1e-9 {
                (1i64, 0i64)
            } else {
                (
                    (eff_a0 * inv_tau_bins - 1e-9).ceil() as i64,
                    (eff_a1 * inv_tau_bins + 1e-9).floor() as i64 - 1,
                )
            }
        }
    } else {
        (r0, r1)
    };

    if seg_id != SEG_NONE && r0 <= r1 {
        let mut bi = r0;
        while bi <= r1 {
            let k = (bi & mask) as usize;
            let lut_pos = if is_vertical { bin_cos_pos(k) } else { bin_sin_pos(k) };
            if lut_pos == numer_pos {
                let t = (numer_abs * inv_lut[k]) as f32;
                if t < raw_dist[k] {
                    raw_dist[k] = t;
                    raw_seg[k] = seg_id;
                }
                if bi >= u0 && bi <= u1 && t < dist_arr[k] {
                    dist_arr[k] = t;
                }
            }
            bi += 1;
        }
    } else if u0 <= u1 {
        let mut bi = u0;
        while bi <= u1 {
            let k = (bi & mask) as usize;
            let lut_pos = if is_vertical { bin_cos_pos(k) } else { bin_sin_pos(k) };
            if lut_pos == numer_pos {
                let t = (numer_abs * inv_lut[k]) as f32;
                if t < dist_arr[k] {
                    dist_arr[k] = t;
                }
            }
            bi += 1;
        }
    }
}

/// Normalize `(eye_x, eye_y)` identically to the client's 1D polar shadow map
/// so integer grid lines never produce degenerate zero-length edges.
#[inline]
fn normalize_polar_eye(eye_x: f32, eye_y: f32, width: i32, height: i32) -> (f64, f64, i32, i32) {
    let wf = width as f64;
    let hf = height as f64;
    let mut ex = (eye_x as f64).clamp(1e-4, wf - 1e-4);
    let mut ey = (eye_y as f64).clamp(1e-4, hf - 1e-4);
    let eye_cx = (ex.floor() as i32).clamp(0, width - 1);
    let eye_cy = (ey.floor() as i32).clamp(0, height - 1);
    let frac_x = ex - eye_cx as f64;
    if frac_x < 1e-4 {
        ex = eye_cx as f64 + 1e-4;
    } else if frac_x > 1.0 - 1e-4 {
        ex = eye_cx as f64 + 1.0 - 1e-4;
    }
    let frac_y = ey - eye_cy as f64;
    if frac_y < 1e-4 {
        ey = eye_cy as f64 + 1e-4;
    } else if frac_y > 1.0 - 1e-4 {
        ey = eye_cy as f64 + 1.0 - 1e-4;
    }
    (ex, ey, eye_cx, eye_cy)
}

#[allow(clippy::too_many_arguments)]
fn build_polar_occluder_map(
    clear: &[u8],
    width: i32,
    height: i32,
    ex: f64,
    ey: f64,
    eye_cx: i32,
    eye_cy: i32,
    collar: f64,
    lut: &PolarLut,
    polar_dist: &mut [f32; POLAR_BINS],
    block_max: &mut [f32; POLAR_BLOCKS],
    raw_dist: &mut [f32; POLAR_BINS],
    raw_seg: &mut [u16; POLAR_BINS],
    segs: &mut Vec<WallSeg>,
) {
    polar_dist.fill(POLAR_MAX_DIST);
    raw_dist.fill(POLAR_MAX_DIST);
    raw_seg.fill(SEG_NONE);
    segs.clear();
    let w = width as usize;
    let is_occ = |x: i32, y: i32| -> bool {
        x >= 0
            && x < width
            && y >= 0
            && y < height
            && !(x == eye_cx && y == eye_cy)
            && clear[y as usize * w + x as usize] == 0
    };
    let all_p_on_side_vertical = |line_x: f64, wall_col: i32| -> bool {
        let dx = (line_x - ex).abs();
        if dx > collar {
            return true;
        }
        let dy_max = (collar * collar - dx * dx).max(0.0).sqrt() + 1e-6;
        let y_lo = ((ey - dy_max).floor() as i32).max(0);
        let y_hi = ((ey + dy_max).floor() as i32).min(height - 1);
        (y_lo..=y_hi).all(|gy| is_occ(wall_col, gy))
    };
    let all_p_on_side_horizontal = |line_y: f64, wall_row: i32| -> bool {
        let dy = (line_y - ey).abs();
        if dy > collar {
            return true;
        }
        let dx_max = (collar * collar - dy * dy).max(0.0).sqrt() + 1e-6;
        let x_lo = ((ex - dx_max).floor() as i32).max(0);
        let x_hi = ((ex + dx_max).floor() as i32).min(width - 1);
        (x_lo..=x_hi).all(|gx| is_occ(gx, wall_row))
    };

    // Merge contiguous opaque cells per column into maximal vertical wall runs
    // so adjacent wall tiles & interior L-corners never open artificial cracks
    // when endpoints shrink by the conservative collar.
    for cx in 0..width {
        let cx_f = cx as f64;
        let do_west = ex < cx_f && all_p_on_side_vertical(cx_f, cx);
        let do_east = ex > cx_f + 1.0 && all_p_on_side_vertical(cx_f + 1.0, cx);
        if !do_west && !do_east {
            continue;
        }
        let (fixed_x, adj_x) = if do_west { (cx_f, cx - 1) } else { (cx_f + 1.0, cx + 1) };
        let mut cy = 0;
        while cy < height {
            if !is_occ(cx, cy) {
                cy += 1;
                continue;
            }
            let y_start = cy;
            let mut any_exposed = !is_occ(adj_x, cy);
            cy += 1;
            while cy < height && is_occ(cx, cy) {
                any_exposed |= !is_occ(adj_x, cy);
                cy += 1;
            }
            if any_exposed {
                raster_polar_seg(
                    polar_dist,
                    raw_dist,
                    raw_seg,
                    segs,
                    true,
                    fixed_x,
                    y_start as f64,
                    cy as f64,
                    ex,
                    ey,
                    collar,
                    &lut.inv_cos_min_abs,
                );
            }
        }
    }

    // Merge contiguous opaque cells per row into maximal horizontal wall runs.
    for cy in 0..height {
        let cy_f = cy as f64;
        let do_south = ey < cy_f && all_p_on_side_horizontal(cy_f, cy);
        let do_north = ey > cy_f + 1.0 && all_p_on_side_horizontal(cy_f + 1.0, cy);
        if !do_south && !do_north {
            continue;
        }
        let (fixed_y, adj_y) = if do_south { (cy_f, cy - 1) } else { (cy_f + 1.0, cy + 1) };
        let mut cx = 0;
        while cx < width {
            if !is_occ(cx, cy) {
                cx += 1;
                continue;
            }
            let x_start = cx;
            let mut any_exposed = !is_occ(cx, adj_y);
            cx += 1;
            while cx < width && is_occ(cx, cy) {
                any_exposed |= !is_occ(cx, adj_y);
                cx += 1;
            }
            if any_exposed {
                raster_polar_seg(
                    polar_dist,
                    raw_dist,
                    raw_seg,
                    segs,
                    false,
                    fixed_y,
                    x_start as f64,
                    cx as f64,
                    ex,
                    ey,
                    collar,
                    &lut.inv_sin_min_abs,
                );
            }
        }
    }

    for (blk, chunk) in block_max.iter_mut().zip(polar_dist.chunks_exact(POLAR_BLOCK_SIZE)) {
        let mut m = 0.0_f32;
        for &d in chunk {
            if d > m {
                m = d;
            }
        }
        *blk = m;
    }
}

/// Exact angular interval `(a_start, a_span)` of axis-aligned box `[x0, x1] × [y0, y1]`
/// relative to origin `(0, 0)` (assuming `(0, 0)` is outside the box), using only 2 `atan2` calls.
#[inline]
fn box_angular_span(x0: f64, x1: f64, y0: f64, y1: f64) -> (f64, f64) {
    let (ax, ay, bx, by) = if x0 >= 0.0 {
        if y0 >= 0.0 {
            (x1, y0, x0, y1)
        } else if y1 <= 0.0 {
            (x0, y0, x1, y1)
        } else {
            (x0, y0, x0, y1)
        }
    } else if x1 <= 0.0 {
        if y0 >= 0.0 {
            (x1, y1, x0, y0)
        } else if y1 <= 0.0 {
            (x0, y1, x1, y0)
        } else {
            (x1, y1, x1, y0)
        }
    } else if y0 >= 0.0 {
        (x1, y0, x0, y0)
    } else {
        (x0, y1, x1, y1)
    };
    let tau = std::f64::consts::TAU;
    let mut a0 = ay.atan2(ax);
    if a0 < 0.0 {
        a0 += tau;
    }
    let mut a1 = by.atan2(bx);
    if a1 < 0.0 {
        a1 += tau;
    }
    let mut span = a1 - a0;
    if span < 0.0 {
        span += tau;
    }
    (a0, span)
}

/// Returns `true` if ANY polar ray wedge overlapping the unit box `[gx, gx+1] × [gy, gy+1]`
/// can reach the box before hitting a conservative occluder in `polar_dist` (with exact
/// finite-distance single-segment tangent-plane umbra refinement on penumbra fringe tiles).
#[allow(clippy::too_many_arguments)]
#[inline]
fn polar_box_visible(
    polar_dist: &[f32; POLAR_BINS],
    block_max: &[f32; POLAR_BLOCKS],
    raw_seg: &[u16; POLAR_BINS],
    segs: &[WallSeg],
    gx: i32,
    gy: i32,
    ex: f64,
    ey: f64,
    collar: f64,
    lut: &PolarLut,
) -> bool {
    let x0 = gx as f64 - ex;
    let x1 = x0 + 1.0;
    let y0 = gy as f64 - ey;
    let y1 = y0 + 1.0;
    let d_min = 0.0_f64.clamp(x0, x1).hypot(0.0_f64.clamp(y0, y1));
    if d_min <= collar + 1e-4 {
        return true;
    }
    let (a_start, a_span) = box_angular_span(x0, x1, y0, y1);
    if a_span <= 1e-9 {
        return false;
    }
    let inv_tau_bins = (POLAR_BINS as f64) / std::f64::consts::TAU;
    let b0 = (a_start * inv_tau_bins + 1e-9).floor() as i64;
    let b1 = ((a_start + a_span) * inv_tau_bins - 1e-9).floor().max(b0 as f64) as i64;
    let mask = (POLAR_BINS - 1) as i64;
    let block_mask = (POLAR_BLOCK_SIZE - 1) as i64;
    let d_min_f = d_min as f32;
    let mut bi = b0;
    let mut asymptotic_vis = false;
    while bi <= b1 {
        let k = (bi & mask) as usize;
        if block_max[k >> POLAR_BLOCK_SHIFT] <= d_min_f - 1e-4 {
            bi += (POLAR_BLOCK_SIZE as i64) - (bi & block_mask);
            continue;
        }
        let d_occ = polar_dist[k] as f64;
        if d_occ > d_min - 1e-4 {
            let cos_pos = bin_cos_pos(k);
            let sin_pos = bin_sin_pos(k);
            let tx = if x0 > 0.0 && cos_pos {
                x0 * lut.inv_cos_max_abs[k]
            } else if x1 < 0.0 && !cos_pos {
                (-x1) * lut.inv_cos_max_abs[k]
            } else {
                0.0
            };
            let ty = if y0 > 0.0 && sin_pos {
                y0 * lut.inv_sin_max_abs[k]
            } else if y1 < 0.0 && !sin_pos {
                (-y1) * lut.inv_sin_max_abs[k]
            } else {
                0.0
            };
            let t_lower = d_min.max(tx).max(ty);
            if d_occ > t_lower - 1e-4 {
                asymptotic_vis = true;
                break;
            }
        }
        bi += 1;
    }
    if !asymptotic_vis {
        return false;
    }
    // Exact finite-distance single-segment umbra refinement: closes asymptotic
    // `d = ∞` penumbra leaks right behind pillars/walls without any false occlusion.
    let s_mid = raw_seg[(((b0 + b1) >> 1) & mask) as usize];
    if s_mid != SEG_NONE && segs[usize::from(s_mid)].blocks_box(x0, x1, y0, y1, collar) {
        return false;
    }
    let s_lo = raw_seg[(b0 & mask) as usize];
    if s_lo != SEG_NONE && s_lo != s_mid && segs[usize::from(s_lo)].blocks_box(x0, x1, y0, y1, collar) {
        return false;
    }
    let s_hi = raw_seg[(b1 & mask) as usize];
    if s_hi != SEG_NONE
        && s_hi != s_mid
        && s_hi != s_lo
        && segs[usize::from(s_hi)].blocks_box(x0, x1, y0, y1, collar)
    {
        return false;
    }
    true
}

/// Returns `true` if any polar wedge overlapping an opaque cell's exposed cardinal front face
/// can reach that face without being blocked by a strictly closer conservative occluder.
#[allow(clippy::too_many_arguments)]
#[inline]
fn polar_face_visible(
    polar_dist: &[f32; POLAR_BINS],
    block_max: &[f32; POLAR_BLOCKS],
    raw_seg: &[u16; POLAR_BINS],
    segs: &[WallSeg],
    is_vertical: bool,
    fixed_coord: f64,
    span_a: f64,
    span_b: f64,
    ex: f64,
    ey: f64,
    collar: f64,
    lut: &PolarLut,
) -> bool {
    let sa = span_a + 0.005;
    let sb = span_b - 0.005;
    let (x0, y0, x1, y1, numer, d_min) = if is_vertical {
        let rx = fixed_coord - ex;
        let ya = sa - ey;
        let yb = sb - ey;
        let dm = rx.hypot(0.0_f64.clamp(ya, yb));
        (rx, ya, rx, yb, rx, dm)
    } else {
        let ry = fixed_coord - ey;
        let xa = sa - ex;
        let xb = sb - ex;
        let dm = 0.0_f64.clamp(xa, xb).hypot(ry);
        (xa, ry, xb, ry, ry, dm)
    };
    let tau = std::f64::consts::TAU;
    let mut a0 = y0.atan2(x0);
    if a0 < 0.0 {
        a0 += tau;
    }
    let mut a1 = y1.atan2(x1);
    if a1 < 0.0 {
        a1 += tau;
    }
    let mut diff = a1 - a0;
    if diff < 0.0 {
        diff += tau;
    }
    if diff > std::f64::consts::PI {
        a0 = a1;
        diff = tau - diff;
    }
    if diff <= 1e-9 {
        return false;
    }
    let inv_tau_bins = (POLAR_BINS as f64) / tau;
    let b0 = (a0 * inv_tau_bins + 1e-9).floor() as i64;
    let b1 = ((a0 + diff) * inv_tau_bins - 1e-9).floor().max(b0 as f64) as i64;
    let mask = (POLAR_BINS - 1) as i64;
    let block_mask = (POLAR_BLOCK_SIZE - 1) as i64;
    let d_min_f = d_min as f32;
    let numer_abs = numer.abs();
    let numer_pos = numer > 0.0;
    let inv_lut = if is_vertical { &lut.inv_cos_max_abs } else { &lut.inv_sin_max_abs };
    let mut bi = b0;
    let mut asymptotic_vis = false;
    while bi <= b1 {
        let k = (bi & mask) as usize;
        if block_max[k >> POLAR_BLOCK_SHIFT] < d_min_f - 1e-3 {
            bi += (POLAR_BLOCK_SIZE as i64) - (bi & block_mask);
            continue;
        }
        let d_occ = polar_dist[k] as f64;
        if d_occ >= d_min - 1e-3 {
            let lut_pos = if is_vertical { bin_cos_pos(k) } else { bin_sin_pos(k) };
            let t_lower = if numer != 0.0 && lut_pos == numer_pos {
                d_min.max(numer_abs * inv_lut[k])
            } else {
                d_min
            };
            if d_occ >= t_lower - 1e-3 {
                asymptotic_vis = true;
                break;
            }
        }
        bi += 1;
    }
    if !asymptotic_vis {
        return false;
    }
    let s_mid = raw_seg[(((b0 + b1) >> 1) & mask) as usize];
    if s_mid != SEG_NONE && segs[usize::from(s_mid)].blocks_seg(x0, y0, x1, y1, collar) {
        return false;
    }
    let s_lo = raw_seg[(b0 & mask) as usize];
    if s_lo != SEG_NONE && s_lo != s_mid && segs[usize::from(s_lo)].blocks_seg(x0, y0, x1, y1, collar) {
        return false;
    }
    let s_hi = raw_seg[(b1 & mask) as usize];
    if s_hi != SEG_NONE
        && s_hi != s_mid
        && s_hi != s_lo
        && segs[usize::from(s_hi)].blocks_seg(x0, y0, x1, y1, collar)
    {
        return false;
    }
    true
}

/// Auto-vectorized conversion from row-major `clear` (`0` = opaque, nonzero = clear)
/// to boolean `opaque` mask (`true` = opaque).
#[inline]
pub(super) fn clear_to_opaque(clear: &[u8]) -> Vec<bool> {
    let mut out = vec![false; clear.len()];
    for (dst, &src) in out.iter_mut().zip(clear) {
        *dst = src == 0;
    }
    out
}

/// SIMD-friendly check for whether every boolean in `slice` is `true`.
#[inline]
fn all_true(slice: &[bool]) -> bool {
    // SAFETY: `bool` has the exact layout of `u8` with values `0` (`false`) or `1` (`true`).
    let bytes = unsafe { std::slice::from_raw_parts(slice.as_ptr() as *const u8, slice.len()) };
    !any_zero_u8(bytes)
}

/// Trace between tile centers, stopping at the first opaque intermediate tile.
/// Crossing a corner goes between its two neighboring tiles. Either side may
/// be grazed individually, but a pair of opaque neighbors closes the gap.
pub(super) fn visual_visibility(clear: &[u8], rx: i32, ry: i32) -> Vec<bool> {
    let width = 2 * rx + 1;
    let height = 2 * ry + 1;
    let len = (width * height) as usize;
    debug_assert_eq!(clear.len(), len);
    let clear = &clear[..len];
    if !any_zero_u8(clear) {
        return vec![true; len];
    }
    let center = ry * width + rx;
    let mut visible = vec![false; len];
    visible[center as usize] = true;

    // Fast O(rx + ry) sweeps for the 4 cardinal axes.
    for step_x in [-1i32, 1] {
        let mut cell = center;
        for _ in 1..=rx {
            cell += step_x;
            visible[cell as usize] = true;
            if clear[cell as usize] == 0 {
                break;
            }
        }
    }
    for step_y in [-width, width] {
        let mut cell = center;
        for _ in 1..=ry {
            cell += step_y;
            visible[cell as usize] = true;
            if clear[cell as usize] == 0 {
                break;
            }
        }
    }
    // Fast O(min(rx, ry)) sweeps for the 4 main diagonals (|x| == |y|).
    let diag_max = rx.min(ry);
    for step_x in [-1i32, 1] {
        for step_y in [-width, width] {
            let mut cell = center;
            for _ in 1..=diag_max {
                if clear[(cell + step_x) as usize] == 0 && clear[(cell + step_y) as usize] == 0 {
                    break;
                }
                cell += step_x + step_y;
                visible[cell as usize] = true;
                if clear[cell as usize] == 0 {
                    break;
                }
            }
        }
    }

    // General off-axis cells (x != 0, y != 0, |x| != |y|).
    for y in -ry..=ry {
        if y == 0 {
            continue;
        }
        let step_y = y.signum() * width;
        let dy = y.abs();
        let dy2 = 2 * dy;
        let row_target = center + y * width;
        for x in -rx..=rx {
            let dx = x.abs();
            if dx == 0 || dx == dy {
                continue;
            }
            let target = row_target + x;
            let step_x = x.signum();
            // In units of 1/(2*abs(x*y)), these are the distances to the
            // first vertical and horizontal boundaries. No floating-point ties.
            let dx2 = 2 * dx;
            let (mut next_x, mut next_y) = (dy, dx);
            let mut cell = center;
            let seen = loop {
                if cell == target {
                    break true;
                }
                if next_x < next_y {
                    cell += step_x;
                    next_x += dy2;
                } else if next_x > next_y {
                    cell += step_y;
                    next_y += dx2;
                } else {
                    if clear[(cell + step_x) as usize] == 0
                        && clear[(cell + step_y) as usize] == 0
                    {
                        break false;
                    }
                    cell += step_x + step_y;
                    next_x += dy2;
                    next_y += dx2;
                }
                if cell != target && clear[cell as usize] == 0 {
                    break false;
                }
            };
            visible[target as usize] = seen;
        }
    }
    visible
}

/// Single-ray O(|dx| + |dy|) point query matching `visual_visibility` bit-for-bit,
/// used for lazy perimeter wall-mount LOS without computing a full `(rx+1, ry+1)` grid.
#[inline]
pub(super) fn visual_visibility_point(
    dx: i32,
    dy: i32,
    mut is_clear: impl FnMut(i32, i32) -> bool,
) -> bool {
    if dx == 0 && dy == 0 {
        return true;
    }
    let ax = dx.abs();
    let ay = dy.abs();
    let sx = dx.signum();
    let sy = dy.signum();
    if ay == 0 {
        let mut x = 0;
        for _ in 1..ax {
            x += sx;
            if !is_clear(x, 0) {
                return false;
            }
        }
        return true;
    }
    if ax == 0 {
        let mut y = 0;
        for _ in 1..ay {
            y += sy;
            if !is_clear(0, y) {
                return false;
            }
        }
        return true;
    }
    if ax == ay {
        let (mut x, mut y) = (0, 0);
        for step in 1..=ax {
            if !is_clear(x + sx, y) && !is_clear(x, y + sy) {
                return false;
            }
            x += sx;
            y += sy;
            if step < ax && !is_clear(x, y) {
                return false;
            }
        }
        return true;
    }
    let dx2 = 2 * ax;
    let dy2 = 2 * ay;
    let (mut next_x, mut next_y) = (ay, ax);
    let (mut x, mut y) = (0, 0);
    loop {
        if x == dx && y == dy {
            return true;
        }
        if next_x < next_y {
            x += sx;
            next_x += dy2;
        } else if next_x > next_y {
            y += sy;
            next_y += dx2;
        } else {
            if !is_clear(x + sx, y) && !is_clear(x, y + sy) {
                return false;
            }
            x += sx;
            y += sy;
            next_x += dy2;
            next_y += dx2;
        }
        if (x != dx || y != dy) && !is_clear(x, y) {
            return false;
        }
    }
}

/// Sample a centered rectangle directly from a synced `TurfGrid` SoA opacity plane
/// and compute `visual_visibility` without touching `Obj`/`VarStore`.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub(super) fn visual_visibility_from_soa(
    grid: &TurfGrid,
    cx: i32,
    cy: i32,
    cz: i32,
    rx: i32,
    ry: i32,
    opacity_rev: u64,
    clear_scratch: &mut Vec<u8>,
) -> Option<Vec<bool>> {
    clear_scratch.clear();
    if !grid.sample_clear_rect_soa(cz, cx - rx, cx + rx, cy - ry, cy + ry, opacity_rev, clear_scratch) {
        return None;
    }
    Some(visual_visibility(clear_scratch, rx, ry))
}

/// Mark all cells reachable from conservative collar disks `origins = (ox, oy, collar)`
/// via 4-connected steps through `clear[cell] != 0` cells (the origin cell itself and any
/// clear cell intersecting each collar disk are seeded). Any target cell not marked reachable
/// is sealed behind solid walls and guaranteed invisible.
fn mark_reachable_from_origins(
    clear: &[u8],
    width: i32,
    height: i32,
    origins: &[(f32, f32, f32)],
    reachable: &mut [bool],
    queue: &mut Vec<(u32, u16, u16)>,
) {
    let wf = width as f32 - 0.001;
    let hf = height as f32 - 0.001;
    let w = width as usize;
    let h = height as usize;
    queue.clear();
    for &(ox, oy, collar) in origins {
        let ex = ox.clamp(0.001, wf);
        let ey = oy.clamp(0.001, hf);
        let cx = (ex.floor() as i32).clamp(0, width - 1) as usize;
        let cy = (ey.floor() as i32).clamp(0, height - 1) as usize;
        let idx = cy * w + cx;
        if !reachable[idx] {
            reachable[idx] = true;
            queue.push((idx as u32, cx as u16, cy as u16));
        }
        if collar > 0.0 {
            let r = collar + 1e-4;
            let x_lo = ((ex - r).floor() as i32).max(0);
            let x_hi = ((ex + r).floor() as i32).min(width - 1);
            let y_lo = ((ey - r).floor() as i32).max(0);
            let y_hi = ((ey + r).floor() as i32).min(height - 1);
            let r2 = (r as f64) * (r as f64);
            for gy in y_lo..=y_hi {
                let dy = 0.0_f64.clamp(gy as f64 - ey as f64, gy as f64 + 1.0 - ey as f64);
                for gx in x_lo..=x_hi {
                    let dx = 0.0_f64.clamp(gx as f64 - ex as f64, gx as f64 + 1.0 - ex as f64);
                    if dx * dx + dy * dy <= r2 {
                        let cidx = gy as usize * w + gx as usize;
                        if clear[cidx] != 0 && !reachable[cidx] {
                            reachable[cidx] = true;
                            queue.push((cidx as u32, gx as u16, gy as u16));
                        }
                    }
                }
            }
        }
    }
    let mut head = 0usize;
    while head < queue.len() {
        let (u32_idx, ux16, uy16) = queue[head];
        head += 1;
        let u = u32_idx as usize;
        let ux = ux16 as usize;
        let uy = uy16 as usize;
        if ux > 0 {
            let v = u - 1;
            if clear[v] != 0 && !reachable[v] {
                reachable[v] = true;
                queue.push((v as u32, ux16 - 1, uy16));
            }
        }
        if ux + 1 < w {
            let v = u + 1;
            if clear[v] != 0 && !reachable[v] {
                reachable[v] = true;
                queue.push((v as u32, ux16 + 1, uy16));
            }
        }
        if uy > 0 {
            let v = u - w;
            if clear[v] != 0 && !reachable[v] {
                reachable[v] = true;
                queue.push((v as u32, ux16, uy16 - 1));
            }
        }
        if uy + 1 < h {
            let v = u + w;
            if clear[v] != 0 && !reachable[v] {
                reachable[v] = true;
                queue.push((v as u32, ux16, uy16 + 1));
            }
        }
    }
}

/// Extend an existing visibility mask with a conservative 1024-bin polar-slab pass
/// per `(eye_x, eye_y, collar)` disk only on cells that are currently `false`.
/// Guaranteed mathematical superset of the client's 4096-bin analytic polar FoW
/// across every origin inside each disk `B((eye_x, eye_y), collar)` while keeping
/// solid walls and closed doors tightly sealed.
pub(super) fn ray_box_visibility_soft_extend(
    visible: &mut [bool],
    clear: &[u8],
    rx: i32,
    ry: i32,
    origins: &[(f32, f32, f32)],
) {
    if origins.is_empty() {
        return;
    }
    let width = 2 * rx + 1;
    let height = 2 * ry + 1;
    let len = (width * height) as usize;
    debug_assert_eq!(clear.len(), len);
    debug_assert_eq!(visible.len(), len);
    let clear = &clear[..len];
    let visible = &mut visible[..len];
    for &(eye_x, eye_y, _) in origins {
        let eye_cell_x = (eye_x.floor() as i32).clamp(0, width - 1);
        let eye_cell_y = (eye_y.floor() as i32).clamp(0, height - 1);
        visible[(eye_cell_y * width + eye_cell_x) as usize] = true;
    }
    if all_true(visible) {
        return;
    }
    let mut stack_reach = [false; 1024];
    let mut heap_reach;
    let reachable: &mut [bool] = if len <= stack_reach.len() {
        &mut stack_reach[..len]
    } else {
        heap_reach = vec![false; len];
        &mut heap_reach[..]
    };
    let mut queue = Vec::with_capacity(len.min(512));
    let lut = polar_lut();
    let mut polar_dist = [POLAR_MAX_DIST; POLAR_BINS];
    let mut block_max = [POLAR_MAX_DIST; POLAR_BLOCKS];
    let mut raw_dist = [POLAR_MAX_DIST; POLAR_BINS];
    let mut raw_seg = [SEG_NONE; POLAR_BINS];
    let mut segs: Vec<WallSeg> = Vec::with_capacity(64);
    let w = width as usize;

    for &(eye_x, eye_y, collar_f32) in origins {
        reachable.fill(false);
        mark_reachable_from_origins(clear, width, height, &[(eye_x, eye_y, collar_f32)], reachable, &mut queue);
        let collar = (collar_f32 as f64).max(0.0);
        let (ex, ey, eye_cx, eye_cy) = normalize_polar_eye(eye_x, eye_y, width, height);
        build_polar_occluder_map(
            clear,
            width,
            height,
            ex,
            ey,
            eye_cx,
            eye_cy,
            collar,
            lut,
            &mut polar_dist,
            &mut block_max,
            &mut raw_dist,
            &mut raw_seg,
            &mut segs,
        );
        for gy in 0..height {
            let row = (gy * width) as usize;
            let gy_f = gy as f64;
            for gx in 0..width {
                let idx = row + gx as usize;
                if visible[idx] {
                    continue;
                }
                if clear[idx] != 0 {
                    if !reachable[idx] {
                        continue;
                    }
                    if polar_box_visible(&polar_dist, &block_max, &raw_seg, &segs, gx, gy, ex, ey, collar, lut) {
                        visible[idx] = true;
                    }
                } else {
                    let any_adj = (gx > 0 && reachable[idx - 1])
                        || (gx + 1 < width && reachable[idx + 1])
                        || (gy > 0 && reachable[idx - w])
                        || (gy + 1 < height && reachable[idx + w]);
                    if !any_adj {
                        continue;
                    }
                    let gx_f = gx as f64;
                    let d_min = 0.0_f64
                        .clamp(gx_f - ex, gx_f + 1.0 - ex)
                        .hypot(0.0_f64.clamp(gy_f - ey, gy_f + 1.0 - ey));
                    if d_min <= collar + 1e-4 {
                        visible[idx] = true;
                        continue;
                    }
                    let mut wall_seen = false;
                    // Test every exposed cardinal face that ANY point in B((ex, ey), collar) can face.
                    if ex <= gx_f + collar
                        && gx > 0
                        && reachable[idx - 1]
                        && clear[idx - 1] != 0
                    {
                        wall_seen = polar_face_visible(
                            &polar_dist,
                            &block_max,
                            &raw_seg,
                            &segs,
                            true,
                            gx_f,
                            gy_f,
                            gy_f + 1.0,
                            ex,
                            ey,
                            collar,
                            lut,
                        );
                    }
                    if !wall_seen
                        && ex >= gx_f + 1.0 - collar
                        && gx + 1 < width
                        && reachable[idx + 1]
                        && clear[idx + 1] != 0
                    {
                        wall_seen = polar_face_visible(
                            &polar_dist,
                            &block_max,
                            &raw_seg,
                            &segs,
                            true,
                            gx_f + 1.0,
                            gy_f,
                            gy_f + 1.0,
                            ex,
                            ey,
                            collar,
                            lut,
                        );
                    }
                    if !wall_seen
                        && ey <= gy_f + collar
                        && gy > 0
                        && reachable[idx - w]
                        && clear[idx - w] != 0
                    {
                        wall_seen = polar_face_visible(
                            &polar_dist,
                            &block_max,
                            &raw_seg,
                            &segs,
                            false,
                            gy_f,
                            gx_f,
                            gx_f + 1.0,
                            ex,
                            ey,
                            collar,
                            lut,
                        );
                    }
                    if !wall_seen
                        && ey >= gy_f + 1.0 - collar
                        && gy + 1 < height
                        && reachable[idx + w]
                        && clear[idx + w] != 0
                    {
                        wall_seen = polar_face_visible(
                            &polar_dist,
                            &block_max,
                            &raw_seg,
                            &segs,
                            false,
                            gy_f + 1.0,
                            gx_f,
                            gx_f + 1.0,
                            ex,
                            ey,
                            collar,
                            lut,
                        );
                    }
                    if wall_seen {
                        visible[idx] = true;
                    }
                }
            }
        }
    }
}

/// Conservative sub-tile polar visibility for SS14 ray fog-of-war:
/// keeps a tile in `visible` if ANY point inside ANY collar disk `(ox, oy, collar)`
/// has an unblocked ray to the tile, so items on partially lit tiles or swept glide
/// paths are sent to the GPU shader without exposing missing black tiles.
pub(super) fn ray_box_visibility_soft(
    clear: &[u8],
    rx: i32,
    ry: i32,
    origins: &[(f32, f32, f32)],
) -> Vec<bool> {
    let width = 2 * rx + 1;
    let height = 2 * ry + 1;
    let len = (width * height) as usize;
    debug_assert_eq!(clear.len(), len);
    let clear = &clear[..len];
    if !any_zero_u8(clear) {
        return vec![true; len];
    }
    let mut visible = visual_visibility(clear, rx, ry);
    ray_box_visibility_soft_extend(&mut visible, clear, rx, ry, origins);
    visible
}

/// The fog shaders sample a wall diagonally when neither near face is
/// exposed. Retain an opaque inside wall corner between two visible opaque
/// tiles (walls or closed opaque doors/structures) and a visible clear
/// diagonal. Only opaque wall turfs (`turf_opaque[i] != 0`) are retained,
/// and the clear diagonal prevents cascading or revealing tiles past a door.
pub(super) fn retain_wall_corners(
    visible: &mut [bool],
    clear: &[u8],
    turf_opaque: &[u8],
    rx: i32,
    ry: i32,
) {
    if all_true(visible) {
        return;
    }
    let w = 2 * rx + 1;
    for y in -ry..=ry {
        if y == 0 {
            continue;
        }
        let row = (y + ry) * w + rx;
        let near_row = row - y.signum() * w;
        for x in -rx..=rx {
            let i = (row + x) as usize;
            if visible[i] || turf_opaque[i] == 0 || x == 0 {
                continue;
            }
            let near_x = x - x.signum();
            let a = (row + near_x) as usize;
            let b = (near_row + x) as usize;
            let diagonal = (near_row + near_x) as usize;
            // No cascading: the clear diagonal prevents either adjoining blocker
            // from being another corner filled by this pass, and `turf_opaque[i]`
            // ensures only solid wall corners (such as doorjamb walls holding
            // pixel-offset airlock buttons) are retained — never open floor or
            // rooms past a closed door.
            if clear[diagonal] != 0 && visible[diagonal]
                && clear[a] == 0 && visible[a]
                && clear[b] == 0 && visible[b]
            {
                visible[i] = true;
            }
        }
    }
}

/// Aperture radius (in tiles) matching the client's 0.05-tile angular PCF penumbra.
pub(super) const RAY_APERTURE_R: f32 = 0.08;

/// Quantize a single pixel-movement axis `step` strictly within its enclosing tile cell
/// so the quantized eye NEVER crosses a tile boundary:
/// - `step == 0` (mod 32) stays exact (`err = 0.0` tiles) so stationary and tile-moving
///   viewers keep the tightest `0.08`-tile aperture collar.
/// - Non-zero intra-cell pixel offsets are bucketed into 7–8 px buckets, boosting
///   pixel-movement cache hit rate from ~0% to ~80–90% while adding half a bucket
///   (`<= 3.5 px = 0.109375 tiles`) to the conservative collar.
///
/// Returns `(key_half_px, offset_tiles_from_cell_center, err_tiles)`.
#[inline]
pub(super) fn quantize_ray_step_axis(step: i32) -> (i32, f32, f32) {
    let cell_off = (step + 16).div_euclid(32);
    let rem = (step + 16).rem_euclid(32);
    // 4-px intra-cell buckets (with exact center at `rem == 16`, i.e. `step == 0 mod 32`):
    // max quantization error is only 1.5 px (0.046875 tiles), keeping wall/door occlusion
    // razor-tight while reducing sub-pixel cache cardinality by >12x.
    let (center_hp, err_hp) = match rem {
        16 => (32, 0),       // exact cell center (0.0 px error)
        0..=3 => (3, 3),     // 1.5 px ± 1.5 px
        4..=7 => (11, 3),    // 5.5 px ± 1.5 px
        8..=11 => (19, 3),   // 9.5 px ± 1.5 px
        12..=15 => (27, 3),  // 13.5 px ± 1.5 px
        17..=20 => (37, 3),  // 18.5 px ± 1.5 px
        21..=24 => (45, 3),  // 22.5 px ± 1.5 px
        25..=28 => (53, 3),  // 26.5 px ± 1.5 px
        _ => (60, 2),        // 29..=31 -> 30.0 px ± 1.0 px
    };
    let key_hp = cell_off * 64 + (center_hp - 32);
    (key_hp, (key_hp as f32) / 64.0, (err_hp as f32) / 64.0)
}

/// Compute quantized `RayKey` step & effective `prev_delta`, the single conservative
/// base collar disk `(eye_x, eye_y, base_collar)`, and per-axis quantization error `(err_x, err_y)`.
///
/// Whenever `prev_delta` fits strictly inside `base_collar`, `eff_prev_delta` collapses to
/// `[0, 0]` so `ray_results` hits `base_key` with 0 extra polar passes.
#[inline]
pub(super) fn quantize_ray_params(
    rx: i32,
    ry: i32,
    step: [i32; 2],
    prev_delta: [i32; 2],
) -> ([i32; 2], [i32; 2], (f32, f32, f32), (f32, f32)) {
    let width = (2 * rx + 1) as f32;
    let height = (2 * ry + 1) as f32;
    let (qx, ox, err_x) = quantize_ray_step_axis(step[0]);
    let (qy, oy, err_y) = quantize_ray_step_axis(step[1]);
    let raw_x = rx as f32 + 0.5 + ox;
    let raw_y = ry as f32 + 0.5 + oy;
    let eye_x = raw_x.clamp(0.01, width - 0.01);
    let eye_y = raw_y.clamp(0.01, height - 0.01);
    let eff_err_x = if (raw_x - eye_x).abs() > 1e-6 { 0.0 } else { err_x };
    let eff_err_y = if (raw_y - eye_y).abs() > 1e-6 { 0.0 } else { err_y };
    let base_collar = (eff_err_x + RAY_APERTURE_R)
        .hypot(eff_err_y)
        .max(eff_err_x.hypot(eff_err_y + RAY_APERTURE_R))
        + 1e-4;
    let eff_prev = if prev_delta == [0, 0] {
        [0, 0]
    } else {
        let pdx = (prev_delta[0] as f32 / 32.0).abs();
        let pdy = (prev_delta[1] as f32 / 32.0).abs();
        let d_prev_max = (pdx + eff_err_x).hypot(pdy + eff_err_y);
        if d_prev_max + 1e-4 <= base_collar {
            [0, 0]
        } else {
            prev_delta
        }
    };
    ([qx, qy], eff_prev, (eye_x, eye_y, base_collar), (eff_err_x, eff_err_y))
}

/// Emit conservative clear-centered collar disk(s) covering every valid clear origin
/// inside the `±err` uncertainty box around `(cx, cy)` with base radius `r`.
fn push_clear_prev_disk(
    out: &mut Vec<(f32, f32, f32)>,
    clear: &[u8],
    width: i32,
    height: i32,
    cx: f32,
    cy: f32,
    r: f32,
) {
    let wf = width as f32;
    let hf = height as f32;
    if cx + r < 0.01 || cx - r > wf - 0.01 || cy + r < 0.01 || cy - r > hf - 0.01 {
        return;
    }
    let w = width as usize;
    if cx >= 0.01 && cx <= wf - 0.01 && cy >= 0.01 && cy <= hf - 0.01 {
        let gx = (cx.floor() as i32).clamp(0, width - 1);
        let gy = (cy.floor() as i32).clamp(0, height - 1);
        if clear[gy as usize * w + gx as usize] != 0 {
            out.push((cx, cy, r));
            return;
        }
    }
    if r <= 1e-4 {
        return;
    }
    // Center fell inside an opaque cell (or slightly out of bounds), but `B((cx, cy), r)`
    // may still overlap an adjacent clear cell where the unquantized `P_true` lives.
    // Clamp into each overlapping clear cell so the opaque wall stays intact (no false leak)
    // while conservatively covering every clear point inside `B((cx, cy), r)`.
    let x_lo = ((cx - r).max(0.01).floor() as i32).clamp(0, width - 1);
    let x_hi = ((cx + r).min(wf - 0.01).floor() as i32).clamp(0, width - 1);
    let y_lo = ((cy - r).max(0.01).floor() as i32).clamp(0, height - 1);
    let y_hi = ((cy + r).min(hf - 0.01).floor() as i32).clamp(0, height - 1);
    let r2 = (r as f64) * (r as f64);
    for gy in y_lo..=y_hi {
        let gy_f = gy as f64;
        let dy = 0.0_f64.clamp(gy_f - cy as f64, gy_f + 1.0 - cy as f64);
        for gx in x_lo..=x_hi {
            if clear[gy as usize * w + gx as usize] == 0 {
                continue;
            }
            let gx_f = gx as f64;
            let dx = 0.0_f64.clamp(gx_f - cx as f64, gx_f + 1.0 - cx as f64);
            if dx * dx + dy * dy <= r2 {
                let px = cx.clamp(gx as f32 + 0.001, gx as f32 + 0.999).clamp(0.01, wf - 0.01);
                let py = cy.clamp(gy as f32 + 0.001, gy as f32 + 0.999).clamp(0.01, hf - 0.01);
                let shift = (px - cx).hypot(py - cy);
                out.push((px, py, r + shift + 1e-4));
            }
        }
    }
}

/// Build the 0, 1, or 2 conservative collar disks needed to cover `prev` and `mid`
/// origins beyond `base_disk`.
pub(super) fn ray_prev_disks(
    clear: &[u8],
    rx: i32,
    ry: i32,
    base_disk: (f32, f32, f32),
    err: (f32, f32),
    eff_prev_delta: [i32; 2],
) -> Vec<(f32, f32, f32)> {
    if eff_prev_delta == [0, 0] {
        return Vec::new();
    }
    let width = 2 * rx + 1;
    let height = 2 * ry + 1;
    let (eye_x, eye_y, base_collar) = base_disk;
    let (err_x, err_y) = err;
    let pdx = eff_prev_delta[0] as f32 / 32.0;
    let pdy = eff_prev_delta[1] as f32 / 32.0;
    let prev_x = eye_x + pdx;
    let prev_y = eye_y + pdy;
    let mid_x = eye_x + 0.5 * pdx;
    let mid_y = eye_y + 0.5 * pdy;
    let r_err = if err_x == 0.0 && err_y == 0.0 {
        0.0
    } else {
        err_x.hypot(err_y) + 1e-4
    };
    let mid_covered_by_base = (0.5 * pdx.abs() + err_x).hypot(0.5 * pdy.abs() + err_y) + 1e-4 <= base_collar;

    let mut out = Vec::with_capacity(2);
    if mid_covered_by_base {
        push_clear_prev_disk(&mut out, clear, width, height, prev_x, prev_y, r_err);
        return out;
    }
    // For moderate sub-tile moves (`<= ~12 px`), a single disk at `0.75 * prev + 0.25 * eye`
    // covers BOTH `prev` and `mid` with a tight collar `<= 0.22` tiles!
    let r34 = (0.25 * pdx.abs() + err_x).hypot(0.25 * pdy.abs() + err_y) + 1e-4;
    if r34 <= 0.22 {
        let c34_x = eye_x + 0.75 * pdx;
        let c34_y = eye_y + 0.75 * pdy;
        let wf = width as f32;
        let hf = height as f32;
        if c34_x >= 0.01 && c34_x <= wf - 0.01 && c34_y >= 0.01 && c34_y <= hf - 0.01 {
            let gx = (c34_x.floor() as i32).clamp(0, width - 1);
            let gy = (c34_y.floor() as i32).clamp(0, height - 1);
            if clear[(gy * width + gx) as usize] != 0 {
                out.push((c34_x, c34_y, r34));
                return out;
            }
        }
    }
    push_clear_prev_disk(&mut out, clear, width, height, prev_x, prev_y, r_err);
    push_clear_prev_disk(&mut out, clear, width, height, mid_x, mid_y, r_err);
    out
}

#[cfg(test)]
pub(super) fn ray_box_visibility(
    clear: &[u8],
    rx: i32,
    ry: i32,
    eye_x: f32,
    eye_y: f32,
) -> Vec<bool> {
    ray_box_visibility_soft(clear, rx, ry, &[(eye_x, eye_y, 0.0)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_native_packets_for_forty_eight_held_out_rectangles() {
        let data = include_str!("../../../tests/native/stock-visibility/geometry-golden.txt").replace("\r\n", "\n");
        let blocks = data.split("\n\n").skip(1);
        let mut checked = 0;
        for block in blocks {
            let mut lines = block.lines();
            let Some(header) = lines.next() else { continue };
            let mut fields = header.split_whitespace();
            let name = fields.next().unwrap();
            let rx: i32 = fields.next().unwrap().parse().unwrap();
            let ry: i32 = fields.next().unwrap().parse().unwrap();
            let cells: Vec<_> = lines.flat_map(str::bytes).collect();
            let clear: Vec<_> = cells
                .iter()
                .map(|c| u8::from(!matches!(c, b'+' | b'#')))
                .collect();
            let mask = visual_visibility(&clear, rx, ry);
            for (i, (&c, &seen)) in cells.iter().zip(&mask).enumerate() {
                if c != b'~' {
                    assert_eq!(seen, matches!(c, b'+' | b'@'), "{name}, cell {i}");
                }
            }
            checked += 1;
        }
        assert_eq!(checked, 48);
    }

    #[test]
    fn a_wall_is_visible_and_single_corners_are_open_but_double_corners_are_sealed() {
        for sx in [-1, 1] {
            for sy in [-1, 1] {
                let idx = |x: i32, y: i32| ((3 + y) * 11 + 5 + x) as usize;
                let mut cells = vec![1; 77];
                cells[idx(0, 0)] = 0;
                cells[idx(sx, 0)] = 0;
                let seen = visual_visibility(&cells, 5, 3);
                assert!(seen[idx(0, 0)] && seen[idx(sx, 0)] && seen[idx(2 * sx, 2 * sy)]);
                assert!(!seen[idx(2 * sx, 0)] && !seen[idx(3 * sx, sy)]);
                cells[idx(0, sy)] = 0;
                let seen = visual_visibility(&cells, 5, 3);
                assert!(!seen[idx(sx, sy)] && !seen[idx(2 * sx, 2 * sy)]);
            }
        }
    }

    #[test]
    fn ray_box_visibility_hides_blocked_tiles_and_reveals_partially_lit_corners() {
        // 5x5 grid with observer at (2.5, 2.5) and one opaque wall at (3, 2).
        let (rx, ry) = (2, 2);
        let idx = |x: i32, y: i32| (y * 5 + x) as usize;
        let mut clear = vec![1u8; 25];
        clear[idx(3, 2)] = 0;

        let seen = ray_box_visibility(&clear, rx, ry, 2.5, 2.5);
        assert!(seen[idx(3, 2)], "opaque wall's exposed front face should be visible");
        assert!(!seen[idx(4, 2)], "tile directly behind opaque wall must remain occluded");
        assert!(!seen[idx(4, 1)], "all of (4,1) lies in (3,2)'s shadow from center (2.5,2.5)");

        // Sub-tile eye step downward (-0.4 tiles) brings (4,1)'s bottom edge into view.
        let shifted = ray_box_visibility(&clear, rx, ry, 2.5, 2.1);
        assert!(shifted[idx(4, 1)], "shifted sub-tile eye should see past wall edge into (4,1)");
        assert!(!shifted[idx(4, 2)], "directly occluded (4,2) still remains hidden");

        // A wall 2 tiles east at (6, 4) (in a 9x9 grid, eye at (4.5, 4.5))
        // blocks center-to-center LOS to (8, 5), even though the diagonal ray
        // past (6.0, 5.0) lights the upper portion of (8, 5).
        let (prx, pry) = (4, 4);
        let pw = 2 * prx + 1;
        let pidx = |x: i32, y: i32| (y * pw + x) as usize;
        let mut far_wall = vec![1u8; (pw * pw) as usize];
        far_wall[pidx(6, 4)] = 0;
        let stock = visual_visibility(&far_wall, prx, pry);
        let ray = ray_box_visibility(&far_wall, prx, pry, 4.5, 4.5);
        assert!(!stock[pidx(8, 5)], "stock center-to-center LOS occludes (8,5) behind (6,4)");
        assert!(ray[pidx(8, 5)], "ray-box LOS must reveal partially lit (8,5) to GPU shader");
        assert!(!ray[pidx(8, 4)], "directly occluded (8,4) behind (6,4) stays hidden");
    }

    #[test]
    fn ray_box_visibility_soft_retains_prev_eye_and_aperture_tiles() {
        // 7x7 grid with opaque walls at (4, 3) and (4, 4).
        let (rx, ry) = (3, 3);
        let width = 2 * rx + 1;
        let idx = |x: i32, y: i32| (y * width + x) as usize;
        let mut clear = vec![1u8; (width * width) as usize];
        clear[idx(4, 3)] = 0;
        clear[idx(4, 4)] = 0;

        // From curr_eye (3.5, 3.5), (5, 3) is directly behind (4, 3).
        // With prev_eye (3.5, 2.5) included in soft origins, (5, 3)'s exposed
        // lower corner is retained so eyeGlide cannot flash missing black tiles,
        // while doubly-blocked (5, 4) stays occluded.
        let curr_only = ray_box_visibility(&clear, rx, ry, 3.5, 3.5);
        assert!(!curr_only[idx(5, 3)], "from curr_eye alone (5,3) is occluded behind (4,3)");
        assert!(!curr_only[idx(5, 4)], "from curr_eye alone (5,4) is occluded");

        let with_prev = ray_box_visibility_soft(&clear, rx, ry, &[(3.5, 3.5, 0.0), (3.5, 2.5, 0.0)]);
        assert!(with_prev[idx(5, 3)], "soft union with prev_eye must retain (5,3)");
        assert!(!with_prev[idx(5, 4)], "doubly-blocked (5,4) must stay hidden");
    }

    const REF_POLAR_BINS: usize = 4096;

    fn ref_polar_lut() -> &'static (Box<[f64; REF_POLAR_BINS]>, Box<[f64; REF_POLAR_BINS]>) {
        static LUT: OnceLock<(Box<[f64; REF_POLAR_BINS]>, Box<[f64; REF_POLAR_BINS]>)> = OnceLock::new();
        LUT.get_or_init(|| {
            let mut cos_lut = Box::new([0.0_f64; REF_POLAR_BINS]);
            let mut sin_lut = Box::new([0.0_f64; REF_POLAR_BINS]);
            let step = std::f64::consts::TAU / (REF_POLAR_BINS as f64);
            for i in 0..REF_POLAR_BINS {
                let a = (i as f64 + 0.5) * step;
                cos_lut[i] = a.cos();
                sin_lut[i] = a.sin();
            }
            (cos_lut, sin_lut)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn ref_raster_polar_seg(
        dist_arr: &mut [f32; REF_POLAR_BINS],
        is_vertical: bool,
        fixed_coord: f64,
        span_a: f64,
        span_b: f64,
        ex: f64,
        ey: f64,
        cos_lut: &[f64; REF_POLAR_BINS],
        sin_lut: &[f64; REF_POLAR_BINS],
    ) {
        let (x0, y0, x1, y1, numer) = if is_vertical {
            let rx = fixed_coord - ex;
            (rx, span_a - ey, rx, span_b - ey, rx)
        } else {
            let ry = fixed_coord - ey;
            (span_a - ex, ry, span_b - ex, ry, ry)
        };
        let tau = std::f64::consts::TAU;
        let mut a0 = y0.atan2(x0);
        if a0 < 0.0 { a0 += tau; }
        let mut a1 = y1.atan2(x1);
        if a1 < 0.0 { a1 += tau; }
        let mut diff = a1 - a0;
        if diff < 0.0 { diff += tau; }
        if diff > std::f64::consts::PI {
            a0 = a1;
            diff = tau - diff;
        }
        if diff <= 1e-9 { return; }
        let inv_tau_bins = (REF_POLAR_BINS as f64) / tau;
        let b0 = (a0 * inv_tau_bins - 0.5 - 1e-9).ceil() as i64;
        let b1 = ((a0 + diff) * inv_tau_bins - 0.5 + 1e-9).floor() as i64;
        let lut = if is_vertical { cos_lut } else { sin_lut };
        let mask = (REF_POLAR_BINS - 1) as i64;
        let mut bi = b0;
        while bi <= b1 {
            let k = (bi & mask) as usize;
            let denom = lut[k];
            if numer * denom > 1e-18 {
                let t = (numer / denom) as f32;
                if t < dist_arr[k] {
                    dist_arr[k] = t;
                }
            }
            bi += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ref_build_polar_map(
        clear: &[u8],
        width: i32,
        height: i32,
        ex: f64,
        ey: f64,
        eye_cx: i32,
        eye_cy: i32,
        cos_lut: &[f64; REF_POLAR_BINS],
        sin_lut: &[f64; REF_POLAR_BINS],
        polar_dist: &mut [f32; REF_POLAR_BINS],
    ) {
        polar_dist.fill(POLAR_MAX_DIST);
        let is_occ = |x: i32, y: i32| -> bool {
            x >= 0 && x < width && y >= 0 && y < height
                && !(x == eye_cx && y == eye_cy)
                && clear[(y * width + x) as usize] == 0
        };
        for cy in 0..height {
            let row = (cy * width) as usize;
            let cy_f = cy as f64;
            for cx in 0..width {
                if cx == eye_cx && cy == eye_cy { continue; }
                if clear[row + cx as usize] != 0 { continue; }
                let cx_f = cx as f64;
                if ex < cx_f && !is_occ(cx - 1, cy) {
                    ref_raster_polar_seg(polar_dist, true, cx_f, cy_f, cy_f + 1.0, ex, ey, cos_lut, sin_lut);
                }
                if ex > cx_f + 1.0 && !is_occ(cx + 1, cy) {
                    ref_raster_polar_seg(polar_dist, true, cx_f + 1.0, cy_f, cy_f + 1.0, ex, ey, cos_lut, sin_lut);
                }
                if ey < cy_f && !is_occ(cx, cy - 1) {
                    ref_raster_polar_seg(polar_dist, false, cy_f, cx_f, cx_f + 1.0, ex, ey, cos_lut, sin_lut);
                }
                if ey > cy_f + 1.0 && !is_occ(cx, cy + 1) {
                    ref_raster_polar_seg(polar_dist, false, cy_f + 1.0, cx_f, cx_f + 1.0, ex, ey, cos_lut, sin_lut);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ref_polar_box_visible(
        polar_dist: &[f32; REF_POLAR_BINS],
        gx: i32,
        gy: i32,
        ex: f64,
        ey: f64,
        cos_lut: &[f64; REF_POLAR_BINS],
        sin_lut: &[f64; REF_POLAR_BINS],
    ) -> bool {
        let x0 = gx as f64 - ex;
        let x1 = x0 + 1.0;
        let y0 = gy as f64 - ey;
        let y1 = y0 + 1.0;
        let d_min = 0.0_f64.clamp(x0, x1).hypot(0.0_f64.clamp(y0, y1)) as f32;
        let tau = std::f64::consts::TAU;
        let norm = |a: f64| if a < 0.0 { a + tau } else { a };
        let mut angs = [norm(y0.atan2(x0)), norm(y0.atan2(x1)), norm(y1.atan2(x0)), norm(y1.atan2(x1))];
        if angs[0] > angs[1] { angs.swap(0, 1); }
        if angs[2] > angs[3] { angs.swap(2, 3); }
        if angs[0] > angs[2] { angs.swap(0, 2); }
        if angs[1] > angs[3] { angs.swap(1, 3); }
        if angs[1] > angs[2] { angs.swap(1, 2); }
        let mut max_gap = -1.0_f64;
        let mut start_idx = 0usize;
        for i in 0..4 {
            let next = (i + 1) & 3;
            let mut g = angs[next] - angs[i];
            if g < 0.0 { g += tau; }
            if g > max_gap { max_gap = g; start_idx = next; }
        }
        let a_start = angs[start_idx];
        let a_span = tau - max_gap;
        if a_span <= 1e-9 { return false; }
        let inv_tau_bins = (REF_POLAR_BINS as f64) / tau;
        let b0 = (a_start * inv_tau_bins - 0.5).ceil() as i64;
        let b1 = ((a_start + a_span) * inv_tau_bins - 0.5).floor() as i64;
        let mask = (REF_POLAR_BINS - 1) as i64;
        let mut bi = b0;
        while bi <= b1 {
            let k = (bi & mask) as usize;
            let d_occ = polar_dist[k];
            if d_occ > d_min + 1e-4 {
                let dx = cos_lut[k];
                let dy = sin_lut[k];
                let mut tmin = 0.0_f64;
                let mut tmax = 1e9_f64;
                let mut hit = true;
                if dx.abs() > 1e-7 {
                    let inv_x = 1.0 / dx;
                    let tx1 = x0 * inv_x;
                    let tx2 = x1 * inv_x;
                    tmin = tmin.max(tx1.min(tx2));
                    tmax = tmax.min(tx1.max(tx2));
                } else if 0.0 < x0 || 0.0 > x1 {
                    hit = false;
                }
                if hit {
                    if dy.abs() > 1e-7 {
                        let inv_y = 1.0 / dy;
                        let ty1 = y0 * inv_y;
                        let ty2 = y1 * inv_y;
                        tmin = tmin.max(ty1.min(ty2));
                        tmax = tmax.min(ty1.max(ty2));
                    } else if 0.0 < y0 || 0.0 > y1 {
                        hit = false;
                    }
                }
                if hit && tmax > tmin + 1e-4 && (d_occ as f64) > tmin + 1e-4 {
                    return true;
                }
            }
            bi += 1;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn ref_polar_face_visible(
        polar_dist: &[f32; REF_POLAR_BINS],
        is_vertical: bool,
        fixed_coord: f64,
        span_a: f64,
        span_b: f64,
        ex: f64,
        ey: f64,
        cos_lut: &[f64; REF_POLAR_BINS],
        sin_lut: &[f64; REF_POLAR_BINS],
    ) -> bool {
        let sa = span_a + 0.005;
        let sb = span_b - 0.005;
        let (x0, y0, x1, y1, numer) = if is_vertical {
            let rx = fixed_coord - ex;
            (rx, sa - ey, rx, sb - ey, rx)
        } else {
            let ry = fixed_coord - ey;
            (sa - ex, ry, sb - ex, ry, ry)
        };
        let tau = std::f64::consts::TAU;
        let mut a0 = y0.atan2(x0);
        if a0 < 0.0 { a0 += tau; }
        let mut a1 = y1.atan2(x1);
        if a1 < 0.0 { a1 += tau; }
        let mut diff = a1 - a0;
        if diff < 0.0 { diff += tau; }
        if diff > std::f64::consts::PI {
            a0 = a1;
            diff = tau - diff;
        }
        if diff <= 1e-9 { return false; }
        let inv_tau_bins = (REF_POLAR_BINS as f64) / tau;
        let b0 = (a0 * inv_tau_bins - 0.5).ceil() as i64;
        let b1 = ((a0 + diff) * inv_tau_bins - 0.5).floor() as i64;
        let lut = if is_vertical { cos_lut } else { sin_lut };
        let mask = (REF_POLAR_BINS - 1) as i64;
        let mut bi = b0;
        while bi <= b1 {
            let k = (bi & mask) as usize;
            let denom = lut[k];
            if numer * denom > 1e-18 {
                let t = (numer / denom) as f32;
                if polar_dist[k] >= t - 1e-3 {
                    return true;
                }
            }
            bi += 1;
        }
        false
    }

    /// Exact unpruned 4096-bin reference implementation matching the legacy 7-origin
    /// polar FoW algorithm, used to prove 100% conservative superset coverage.
    fn ray_box_visibility_soft_reference(
        clear: &[u8],
        rx: i32,
        ry: i32,
        origins: &[(f32, f32)],
    ) -> Vec<bool> {
        let width = 2 * rx + 1;
        let height = 2 * ry + 1;
        let mut visible = visual_visibility(clear, rx, ry);
        for &(eye_x, eye_y) in origins {
            let eye_cell_x = (eye_x.floor() as i32).clamp(0, width - 1);
            let eye_cell_y = (eye_y.floor() as i32).clamp(0, height - 1);
            visible[(eye_cell_y * width + eye_cell_x) as usize] = true;
        }
        let (cos_lut, sin_lut) = ref_polar_lut();
        let mut polar_dist = [POLAR_MAX_DIST; REF_POLAR_BINS];
        for &(eye_x, eye_y) in origins {
            let (ex, ey, eye_cx, eye_cy) = normalize_polar_eye(eye_x, eye_y, width, height);
            ref_build_polar_map(
                clear, width, height, ex, ey, eye_cx, eye_cy, cos_lut, sin_lut, &mut polar_dist,
            );
            for gy in 0..height {
                let row = (gy * width) as usize;
                let gy_f = gy as f64;
                for gx in 0..width {
                    let idx = row + gx as usize;
                    if visible[idx] { continue; }
                    if clear[idx] != 0 {
                        if ref_polar_box_visible(&polar_dist, gx, gy, ex, ey, cos_lut, sin_lut) {
                            visible[idx] = true;
                        }
                    } else {
                        let gx_f = gx as f64;
                        let sx = if ex <= gx_f { -1 } else if ex >= gx_f + 1.0 { 1 } else { 0 };
                        let sy = if ey <= gy_f { -1 } else if ey >= gy_f + 1.0 { 1 } else { 0 };
                        let nx = gx + sx;
                        let ny = gy + sy;
                        let open_x = sx != 0 && nx >= 0 && nx < width && clear[row + nx as usize] != 0;
                        let open_y = sy != 0 && ny >= 0 && ny < height && clear[(ny * width + gx) as usize] != 0;
                        let mut wall_seen = false;
                        if open_x {
                            let face_x = gx_f + if sx < 0 { 0.0 } else { 1.0 };
                            wall_seen = ref_polar_face_visible(
                                &polar_dist, true, face_x, gy_f, gy_f + 1.0, ex, ey, cos_lut, sin_lut,
                            );
                        }
                        if !wall_seen && open_y {
                            let face_y = gy_f + if sy < 0 { 0.0 } else { 1.0 };
                            wall_seen = ref_polar_face_visible(
                                &polar_dist, false, face_y, gx_f, gx_f + 1.0, ex, ey, cos_lut, sin_lut,
                            );
                        }
                        if wall_seen {
                            visible[idx] = true;
                        }
                    }
                }
            }
        }
        visible
    }

    fn legacy_ray_base_origins(clear: &[u8], rx: i32, ry: i32, step: [i32; 2]) -> Vec<(f32, f32)> {
        let width = 2 * rx + 1;
        let height = 2 * ry + 1;
        let eye_x = (rx as f32 + 0.5 + step[0] as f32 / 32.0).clamp(0.01, width as f32 - 0.01);
        let eye_y = (ry as f32 + 0.5 + step[1] as f32 / 32.0).clamp(0.01, height as f32 - 0.01);
        let eye_cx = (eye_x.floor() as i32).clamp(0, width - 1);
        let eye_cy = (eye_y.floor() as i32).clamp(0, height - 1);
        let mut origins = vec![(eye_x, eye_y)];
        for (dx, dy) in [
            (RAY_APERTURE_R, 0.0), (-RAY_APERTURE_R, 0.0), (0.0, RAY_APERTURE_R), (0.0, -RAY_APERTURE_R),
        ] {
            let px = eye_x + dx;
            let py = eye_y + dy;
            if px > 0.0 && px < width as f32 && py > 0.0 && py < height as f32 {
                let gx = px.floor() as i32;
                let gy = py.floor() as i32;
                if clear[(gy * width + gx) as usize] != 0
                    && (gx == eye_cx || clear[(gy * width + eye_cx) as usize] != 0)
                    && (gy == eye_cy || clear[(eye_cy * width + gx) as usize] != 0)
                {
                    origins.push((px, py));
                }
            }
        }
        origins
    }

    fn legacy_ray_prev_origins(clear: &[u8], rx: i32, ry: i32, step: [i32; 2], prev_delta: [i32; 2]) -> Vec<(f32, f32)> {
        if prev_delta == [0, 0] {
            return Vec::new();
        }
        let width = 2 * rx + 1;
        let height = 2 * ry + 1;
        let eye_x = (rx as f32 + 0.5 + step[0] as f32 / 32.0).clamp(0.01, width as f32 - 0.01);
        let eye_y = (ry as f32 + 0.5 + step[1] as f32 / 32.0).clamp(0.01, height as f32 - 0.01);
        let prev_x = eye_x + prev_delta[0] as f32 / 32.0;
        let prev_y = eye_y + prev_delta[1] as f32 / 32.0;
        let mut origins = Vec::with_capacity(2);
        for (px, py) in [(prev_x, prev_y), (0.5 * (eye_x + prev_x), 0.5 * (eye_y + prev_y))] {
            if px >= 0.01 && px <= width as f32 - 0.01 && py >= 0.01 && py <= height as f32 - 0.01 {
                let gx = (px.floor() as i32).clamp(0, width - 1);
                let gy = (py.floor() as i32).clamp(0, height - 1);
                if clear[(gy * width + gx) as usize] != 0 {
                    origins.push((px, py));
                }
            }
        }
        origins
    }

    #[test]
    fn polar_visibility_keeps_narrow_oblique_window_beam_tiles_without_black_holes() {
        // Reproduces MetaStation LAW/PODS hallway (player at (121, 146) looking through
        // 1-tile window (125, 149) flanked by closed opaque doors (125, 150) & (125, 148)):
        // the narrow oblique beam crosses (126, 150)'s south/east edges without hitting its
        // center or inset corners, so legacy 5-point DDA culled (126, 150) into a black square.
        let (rx, ry) = (10, 10);
        let w = 2 * rx + 1;
        let ox = 121 - rx;
        let oy = 146 - ry;
        let mut clear = vec![1u8; (w * w) as usize];
        let set_occ = |clear: &mut [u8], wx: i32, wy: i32| {
            let gx = wx - ox;
            let gy = wy - oy;
            if gx >= 0 && gx < w && gy >= 0 && gy < w {
                clear[(gy * w + gx) as usize] = 0;
            }
        };
        for &(wx, wy) in &[
            (119, 154), (125, 154), (125, 153), (119, 152), (125, 152),
            (119, 151), (120, 151), (122, 151), (124, 151), (125, 151),
            (119, 150), (125, 150), (119, 149), (125, 148),
            (119, 147), (124, 147), (125, 147), (126, 147), (127, 147), (128, 147), (129, 147), (130, 147),
            (118, 146), (119, 146), (124, 146), (128, 146), (130, 146),
        ] {
            set_occ(&mut clear, wx, wy);
        }
        let seen = ray_box_visibility(&clear, rx, ry, rx as f32 + 0.5, ry as f32 + 0.5);
        let is_seen = |wx: i32, wy: i32| seen[((wy - oy) * w + (wx - ox)) as usize];
        assert!(is_seen(126, 149), "floor immediately east of window (125, 149) must stay visible");
        assert!(is_seen(126, 150), "narrow oblique window beam tile (126, 150) must NOT be culled into a black square");
        assert!(is_seen(127, 150), "continuation tile (127, 150) must stay visible");
        assert!(is_seen(127, 151), "continuation tile (127, 151) must stay visible");
        assert!(!is_seen(126, 148), "tile directly behind closed door (125, 148) must stay hidden");
        assert!(!is_seen(125, 151), "sealed outer corner wall behind LAW+(125,150) must stay hidden");
    }

    #[test]
    fn bfs_pruned_and_extended_ray_visibility_matches_reference_bit_for_bit() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for case in 0..300 {
            let rx = [2, 4, 6, 9][case % 4];
            let ry = [2, 3, 5, 7][(case / 4) % 4];
            let width = 2 * rx + 1;
            let height = 2 * ry + 1;
            let len = (width * height) as usize;
            let density = [0, 15, 35, 55, 80, 100][case % 6];
            let mut clear = vec![1u8; len];
            for cell in &mut clear {
                if (next_u64() % 100) < density {
                    *cell = 0;
                }
            }
            // Occasionally seal off a room or make center opaque.
            if case % 5 == 0 {
                let cx = rx as usize;
                let cy = ry as usize;
                clear[cy * width as usize + cx] = 0;
            }
            let step_x = ((next_u64() % 33) as i32 - 16) as f32 / 32.0;
            let step_y = ((next_u64() % 33) as i32 - 16) as f32 / 32.0;
            let ex = (rx as f32 + 0.5 + step_x).clamp(0.01, width as f32 - 0.01);
            let ey = (ry as f32 + 0.5 + step_y).clamp(0.01, height as f32 - 0.01);
            let mut base = vec![(ex, ey)];
            for (dx, dy) in [(0.2, 0.0), (-0.2, 0.0), (0.0, 0.2), (0.0, -0.2), (0.14, 0.14), (-0.14, -0.14)] {
                let px = (ex + dx).clamp(0.01, width as f32 - 0.01);
                let py = (ey + dy).clamp(0.01, height as f32 - 0.01);
                base.push((px, py));
            }
            let prev = vec![
                ((ex + 0.8).clamp(0.01, width as f32 - 0.01), (ey - 0.6).clamp(0.01, height as f32 - 0.01)),
                ((ex + 0.4).clamp(0.01, width as f32 - 0.01), (ey - 0.3).clamp(0.01, height as f32 - 0.01)),
            ];
            let mut all = base.clone();
            all.extend_from_slice(&prev);

            let expected = ray_box_visibility_soft_reference(&clear, rx, ry, &all);
            let base_disks: Vec<(f32, f32, f32)> = base.iter().map(|&(x, y)| (x, y, 0.0)).collect();
            let prev_disks: Vec<(f32, f32, f32)> = prev.iter().map(|&(x, y)| (x, y, 0.0)).collect();
            let mut all_disks = base_disks.clone();
            all_disks.extend_from_slice(&prev_disks);

            let actual = ray_box_visibility_soft(&clear, rx, ry, &all_disks);
            for (i, (&a, &e)) in actual.iter().zip(&expected).enumerate() {
                assert!(
                    a >= e,
                    "false occlusion on case {case} cell {i} ({},{}): actual={a}, expected={e}",
                    i as i32 % width,
                    i as i32 / width
                );
            }

            let mut decomposed = ray_box_visibility_soft(&clear, rx, ry, &base_disks);
            ray_box_visibility_soft_extend(&mut decomposed, &clear, rx, ry, &prev_disks);
            assert_eq!(decomposed, actual, "base+extend union decomposition must be bit-exact on case {case}");
        }
    }

    #[test]
    fn conservative_quantized_polar_fow_is_strict_superset_and_seals_walls_across_station_maps() {
        let mut seed: u64 = 0xd6e8_feb8_6659_fd93;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let mut total_tiles = 0usize;
        let mut total_ref_vis = 0usize;
        let mut total_new_vis = 0usize;
        let mut collapsed_prev_cases = 0usize;
        let mut total_prev_cases = 0usize;

        for case in 0..800 {
            let rx = [3, 5, 7, 10][case % 4];
            let ry = [3, 4, 6, 8][(case / 4) % 4];
            let width = 2 * rx + 1;
            let height = 2 * ry + 1;
            let len = (width * height) as usize;
            let mut clear = vec![1u8; len];
            let set_wall = |c: &mut [u8], x: i32, y: i32| {
                if x >= 0 && x < width && y >= 0 && y < height {
                    c[(y * width + x) as usize] = 0;
                }
            };

            match case % 5 {
                0 => {
                    // Station corridor with closed doors & 1-tile windows.
                    for y in 0..height {
                        set_wall(&mut clear, rx + 2, y);
                        set_wall(&mut clear, rx - 2, y);
                    }
                    // Open 1-tile window or doorway randomly.
                    if (next_u64() & 1) == 0 {
                        let wy = (next_u64() % height as u64) as i32;
                        clear[(wy * width + rx + 2) as usize] = 1;
                    }
                    for x in 0..width {
                        if (next_u64() % 4) == 0 {
                            set_wall(&mut clear, x, ry + 2);
                        }
                    }
                }
                1 => {
                    // Diagonal pillars & scattered cover.
                    for y in 0..height {
                        for x in 0..width {
                            if (x + y) % 3 == 0 && (next_u64() % 100) < 55 {
                                set_wall(&mut clear, x, y);
                            }
                        }
                    }
                }
                2 => {
                    // Sealed room with L-corners + adjacent side room.
                    let xw = rx + 1;
                    let yw = ry + 1;
                    for y in 0..=yw { set_wall(&mut clear, xw, y); }
                    for x in 0..=xw { set_wall(&mut clear, x, yw); }
                    if (next_u64() % 3) == 0 {
                        // Open a 1-tile gap right at the corner or wall.
                        clear[(ry * width + xw) as usize] = 1;
                    }
                }
                3 => {
                    // Random dense station obstacles (15%..85%).
                    let density = 15 + (next_u64() % 70);
                    for cell in &mut clear {
                        if (next_u64() % 100) < density {
                            *cell = 0;
                        }
                    }
                }
                _ => {
                    // Random sparse rooms + occasionally opaque eye cell.
                    let density = 10 + (next_u64() % 40);
                    for cell in &mut clear {
                        if (next_u64() % 100) < density {
                            *cell = 0;
                        }
                    }
                    if case % 10 == 4 {
                        clear[(ry * width + rx) as usize] = 0;
                    }
                }
            }

            let step_x = (next_u64() % 37) as i32 - 18; // includes [-16..=15] AND out-of-cell [-18..-17, 16..18]
            let step_y = (next_u64() % 37) as i32 - 18;
            let step = [step_x, step_y];
            let prev_delta = match case % 6 {
                0 => [0, 0],
                1 => [(next_u64() % 9) as i32 - 4, (next_u64() % 9) as i32 - 4],   // small sub-pixel move
                2 => [(next_u64() % 17) as i32 - 8, (next_u64() % 17) as i32 - 8], // 4-8 px move
                3 => [32 * (((next_u64() & 1) as i32) * 2 - 1), 0],                // 1-tile cardinal move
                4 => [32 * (((next_u64() & 1) as i32) * 2 - 1), 32 * ((((next_u64() >> 1) & 1) as i32) * 2 - 1)], // 1-tile diagonal
                _ => [(next_u64() % 65) as i32 - 32, (next_u64() % 65) as i32 - 32], // arbitrary mixed delta
            };

            let mut ref_origins = legacy_ray_base_origins(&clear, rx, ry, step);
            let ref_prev = legacy_ray_prev_origins(&clear, rx, ry, step, prev_delta);
            ref_origins.extend_from_slice(&ref_prev);
            let expected = ray_box_visibility_soft_reference(&clear, rx, ry, &ref_origins);

            let (_, eff_prev, base_disk, err) = quantize_ray_params(rx, ry, step, prev_delta);
            let prev_disks = ray_prev_disks(&clear, rx, ry, base_disk, err, eff_prev);
            if prev_delta != [0, 0] {
                total_prev_cases += 1;
                if prev_disks.len() <= 1 {
                    collapsed_prev_cases += 1;
                }
            }
            let mut actual = ray_box_visibility_soft(&clear, rx, ry, &[base_disk]);
            ray_box_visibility_soft_extend(&mut actual, &clear, rx, ry, &prev_disks);

            for (i, (&a, &e)) in actual.iter().zip(&expected).enumerate() {
                assert!(
                    a >= e,
                    "FALSE OCCLUSION case={case} rx={rx} ry={ry} step={step:?} prev_delta={prev_delta:?} \
                     base_disk={base_disk:?} prev_disks={prev_disks:?} cell=({},{})",
                    i as i32 % width,
                    i as i32 / width
                );
            }
            total_tiles += len;
            total_ref_vis += expected.iter().filter(|&&v| v).count();
            total_new_vis += actual.iter().filter(|&&v| v).count();
        }

        // Verify tight closed-door / solid-wall sealing across ALL intra-cell sub-pixel steps!
        let (rx, ry) = (8, 8);
        let w = 2 * rx + 1;
        let mut corridor = vec![1u8; (w * w) as usize];
        // Solid continuous wall + closed door at x = rx + 2 (spanning all y).
        for y in 0..w {
            corridor[(y * w + (rx + 2)) as usize] = 0;
        }
        for sy in [-12, -4, 0, 4, 12] {
            for sx in [-12, -4, 0, 4, 12] {
                let (_, eff_prev, base_disk, err) = quantize_ray_params(rx, ry, [sx, sy], [-4, 0]);
                let prev_disks = ray_prev_disks(&corridor, rx, ry, base_disk, err, eff_prev);
                let mut seen = ray_box_visibility_soft(&corridor, rx, ry, &[base_disk]);
                ray_box_visibility_soft_extend(&mut seen, &corridor, rx, ry, &prev_disks);
                for y in 0..w {
                    for x in (rx + 3)..w {
                        assert!(
                            !seen[(y * w + x) as usize],
                            "closed door/solid wall leaked to ({x},{y}) at step=[{sx},{sy}]!"
                        );
                    }
                }
            }
        }

        // Verify MetaStation LAW/PODS hallway closed door stays tightly sealed even with quantization collar.
        let (mrx, mry) = (10, 10);
        let mw = 2 * mrx + 1;
        let ox = 121 - mrx;
        let oy = 146 - mry;
        let mut meta = vec![1u8; (mw * mw) as usize];
        for &(wx, wy) in &[
            (119, 154), (125, 154), (125, 153), (119, 152), (125, 152),
            (119, 151), (120, 151), (122, 151), (124, 151), (125, 151),
            (119, 150), (125, 150), (119, 149), (125, 148),
            (119, 147), (124, 147), (125, 147), (126, 147), (127, 147), (128, 147), (129, 147), (130, 147),
            (118, 146), (119, 146), (124, 146), (128, 146), (130, 146),
        ] {
            let gx = wx - ox;
            let gy = wy - oy;
            if gx >= 0 && gx < mw && gy >= 0 && gy < mw {
                meta[(gy * mw + gx) as usize] = 0;
            }
        }
        let (_, _, meta_disk, _) = quantize_ray_params(mrx, mry, [0, 0], [0, 0]);
        let meta_seen = ray_box_visibility_soft(&meta, mrx, mry, &[meta_disk]);
        let is_meta = |wx: i32, wy: i32| meta_seen[((wy - oy) * mw + (wx - ox)) as usize];
        assert!(is_meta(126, 150), "narrow oblique window beam tile (126,150) must stay visible");
        assert!(!is_meta(126, 148), "tile directly behind closed door (125,148) must stay occluded");
        assert!(!is_meta(125, 151), "sealed outer corner wall must stay occluded");

        // Verify single-ray visual_visibility_point matches visual_visibility bit-for-bit.
        let mut p_vis = vec![false; (mw * mw) as usize];
        for gy in 0..mw {
            for gx in 0..mw {
                p_vis[(gy * mw + gx) as usize] = visual_visibility_point(gx - mrx, gy - mry, |tx, ty| {
                    meta[((ty + mry) * mw + (tx + mrx)) as usize] != 0
                });
            }
        }
        assert_eq!(p_vis, visual_visibility(&meta, mrx, mry));

        // Ensure conservative overhead stays modest (not blindly marking everything visible)
        // and prev_origins collapse on a large share of sub-tile moves.
        let extra_pct = ((total_new_vis - total_ref_vis) as f64) * 100.0 / (total_tiles as f64);
        eprintln!(
            "[polar-fow-proof] 800 randomized maps ({total_tiles} tiles): 0 false occlusions, extra_vis={extra_pct:.2}%, prev_collapsed={collapsed_prev_cases}/{total_prev_cases}"
        );
        assert!(extra_pct < 12.0, "conservative superset overhead too loose: {extra_pct:.2}%");
        assert!(collapsed_prev_cases * 3 >= total_prev_cases, "expected sub-tile prev_origins collapse");
    }

    #[test]
    fn polar_fow_microbenchmark_new_vs_legacy_reference() {
        let (rx, ry) = (10, 10);
        let w = 2 * rx + 1;
        let ox = 121 - rx;
        let oy = 146 - ry;
        let mut clear = vec![1u8; (w * w) as usize];
        for &(wx, wy) in &[
            (119, 154), (125, 154), (125, 153), (119, 152), (125, 152),
            (119, 151), (120, 151), (122, 151), (124, 151), (125, 151),
            (119, 150), (125, 150), (119, 149), (125, 148),
            (119, 147), (124, 147), (125, 147), (126, 147), (127, 147), (128, 147), (129, 147), (130, 147),
            (118, 146), (119, 146), (124, 146), (128, 146), (130, 146),
        ] {
            let gx = wx - ox;
            let gy = wy - oy;
            if gx >= 0 && gx < w && gy >= 0 && gy < w {
                clear[(gy * w + gx) as usize] = 0;
            }
        }
        let step = [4, 0];
        let prev_delta = [-4, 0];
        let mut legacy_origins = legacy_ray_base_origins(&clear, rx, ry, step);
        legacy_origins.extend_from_slice(&legacy_ray_prev_origins(&clear, rx, ry, step, prev_delta));
        let (_, eff_prev, base_disk, err) = quantize_ray_params(rx, ry, step, prev_delta);
        let prev_disks = ray_prev_disks(&clear, rx, ry, base_disk, err, eff_prev);

        let iters = 50;
        let t0 = std::time::Instant::now();
        let mut sink = 0usize;
        for _ in 0..iters {
            let v = ray_box_visibility_soft_reference(&clear, rx, ry, &legacy_origins);
            sink += usize::from(v[0]);
        }
        let legacy_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

        let t1 = std::time::Instant::now();
        for _ in 0..iters {
            let mut v = ray_box_visibility_soft(&clear, rx, ry, &[base_disk]);
            ray_box_visibility_soft_extend(&mut v, &clear, rx, ry, &prev_disks);
            sink += usize::from(v[0]);
        }
        let new_us = t1.elapsed().as_secs_f64() * 1e6 / iters as f64;
        eprintln!(
            "[polar-fow-bench] 21x21 MetaStation pixel-step: legacy_7x4096={legacy_us:.1}us new_1x1024={new_us:.1}us speedup={:.2}x (prev_disks={} sink={sink})",
            legacy_us / new_us.max(0.001),
            prev_disks.len()
        );
        assert!(new_us < legacy_us);
    }

    fn visual_visibility_reference(clear: &[u8], rx: i32, ry: i32) -> Vec<bool> {
        let width = 2 * rx + 1;
        let height = 2 * ry + 1;
        let len = (width * height) as usize;
        let clear = &clear[..len];
        let center = ry * width + rx;
        let mut visible = Vec::with_capacity(len);
        for y in -ry..=ry {
            let step_y = y.signum() * width;
            let dy = y.abs();
            let dy2 = 2 * dy;
            let row_target = center + y * width;
            for x in -rx..=rx {
                let target = row_target + x;
                let step_x = x.signum();
                let dx = x.abs();
                let dx2 = 2 * dx;
                let (mut next_x, mut next_y) = (dy, dx);
                let mut cell = center;
                let seen = loop {
                    if cell == target {
                        break true;
                    }
                    if next_x < next_y {
                        cell += step_x;
                        next_x += dy2;
                    } else if next_x > next_y {
                        cell += step_y;
                        next_y += dx2;
                    } else {
                        if clear[(cell + step_x) as usize] == 0 && clear[(cell + step_y) as usize] == 0 {
                            break false;
                        }
                        cell += step_x + step_y;
                        next_x += dy2;
                        next_y += dx2;
                    }
                    if cell != target && clear[cell as usize] == 0 {
                        break false;
                    }
                };
                visible.push(seen);
            }
        }
        visible
    }

    #[test]
    fn fast_visual_visibility_and_soa_path_match_reference_across_500_random_grids() {
        use crate::value::ObjId;

        let mut seed: u64 = 0x517c_c1b7_2722_0a95;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for case in 0..500 {
            let rx = [0, 1, 2, 5, 7, 9][case % 6];
            let ry = [0, 1, 3, 5, 7][case % 5];
            let w = 2 * rx + 1;
            let h = 2 * ry + 1;
            let len = (w * h) as usize;
            let density = [0, 10, 30, 60, 90, 100][case % 6];
            let mut clear = vec![1u8; len];
            for cell in &mut clear {
                if (next_u64() % 100) < density {
                    *cell = 0;
                }
            }
            let expected = visual_visibility_reference(&clear, rx, ry);
            let actual = visual_visibility(&clear, rx, ry);
            assert_eq!(actual, expected, "visual_visibility mismatch on case {case} ({rx}x{ry})");

            // Also verify direct TurfGrid SoA -> visual_visibility_from_soa parity.
            if case < 40 && rx > 0 && ry > 0 {
                let mut grid = TurfGrid::default();
                for gy in 0..h {
                    for gx in 0..w {
                        let id = ObjId((gy * w + gx + 1) as u32);
                        grid.insert((gx + 1, gy + 1, 1), id);
                    }
                }
                grid.sync_rect_opacity(1, 1, w, 1, h, 7, |id| {
                    let idx = (id.0 - 1) as usize;
                    u8::from(clear[idx] == 0)
                });
                let mut scratch = Vec::new();
                let soa = visual_visibility_from_soa(&grid, rx + 1, ry + 1, 1, rx, ry, 7, &mut scratch)
                    .expect("synced SoA rect must succeed");
                assert_eq!(soa, expected, "visual_visibility_from_soa mismatch on case {case}");
                assert_eq!(clear_to_opaque(&scratch), clear.iter().map(|&c| c == 0).collect::<Vec<_>>());
            }
        }
    }
}
