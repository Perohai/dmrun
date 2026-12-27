//! Geometric tile visibility for the native client's map presentation.
//! Input is a centered, row-major rectangle: zero blocks sight, nonzero is clear.
//! Sight flags, illumination and the visibility of individual atoms are applied by the caller.

use std::sync::OnceLock;

use super::grid::{any_zero_u8, TurfGrid};

const POLAR_BINS: usize = 4096;
const POLAR_BLOCKS: usize = POLAR_BINS / 64;
const POLAR_MAX_DIST: f32 = 64.0;

fn polar_lut() -> &'static (Box<[f64; POLAR_BINS]>, Box<[f64; POLAR_BINS]>) {
    static LUT: OnceLock<(Box<[f64; POLAR_BINS]>, Box<[f64; POLAR_BINS]>)> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut cos_lut = Box::new([0.0_f64; POLAR_BINS]);
        let mut sin_lut = Box::new([0.0_f64; POLAR_BINS]);
        let step = std::f64::consts::TAU / (POLAR_BINS as f64);
        for i in 0..POLAR_BINS {
            let a = (i as f64 + 0.5) * step;
            cos_lut[i] = a.cos();
            sin_lut[i] = a.sin();
        }
        (cos_lut, sin_lut)
    })
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn raster_polar_seg(
    dist_arr: &mut [f32; POLAR_BINS],
    is_vertical: bool,
    fixed_coord: f64,
    span_a: f64,
    span_b: f64,
    ex: f64,
    ey: f64,
    cos_lut: &[f64; POLAR_BINS],
    sin_lut: &[f64; POLAR_BINS],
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
        return;
    }
    let inv_tau_bins = (POLAR_BINS as f64) / tau;
    let f0 = a0 * inv_tau_bins;
    let f1 = (a0 + diff) * inv_tau_bins;
    let b0 = (f0 - 0.5 - 1e-9).ceil() as i64;
    let b1 = (f1 - 0.5 + 1e-9).floor() as i64;
    let lut = if is_vertical { cos_lut } else { sin_lut };
    let mask = (POLAR_BINS - 1) as i64;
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

fn build_polar_occluder_map(
    clear: &[u8],
    width: i32,
    height: i32,
    ex: f64,
    ey: f64,
    eye_cx: i32,
    eye_cy: i32,
    cos_lut: &[f64; POLAR_BINS],
    sin_lut: &[f64; POLAR_BINS],
    polar_dist: &mut [f32; POLAR_BINS],
    block_max: &mut [f32; POLAR_BLOCKS],
) {
    polar_dist.fill(POLAR_MAX_DIST);
    let is_occ = |x: i32, y: i32| -> bool {
        x >= 0
            && x < width
            && y >= 0
            && y < height
            && !(x == eye_cx && y == eye_cy)
            && clear[(y * width + x) as usize] == 0
    };
    for cy in 0..height {
        let row = (cy * width) as usize;
        let cy_f = cy as f64;
        for cx in 0..width {
            if cx == eye_cx && cy == eye_cy {
                continue;
            }
            if clear[row + cx as usize] != 0 {
                continue;
            }
            let cx_f = cx as f64;
            if ex < cx_f && !is_occ(cx - 1, cy) {
                raster_polar_seg(polar_dist, true, cx_f, cy_f, cy_f + 1.0, ex, ey, cos_lut, sin_lut);
            }
            if ex > cx_f + 1.0 && !is_occ(cx + 1, cy) {
                raster_polar_seg(
                    polar_dist,
                    true,
                    cx_f + 1.0,
                    cy_f,
                    cy_f + 1.0,
                    ex,
                    ey,
                    cos_lut,
                    sin_lut,
                );
            }
            if ey < cy_f && !is_occ(cx, cy - 1) {
                raster_polar_seg(polar_dist, false, cy_f, cx_f, cx_f + 1.0, ex, ey, cos_lut, sin_lut);
            }
            if ey > cy_f + 1.0 && !is_occ(cx, cy + 1) {
                raster_polar_seg(
                    polar_dist,
                    false,
                    cy_f + 1.0,
                    cx_f,
                    cx_f + 1.0,
                    ex,
                    ey,
                    cos_lut,
                    sin_lut,
                );
            }
        }
    }
    for (blk, chunk) in block_max.iter_mut().zip(polar_dist.chunks_exact(64)) {
        let mut m = 0.0_f32;
        for &d in chunk {
            if d > m {
                m = d;
            }
        }
        *blk = m;
    }
}

/// Returns `true` if ANY polar ray bin passing strictly through the unit box `[gx, gx+1] x [gy, gy+1]`
/// enters the box before hitting an occluder in `polar_dist`.
#[allow(clippy::too_many_arguments)]
#[inline]
fn polar_box_visible(
    polar_dist: &[f32; POLAR_BINS],
    block_max: &[f32; POLAR_BLOCKS],
    gx: i32,
    gy: i32,
    ex: f64,
    ey: f64,
    cos_lut: &[f64; POLAR_BINS],
    sin_lut: &[f64; POLAR_BINS],
) -> bool {
    let x0 = gx as f64 - ex;
    let x1 = x0 + 1.0;
    let y0 = gy as f64 - ey;
    let y1 = y0 + 1.0;
    let d_min = 0.0_f64.clamp(x0, x1).hypot(0.0_f64.clamp(y0, y1)) as f32;

    let tau = std::f64::consts::TAU;
    let norm = |a: f64| if a < 0.0 { a + tau } else { a };
    let mut angs = [
        norm(y0.atan2(x0)),
        norm(y0.atan2(x1)),
        norm(y1.atan2(x0)),
        norm(y1.atan2(x1)),
    ];
    // 4-element sorting network.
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
        if g < 0.0 {
            g += tau;
        }
        if g > max_gap {
            max_gap = g;
            start_idx = next;
        }
    }
    let a_start = angs[start_idx];
    let a_span = tau - max_gap;
    if a_span <= 1e-9 {
        return false;
    }
    let inv_tau_bins = (POLAR_BINS as f64) / tau;
    let b0 = (a_start * inv_tau_bins - 0.5).ceil() as i64;
    let b1 = ((a_start + a_span) * inv_tau_bins - 0.5).floor() as i64;
    let mask = (POLAR_BINS - 1) as i64;
    let mut bi = b0;
    while bi <= b1 {
        let k = (bi & mask) as usize;
        if block_max[k >> 6] <= d_min + 1e-4 {
            bi += 64 - (bi & 63);
            continue;
        }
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

/// Returns `true` if any bin hitting an opaque cell's exposed cardinal front face
/// reaches that face without being blocked by a closer occluder.
#[allow(clippy::too_many_arguments)]
#[inline]
fn polar_face_visible(
    polar_dist: &[f32; POLAR_BINS],
    block_max: &[f32; POLAR_BLOCKS],
    is_vertical: bool,
    fixed_coord: f64,
    span_a: f64,
    span_b: f64,
    ex: f64,
    ey: f64,
    cos_lut: &[f64; POLAR_BINS],
    sin_lut: &[f64; POLAR_BINS],
) -> bool {
    let sa = span_a + 0.005;
    let sb = span_b - 0.005;
    let (x0, y0, x1, y1, numer, d_min) = if is_vertical {
        let rx = fixed_coord - ex;
        let ya = sa - ey;
        let yb = sb - ey;
        let dm = rx.hypot(0.0_f64.clamp(ya, yb)) as f32;
        (rx, ya, rx, yb, rx, dm)
    } else {
        let ry = fixed_coord - ey;
        let xa = sa - ex;
        let xb = sb - ex;
        let dm = 0.0_f64.clamp(xa, xb).hypot(ry) as f32;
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
    let b0 = (a0 * inv_tau_bins - 0.5).ceil() as i64;
    let b1 = ((a0 + diff) * inv_tau_bins - 0.5).floor() as i64;
    let lut = if is_vertical { cos_lut } else { sin_lut };
    let mask = (POLAR_BINS - 1) as i64;
    let mut bi = b0;
    while bi <= b1 {
        let k = (bi & mask) as usize;
        if block_max[k >> 6] < d_min - 1e-3 {
            bi += 64 - (bi & 63);
            continue;
        }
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

/// Mark all cells reachable from `origins` via 4-connected steps through
/// `clear[cell] != 0` cells (the origin cell itself is always seeded even if
/// opaque, matching polar ray emission from inside the origin cell). Any target
/// cell not marked reachable is sealed behind walls and guaranteed invisible.
fn mark_reachable_from_origins(
    clear: &[u8],
    width: i32,
    height: i32,
    origins: &[(f32, f32)],
    reachable: &mut [bool],
    queue: &mut Vec<(u32, u16, u16)>,
) {
    let wf = width as f32 - 0.001;
    let hf = height as f32 - 0.001;
    let w = width as usize;
    let h = height as usize;
    queue.clear();
    for &(ox, oy) in origins {
        let cx = (ox.clamp(0.001, wf).floor() as i32).clamp(0, width - 1) as usize;
        let cy = (oy.clamp(0.001, hf).floor() as i32).clamp(0, height - 1) as usize;
        let idx = cy * w + cx;
        if !reachable[idx] {
            reachable[idx] = true;
            queue.push((idx as u32, cx as u16, cy as u16));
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

/// Extend an existing visibility mask with analytic 1D polar-slab visibility
/// from `origins` only on cells that are currently `false`. Matches the client's
/// 4096-bin analytic polar FoW shadow map so narrow oblique beams through windows
/// never expose culled black tiles.
pub(super) fn ray_box_visibility_soft_extend(
    visible: &mut [bool],
    clear: &[u8],
    rx: i32,
    ry: i32,
    origins: &[(f32, f32)],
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
    for &(eye_x, eye_y) in origins {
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
    mark_reachable_from_origins(clear, width, height, origins, reachable, &mut queue);

    let (cos_lut, sin_lut) = polar_lut();
    let mut polar_dist = [POLAR_MAX_DIST; POLAR_BINS];
    let mut block_max = [POLAR_MAX_DIST; POLAR_BLOCKS];
    let w = width as usize;

    for &(eye_x, eye_y) in origins {
        let (ex, ey, eye_cx, eye_cy) = normalize_polar_eye(eye_x, eye_y, width, height);
        build_polar_occluder_map(
            clear,
            width,
            height,
            ex,
            ey,
            eye_cx,
            eye_cy,
            cos_lut,
            sin_lut,
            &mut polar_dist,
            &mut block_max,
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
                    if polar_box_visible(
                        &polar_dist,
                        &block_max,
                        gx,
                        gy,
                        ex,
                        ey,
                        cos_lut,
                        sin_lut,
                    ) {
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
                    let sx = if ex <= gx_f {
                        -1
                    } else if ex >= gx_f + 1.0 {
                        1
                    } else {
                        0
                    };
                    let sy = if ey <= gy_f {
                        -1
                    } else if ey >= gy_f + 1.0 {
                        1
                    } else {
                        0
                    };
                    let nx = gx + sx;
                    let ny = gy + sy;
                    let open_x = sx != 0
                        && nx >= 0
                        && nx < width
                        && reachable[row + nx as usize]
                        && clear[row + nx as usize] != 0;
                    let open_y = sy != 0
                        && ny >= 0
                        && ny < height
                        && reachable[(ny * width + gx) as usize]
                        && clear[(ny * width + gx) as usize] != 0;
                    let mut wall_seen = false;
                    if open_x {
                        let face_x = gx_f + if sx < 0 { 0.0 } else { 1.0 };
                        wall_seen = polar_face_visible(
                            &polar_dist,
                            &block_max,
                            true,
                            face_x,
                            gy_f,
                            gy_f + 1.0,
                            ex,
                            ey,
                            cos_lut,
                            sin_lut,
                        );
                    }
                    if !wall_seen && open_y {
                        let face_y = gy_f + if sy < 0 { 0.0 } else { 1.0 };
                        wall_seen = polar_face_visible(
                            &polar_dist,
                            &block_max,
                            false,
                            face_y,
                            gx_f,
                            gx_f + 1.0,
                            ex,
                            ey,
                            cos_lut,
                            sin_lut,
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

/// Conservative sub-tile ray-box visibility for SS14 ray fog-of-war:
/// keeps a tile in `visible` if ANY sub-tile corner/face sample has an
/// unblocked continuous DDA ray from ANY of `origins`, so items on partially
/// lit tiles or newly swept glide paths are sent to the GPU shader without
/// exposing missing black tiles during fast movement.
pub(super) fn ray_box_visibility_soft(
    clear: &[u8],
    rx: i32,
    ry: i32,
    origins: &[(f32, f32)],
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

#[cfg(test)]
pub(super) fn ray_box_visibility(
    clear: &[u8],
    rx: i32,
    ry: i32,
    eye_x: f32,
    eye_y: f32,
) -> Vec<bool> {
    ray_box_visibility_soft(clear, rx, ry, &[(eye_x, eye_y)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_native_packets_for_forty_eight_held_out_rectangles() {
        let data = include_str!("../../../tests/native/stock-visibility/geometry-golden.txt");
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

        let with_prev = ray_box_visibility_soft(&clear, rx, ry, &[(3.5, 3.5), (3.5, 2.5)]);
        assert!(with_prev[idx(5, 3)], "soft union with prev_eye must retain (5,3)");
        assert!(!with_prev[idx(5, 4)], "doubly-blocked (5,4) must stay hidden");
    }

    /// Unpruned brute-force reference implementation of `ray_box_visibility_soft`
    /// used to verify that 4-connected reachability BFS pruning, 64-bin block-max
    /// culling, and base+extend union decomposition are 100% bit-exact.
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
        let (cos_lut, sin_lut) = polar_lut();
        let mut polar_dist = [POLAR_MAX_DIST; POLAR_BINS];
        let full_block_max = [POLAR_MAX_DIST; POLAR_BLOCKS];
        let mut tmp_block_max = [POLAR_MAX_DIST; POLAR_BLOCKS];
        for &(eye_x, eye_y) in origins {
            let (ex, ey, eye_cx, eye_cy) = normalize_polar_eye(eye_x, eye_y, width, height);
            build_polar_occluder_map(
                clear,
                width,
                height,
                ex,
                ey,
                eye_cx,
                eye_cy,
                cos_lut,
                sin_lut,
                &mut polar_dist,
                &mut tmp_block_max,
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
                        if polar_box_visible(
                            &polar_dist,
                            &full_block_max,
                            gx,
                            gy,
                            ex,
                            ey,
                            cos_lut,
                            sin_lut,
                        ) {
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
                            wall_seen = polar_face_visible(
                                &polar_dist,
                                &full_block_max,
                                true,
                                face_x,
                                gy_f,
                                gy_f + 1.0,
                                ex,
                                ey,
                                cos_lut,
                                sin_lut,
                            );
                        }
                        if !wall_seen && open_y {
                            let face_y = gy_f + if sy < 0 { 0.0 } else { 1.0 };
                            wall_seen = polar_face_visible(
                                &polar_dist,
                                &full_block_max,
                                false,
                                face_y,
                                gx_f,
                                gx_f + 1.0,
                                ex,
                                ey,
                                cos_lut,
                                sin_lut,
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
            let actual = ray_box_visibility_soft(&clear, rx, ry, &all);
            assert_eq!(actual, expected, "BFS-pruned mismatch on case {case}");

            let mut decomposed = ray_box_visibility_soft(&clear, rx, ry, &base);
            ray_box_visibility_soft_extend(&mut decomposed, &clear, rx, ry, &prev);
            assert_eq!(decomposed, expected, "base+extend mismatch on case {case}");
        }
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
