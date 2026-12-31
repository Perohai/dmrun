//! Pure pixel data and BYOND `/icon` operations (Blend, Scale, Crop, Shift,
//! Turn, Flip, MapColors, DMI encoding/decoding).
//!
//! Coordinates follow BYOND: (1,1) is the bottom-left pixel. Buffers are
//! stored top row first, as in the PNG.

mod turn;

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use dmrun_core::fast::{HashMap, HashSet};

use crate::dmi::Metadata;

pub use lodepng::RGBA;

pub const CLEAR: RGBA = RGBA { r: 0, g: 0, b: 0, a: 0 };

pub type Pixels = Rc<Vec<RGBA>>;
pub type FrameDigest = [u8; 32];
type FrameSlot<T> = Option<(Weak<Vec<RGBA>>, T)>;

thread_local! {
    // Cache only shared immutable frames. Unique frames remain directly writable.
    static FRAME_DIGESTS: RefCell<Vec<FrameSlot<FrameDigest>>> =
        RefCell::new(vec![None; 4096]);
    static MASKS: RefCell<Vec<FrameSlot<bool>>> =
        RefCell::new(vec![None; 256]);
    static FRAME_ALPHA_MASKS: RefCell<Vec<FrameSlot<Rc<AlphaMask>>>> =
        RefCell::new(vec![None; 4096]);
}

/// Compact 1-bit alpha mask for a single sprite frame, indexed in 1-based
/// BYOND coordinates (`x = 1..=w`, `y = 1..=h` upward Y).
#[derive(Clone, Debug)]
pub struct AlphaMask {
    pub w: u16,
    pub h: u16,
    /// 1-based BYOND coordinates `[min_x, min_y, max_x, max_y]`, or `None` if 100% transparent.
    pub bbox: Option<[u16; 4]>,
    /// 1 bit per pixel (`p.a > 0`), indexed by `(byond_y - 1) * w + (byond_x - 1)`.
    pub bits: Vec<u64>,
}

impl AlphaMask {
    #[inline]
    pub fn get(&self, bx: u16, by: u16) -> bool {
        if bx == 0 || by == 0 || bx > self.w || by > self.h {
            return false;
        }
        self.get_unchecked_1based(bx, by)
    }

    #[inline]
    pub fn get_unchecked_1based(&self, bx: u16, by: u16) -> bool {
        let idx = (by as usize - 1) * self.w as usize + (bx as usize - 1);
        (self.bits[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    fn build(pixels: &[RGBA], w: u32, h: u32) -> Option<Self> {
        let w16 = u16::try_from(w).ok()?;
        let h16 = u16::try_from(h).ok()?;
        if w16 == 0 || h16 == 0 {
            return None;
        }
        let w_us = w16 as usize;
        let h_us = h16 as usize;
        let total = w_us.checked_mul(h_us)?;
        if pixels.len() < total {
            return None;
        }
        let mut bits = vec![0u64; total.div_ceil(64)];
        let mut min_x = u16::MAX;
        let mut min_y = u16::MAX;
        let mut max_x = 0u16;
        let mut max_y = 0u16;
        for top_y in 0..h_us {
            let byond_y = (h_us - top_y) as u16;
            let row_bit_base = (byond_y as usize - 1) * w_us;
            let row = &pixels[top_y * w_us..(top_y + 1) * w_us];
            for (x0, p) in row.iter().enumerate() {
                if p.a > 0 {
                    let bx = (x0 + 1) as u16;
                    let bit_idx = row_bit_base + x0;
                    bits[bit_idx >> 6] |= 1u64 << (bit_idx & 63);
                    if bx < min_x { min_x = bx; }
                    if bx > max_x { max_x = bx; }
                    if byond_y < min_y { min_y = byond_y; }
                    if byond_y > max_y { max_y = byond_y; }
                }
            }
        }
        let bbox = (min_x <= max_x).then_some([min_x, min_y, max_x, max_y]);
        Some(AlphaMask { w: w16, h: h16, bbox, bits })
    }
}

pub fn frame_alpha_mask(frame: &Pixels, w: u32, h: u32) -> Option<Rc<AlphaMask>> {
    let ptr = Rc::as_ptr(frame);
    FRAME_ALPHA_MASKS.with_borrow_mut(|slots| {
        let index = frame_slot(frame, slots.len());
        let slot = &mut slots[index];
        if let Some((id, mask)) = slot {
            if id.as_ptr() == ptr && u32::from(mask.w) == w && u32::from(mask.h) == h {
                return Some(mask.clone());
            }
        }
        let mask = Rc::new(AlphaMask::build(frame, w, h)?);
        *slot = Some((Rc::downgrade(frame), mask.clone()));
        Some(mask)
    })
}

fn frame_slot(frame: &Pixels, len: usize) -> usize {
    let addr = Rc::as_ptr(frame) as usize;
    ((addr >> 4) ^ (addr >> 16)) % len
}

pub fn writable_pixels(frame: &mut Pixels) -> &mut Vec<RGBA> {
    // A cached shared frame can become unique after other icons are dropped.
    // Evict our weak keys before mutation to keep its Rc allocation in place.
    if Rc::strong_count(frame) == 1 && Rc::weak_count(frame) != 0 {
        fn forget<T>(slots: &mut [FrameSlot<T>], frame: &Pixels) {
            let index = frame_slot(frame, slots.len());
            if slots[index].as_ref().is_some_and(|(key, _)| key.as_ptr() == Rc::as_ptr(frame)) {
                slots[index] = None;
            }
        }
        FRAME_DIGESTS.with_borrow_mut(|slots| forget(slots, frame));
        MASKS.with_borrow_mut(|slots| forget(slots, frame));
        FRAME_ALPHA_MASKS.with_borrow_mut(|slots| forget(slots, frame));
    }
    Rc::make_mut(frame)
}

pub fn frame_digest(frame: &Pixels) -> FrameDigest {
    use sha2::{Digest, Sha256};
    if Rc::strong_count(frame) == 1 {
        return Sha256::digest(lodepng::bytemuck::cast_slice::<RGBA, u8>(frame.as_slice())).into();
    }
    let ptr = Rc::as_ptr(frame);
    FRAME_DIGESTS.with_borrow_mut(|slots| {
        let index = frame_slot(frame, slots.len());
        let slot = &mut slots[index];
        if let Some((id, digest)) = slot {
            if id.as_ptr() == ptr { return *digest; }
        }
        let digest = Sha256::digest(lodepng::bytemuck::cast_slice::<RGBA, u8>(frame.as_slice())).into();
        *slot = Some((Rc::downgrade(frame), digest));
        digest
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelOp {
    Blend(Blend, u32, i32, i32),
    Tint(Blend, [u8; 4]),
    Scale(u32, u32),
    Flip(i32),
    Turn(u32),
}

type PixelKey = (usize, usize, u32, PixelOp);

#[derive(Default)]
struct PixelCache {
    entries: HashMap<PixelKey, Pixels>,
    // Keep the operands alive for as long as their pointer identities are keys.
    order: std::collections::VecDeque<(PixelKey, Pixels, Option<Pixels>, usize)>,
    bytes: usize,
}

thread_local! {
    static PIXEL_CACHE: RefCell<PixelCache> = RefCell::default();
}

/// Clear all thread-local frame digest, mask, alpha-mask, and pixel transform caches.
pub fn reset_pixel_caches() {
    FRAME_DIGESTS.with_borrow_mut(|slots| slots.fill(None));
    MASKS.with_borrow_mut(|slots| slots.fill(None));
    FRAME_ALPHA_MASKS.with_borrow_mut(|slots| slots.fill(None));
    PIXEL_CACHE.with_borrow_mut(|x| *x = Default::default());
}

/// Returns true when all thread-local frame digest/pixel caches are empty.
pub fn pixel_caches_empty() -> bool {
    FRAME_DIGESTS.with_borrow(|d| d.iter().all(Option::is_none))
        && MASKS.with_borrow(|m| m.iter().all(Option::is_none))
        && FRAME_ALPHA_MASKS.with_borrow(|a| a.iter().all(Option::is_none))
        && PIXEL_CACHE.with_borrow(|c| c.entries.is_empty())
}

pub fn transform_frame(
    image: &mut Pixels,
    width: u32,
    op: PixelOp,
    second: Option<&Pixels>,
    apply: impl FnOnce(&mut Pixels),
) {
    const LIMIT: usize = 16 * 1024 * 1024;
    if Rc::strong_count(image) == 1 {
        apply(image);
        return;
    }
    let key = (
        Rc::as_ptr(image) as usize,
        second.map_or(0, |p| Rc::as_ptr(p) as usize),
        width,
        op,
    );
    if let Some(hit) = PIXEL_CACHE.with_borrow(|cache| cache.entries.get(&key).cloned()) {
        *image = hit;
        return;
    }
    let input = image.clone();
    apply(image);
    let bytes = (input.len() + second.map_or(0, |p| p.len()) + image.len()) * size_of::<RGBA>();
    if bytes > LIMIT { return; }
    PIXEL_CACHE.with_borrow_mut(|cache| {
        while cache.bytes + bytes > LIMIT || cache.entries.len() >= 2048 {
            let (key, _, _, cost) = cache.order.pop_front().unwrap();
            cache.entries.remove(&key);
            cache.bytes -= cost;
        }
        cache.bytes += bytes;
        cache.order.push_back((key, input, second.cloned(), bytes));
        cache.entries.insert(key, image.clone());
    });
}

/// One icon_state: `dirs * frames` images of `w * h` pixels, frame-major (as in a DMI).
#[derive(Clone)]
pub struct Sprite {
    pub w: u32,
    pub h: u32,
    pub dirs: usize,
    pub frames: usize,
    pub delays: Vec<f32>,
    pub movement: bool,
    pub loop_count: u32,
    pub rewind: bool,
    // Selections and icon copies share each frame until a pixel is changed.
    pub images: Vec<Pixels>,
}

impl Sprite {
    pub fn empty(w: u32, h: u32) -> Sprite {
        Sprite {
            w,
            h,
            dirs: 1,
            frames: 1,
            movement: false,
            loop_count: 0,
            rewind: false,
            delays: Vec::new(),
            images: vec![Rc::new(vec![CLEAR; (w * h) as usize])],
        }
    }

    /// The image for (dir index, frame), falling back like BYOND does when one
    /// side of a blend has fewer dirs or frames.
    pub fn at(&self, dir: usize, frame: usize) -> &Pixels {
        let d = if dir < self.dirs { dir } else { 0 };
        let f = frame % self.frames.max(1);
        &self.images[f * self.dirs + d]
    }

    /// `self.Blend(other, mode, x, y)`: `other` placed with its bottom-left
    /// pixel at (x, y) of self.
    pub fn blend(&self, other: &Sprite, mode: Blend, x: i32, y: i32) -> Sprite {
        let dirs = self.dirs.max(other.dirs);
        let frames = self.frames.max(other.frames);
        let delays = (0..frames)
            .map(|f| self.delays.get(f % self.frames).copied().unwrap_or(1.0))
            .collect();
        let mut images = Vec::with_capacity(dirs * frames);
        for f in 0..frames {
            for d in 0..dirs {
                let a = self.at(d, f);
                let b = other.at(d, f);
                let mut out = a.clone();
                blend_image(&mut out, self.w, b, other.w, mode, x, y);
                images.push(out);
            }
        }
        Sprite {
            w: self.w,
            h: self.h,
            dirs,
            frames,
            delays,
            images,
            movement: self.movement,
            loop_count: self.loop_count,
            rewind: if self.frames == 1 && other.frames > 1 {
                other.rewind
            } else {
                self.rewind
            },
        }
    }

    pub fn set_intensity(&mut self, [r, g, b]: [f32; 3]) {
        if r < 0.0 {
            return;
        }
        let factors = [r, if g < 0.0 { r } else { g }, if b < 0.0 { r } else { b }];
        for image in &mut self.images {
            // The 516.1689 Linux rasterizer multiplies complete 16-pixel
            // batches in single precision, then handles its last 1..16 pixels
            // with extended precision. Half-integer products distinguish them.
            let batch_end = image.len().saturating_sub(1) / 16 * 16;
            for (i, p) in writable_pixels(image).iter_mut().enumerate() {
                let [r, g, b] = std::array::from_fn(|c| {
                    let v = [p.r, p.g, p.b][c];
                    let product = if i < batch_end {
                        f64::from(f32::from(v) * factors[c])
                    } else {
                        f64::from(v) * f64::from(factors[c])
                    };
                    let rounded = (product + 0.5).trunc();
                    if rounded > f64::from(i32::MAX) {
                        0
                    } else {
                        rounded as u8
                    }
                });
                *p = RGBA::new(r, g, b, p.a);
            }
        }
    }

    pub fn map_pixels(&mut self, f: impl Fn(RGBA) -> RGBA) {
        for img in &mut self.images {
            for p in writable_pixels(img) {
                *p = f(*p);
            }
        }
    }

    /// Rebuild every image as a `w * h` image whose pixel (x, y) (0-based,
    /// top-left) comes from `src(old_image, x, y)`.
    fn remap(&mut self, w: u32, h: u32, op: Option<PixelOp>, src: impl Fn(&[RGBA], u32, u32) -> RGBA) {
        let remap_frame = |img: &mut Pixels| {
            let old = &**img;
            let mut out = Vec::with_capacity((w * h) as usize);
            for y in 0..h {
                for x in 0..w {
                    out.push(src(old, x, y));
                }
            }
            *img = Rc::new(out);
        };
        for img in &mut self.images {
            if let Some(op) = op {
                transform_frame(img, self.w, op, None, remap_frame);
            } else {
                remap_frame(img);
            }
        }
        self.w = w;
        self.h = h;
    }

    /// Scale(w, h): nearest pixel when growing, the average of the covered
    /// pixels when shrinking (each axis on its own, like BYOND).
    pub fn scale(&mut self, w: u32, h: u32) {
        let (ow, oh) = (self.w, self.h);
        if (w, h) == (ow, oh) || w == 0 || h == 0 {
            return;
        }
        for img in &mut self.images {
            transform_frame(img, ow, PixelOp::Scale(w, h), None, |img| {
                *img = Rc::new(resample(img, ow, oh, w, h));
            });
        }
        self.w = w;
        self.h = h;
    }

    /// Crop(x1, y1, x2, y2) in BYOND coordinates; may grow the icon.
    pub fn crop(&mut self, x1: i32, y1: i32, x2: i32, y2: i32) {
        let (x1, x2) = (x1.min(x2), x1.max(x2));
        let (y1, y2) = (y1.min(y2), y1.max(y2));
        let (ow, oh) = (self.w as i32, self.h as i32);
        let (w, h) = ((x2 - x1 + 1).max(1) as u32, (y2 - y1 + 1).max(1) as u32);
        self.remap(w, h, None, |img, x, y| {
            // New (x, y) top-left -> BYOND coords in the old icon.
            let bx = x1 + x as i32;
            let by = y2 - y as i32;
            if bx < 1 || bx > ow || by < 1 || by > oh {
                CLEAR
            } else {
                img[((oh - by) * ow + bx - 1) as usize]
            }
        });
    }

    /// Shift(dir, offset, wrap).
    pub fn shift(&mut self, dir: i32, offset: i32, wrap: bool) {
        if !matches!(dir, 1 | 2 | 4 | 5 | 6 | 8 | 9 | 10) {
            return;
        }
        let (w, h) = (i64::from(self.w), i64::from(self.h));
        let offset = i64::from(offset);
        let (mut dx, mut dy) = (0i64, 0i64);
        if dir & 1 != 0 {
            dy -= offset; // north: up = smaller row index
        }
        if dir & 2 != 0 {
            dy += offset;
        }
        if dir & 4 != 0 {
            dx += offset;
        }
        if dir & 8 != 0 {
            dx -= offset;
        }
        self.remap(self.w, self.h, None, |img, x, y| {
            let (mut sx, mut sy) = (i64::from(x) - dx, i64::from(y) - dy);
            if wrap {
                sx = sx.rem_euclid(w);
                sy = sy.rem_euclid(h);
            }
            if sx < 0 || sx >= w || sy < 0 || sy >= h {
                CLEAR
            } else {
                img[(sy * w + sx) as usize]
            }
        });
    }

    /// Turn(angle): clockwise, about the center, same size.
    pub fn turn(&mut self, angle: f32) {
        if !angle.is_finite() || self.w != self.h {
            return;
        }
        let side = self.w;
        let key = Some(PixelOp::Turn(angle.to_bits()));
        let integer = angle.fract() == 0.0
            && f64::from(angle) >= f64::from(i32::MIN)
            && f64::from(angle) <= f64::from(i32::MAX);
        let degrees = (angle as i32).rem_euclid(360);
        if integer && degrees % 90 == 0 {
            if degrees == 0 {
                return;
            }
            self.remap(side, side, key, |src, x, y| {
                let (sx, sy) = match degrees {
                    90 => (y, side - 1 - x),
                    180 => (side - 1 - x, side - 1 - y),
                    _ => (side - 1 - y, x),
                };
                src[(sy * side + sx) as usize]
            });
            return;
        }
        if let Some(map) = turn::coordinates(side, angle) {
            self.remap(side, side, key, |src, x, y| {
                let index = map[(y * side + x) as usize];
                if index == u16::MAX { CLEAR } else { src[index as usize] }
            });
            return;
        }
        let map = rotation_map(side, angle);
        self.remap(side, side, key, |src, x, y| {
            let index = map[(y * side + x) as usize];
            if index == u32::MAX {
                CLEAR
            } else {
                src[index as usize]
            }
        });
    }

    pub fn flip(&mut self, dir: i32) {
        let (w, h) = (self.w, self.h);
        let axis = match dir {
            4 | 8 => 4,
            1 | 2 => 1,
            5 | 10 if w == h => 5,
            6 | 9 if w == h => 6,
            _ => return,
        };
        self.remap(w, h, Some(PixelOp::Flip(axis)), |img, x, y| {
            let (sx, sy) = match axis {
                4 => (w - 1 - x, y),
                1 => (x, h - 1 - y),
                5 => (y, x),
                _ => (w - 1 - y, h - 1 - x),
            };
            img[(sy * w + sx) as usize]
        });
    }
}

fn rotation_map(side: u32, angle: f32) -> Vec<u32> {
    let mut indices = vec![u32::MAX; side as usize * side as usize];
    let mut weights = vec![0.0f32; indices.len()];
    let (sin, cos) = (angle * f32::from_bits(0x3c8efa2e)).sin_cos();
    let center = (f64::from(side) - 1.0) * 0.5;
    for y in 0..side {
        let dy = y as f32 - center as f32;
        for x in 0..side {
            let dx = f64::from(x) - center;
            let tx = center + dx * f64::from(cos) - f64::from(dy * sin);
            let ty = (center + dx * f64::from(sin) + f64::from(dy * cos)) as f32;
            let left = (tx + 0.1).floor() as i32;
            let right = (tx - 0.1).ceil() as i32;
            let top = (f64::from(ty) + 0.1).floor() as i32;
            let bottom = (f64::from(ty) - 0.1).ceil() as i32;
            let left_weight = 1.0 + f64::from(left) - f64::from(tx as f32);
            let right_weight = (1.0 - (f64::from(right) - f64::from(tx as f32))) as f32;
            let top_weight = (1.0 + f64::from(top) - f64::from(ty)) as f32;
            let bottom_weight = (1.0 - (f64::from(bottom) - f64::from(ty))) as f32;
            for (px, py, weight) in [
                (left, top, left_weight * f64::from(top_weight)),
                (
                    left,
                    bottom,
                    f64::from(left_weight as f32) * f64::from(bottom_weight),
                ),
                (right, top, f64::from(right_weight) * f64::from(top_weight)),
                (
                    right,
                    bottom,
                    f64::from(right_weight) * f64::from(bottom_weight),
                ),
            ] {
                if (0..side as i32).contains(&px) && (0..side as i32).contains(&py) {
                    let index = py as usize * side as usize + px as usize;
                    if weight >= f64::from(weights[index]) {
                        weights[index] = weight as f32;
                        indices[index] = y * side + x;
                    }
                }
            }
        }
    }
    indices
}

fn taps(i: u32, len: u32, n: u32) -> Vec<(u32, f64)> {
    if n >= len {
        return vec![(i * len / n, 1.0)];
    }
    let (a, b) = (i as f64 * len as f64 / n as f64, (i + 1) as f64 * len as f64 / n as f64);
    let mut out = Vec::new();
    let mut k = a.floor() as u32;
    while (k as f64) < b && k < len {
        let cover = b.min(k as f64 + 1.0) - a.max(k as f64);
        if cover > 0.0 {
            out.push((k, cover));
        }
        k += 1;
    }
    out
}

fn resample(img: &[RGBA], w: u32, h: u32, nw: u32, nh: u32) -> Vec<RGBA> {
    if nw >= w && nh >= h {
        let width = nw as usize;
        let xs: Vec<usize> = (0..nw).map(|x| (u64::from(x) * u64::from(w) / u64::from(nw)) as usize).collect();
        let mut out = Vec::with_capacity(width * nh as usize);
        let mut previous = None;
        for y in 0..nh {
            let sy = (u64::from(y) * u64::from(h) / u64::from(nh)) as usize;
            if previous == Some(sy) {
                out.extend_from_within(out.len() - width..);
            } else {
                let row = &img[sy * w as usize..(sy + 1) * w as usize];
                out.extend(xs.iter().map(|&x| row[x]));
                previous = Some(sy);
            }
        }
        return out;
    }
    let xt: Vec<Vec<(u32, f64)>> = (0..nw).map(|x| taps(x, w, nw)).collect();
    let mut out = Vec::with_capacity((nw * nh) as usize);
    for y in 0..nh {
        let yt = taps(y, h, nh);
        for xs in &xt {
            let mut acc = [0.0f64; 4];
            let mut wsum = 0.0;
            let mut color_weight = 0.0;
            for &(sy, wy) in &yt {
                for &(sx, wx) in xs {
                    let q = img[(sy * w + sx) as usize];
                    let wt = wx * wy;
                    if q.a != 0 {
                        acc[0] += q.r as f64 * wt;
                        acc[1] += q.g as f64 * wt;
                        acc[2] += q.b as f64 * wt;
                        color_weight += wt;
                    }
                    acc[3] += q.a as f64 * wt;
                    wsum += wt;
                }
            }
            let mean = |sum: f64, weight: f64| (sum / weight + 1e-9).floor().clamp(0.0, 255.0) as u8;
            out.push(if color_weight > 0.0 {
                RGBA::new(mean(acc[0], color_weight), mean(acc[1], color_weight),
                    mean(acc[2], color_weight), mean(acc[3], wsum))
            } else {
                CLEAR
            });
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Blend {
    Add,
    Subtract,
    Multiply,
    Overlay,
    Underlay,
    Or,
}

impl Blend {
    /// ICON_ADD = 0, ICON_SUBTRACT = 1, ICON_MULTIPLY = 2, ICON_OVERLAY = 3,
    /// ICON_AND = 4 (uses additive RGB), ICON_OR = 5, ICON_UNDERLAY = 6.
    pub fn from_num(n: f32) -> Blend {
        match n as i32 {
            0 => Blend::Add,
            1 => Blend::Subtract,
            2 => Blend::Multiply,
            4 => Blend::Add,
            3 => Blend::Overlay,
            5 => Blend::Or,
            6 => Blend::Underlay,
            _ => Blend::Add,
        }
    }

    pub fn from_name(s: &str) -> Option<Blend> {
        Some(match s.to_ascii_lowercase().as_str() {
            "add" => Blend::Add,
            "subtract" => Blend::Subtract,
            "multiply" => Blend::Multiply,
            "overlay" => Blend::Overlay,
            "underlay" => Blend::Underlay,
            "or" => Blend::Or,
            _ => return None,
        })
    }
}

fn mul8(x: u8, y: u8) -> u8 {
    ((x as u32 * y as u32 + 127) / 255) as u8
}

fn union_alpha(a: u8, b: u8) -> u8 {
    (u16::from(a) + u16::from(b) - u16::from(mul8(a, b))) as u8
}

fn over(top: RGBA, bottom: RGBA) -> RGBA {
    if top.a == 0 {
        return bottom;
    }
    if bottom.a == 0 {
        return top;
    }
    let mix = |t, b| mul8(t, top.a).saturating_add(mul8(b, 255 - top.a));
    RGBA::new(
        mix(top.r, bottom.r),
        mix(top.g, bottom.g),
        mix(top.b, bottom.b),
        union_alpha(top.a, bottom.a),
    )
}

pub fn white_mask(frame: &Pixels) -> bool {
    if Rc::strong_count(frame) == 1 {
        return frame.iter().all(|p| *p == RGBA::new(255, 255, 255, 255));
    }
    let ptr = Rc::as_ptr(frame);
    MASKS.with_borrow_mut(|slots| {
        let index = frame_slot(frame, slots.len());
        if let Some((key, white)) = &slots[index] {
            if key.as_ptr() == ptr { return *white; }
        }
        let white = frame.iter().all(|p| *p == RGBA::new(255, 255, 255, 255));
        slots[index] = Some((Rc::downgrade(frame), white));
        white
    })
}

pub fn blend_image(dst: &mut Pixels, width: u32, src: &Pixels, sw: u32, mode: Blend, x: i32, y: i32) {
    if mode == Blend::Multiply && (x, y) == (1, 1) && width == sw && dst.len() == src.len() && white_mask(src) {
        return;
    }
    transform_frame(dst, width, PixelOp::Blend(mode, sw, x, y), Some(src), |dst| {
        blend_frame(writable_pixels(dst).as_mut_slice(), width, src, sw, mode, x, y);
    });
}

pub fn blend_frame(dst: &mut [RGBA], width: u32, src: &[RGBA], src_width: u32, mode: Blend, x: i32, y: i32) {
    if dst.is_empty() { return; }
    let (w, sw) = (i64::from(width), i64::from(src_width.max(1)));
    let left = i64::from(x) - 1;
    let top = dst.len() as i64 / w - src.len() as i64 / sw - (i64::from(y) - 1);
    let start = left.clamp(0, w) as usize;
    let end = (left + sw).clamp(0, w) as usize;
    if start == end { return; }
    let bottom = (top + src.len() as i64 / sw).min(dst.len() as i64 / w);
    for row in top.max(0)..bottom {
        let offset = ((row - top) * sw + start as i64 - left) as usize;
        let base = (row * w) as usize;
        let pairs = dst[base + start..base + end].iter_mut().zip(&src[offset..offset + end - start]);
        match mode {
            Blend::Overlay => { for (p, q) in pairs { *p = over(*q, *p); } }
            _ => { for (p, q) in pairs { *p = blend_px(*p, *q, mode); } }
        }
    }
}

/// BYOND's icon-on-icon Blend for one pixel (`a` is the icon being changed).
pub fn blend_px(a: RGBA, b: RGBA, mode: Blend) -> RGBA {
    match mode {
        Blend::Overlay => over(b, a),
        Blend::Underlay => over(a, b),
        Blend::Add | Blend::Subtract | Blend::Multiply if a.a == 0 => a,
        Blend::Add | Blend::Subtract | Blend::Multiply if b.a == 0 => b,
        Blend::Add => RGBA::new(a.r.saturating_add(b.r), a.g.saturating_add(b.g), a.b.saturating_add(b.b), mul8(a.a, b.a)),
        Blend::Subtract => RGBA::new(a.r.saturating_sub(b.r), a.g.saturating_sub(b.g), a.b.saturating_sub(b.b), mul8(a.a, b.a)),
        Blend::Multiply => RGBA::new(mul8(a.r, b.r), mul8(a.g, b.g), mul8(a.b, b.b), mul8(a.a, b.a)),
        Blend::Or if a.a == 0 => b,
        Blend::Or if b.a == 0 => a,
        Blend::Or => blend_color(a, b, mode),
    }
}

pub fn blend_color(pixel: RGBA, color: RGBA, mode: Blend) -> RGBA {
    let alpha = mul8(pixel.a, color.a);
    match mode {
        Blend::Add => RGBA::new(
            pixel.r.saturating_add(color.r),
            pixel.g.saturating_add(color.g),
            pixel.b.saturating_add(color.b),
            alpha,
        ),
        Blend::Subtract => RGBA::new(
            pixel.r.saturating_sub(color.r),
            pixel.g.saturating_sub(color.g),
            pixel.b.saturating_sub(color.b),
            alpha,
        ),
        Blend::Multiply => RGBA::new(
            mul8(pixel.r, color.r),
            mul8(pixel.g, color.g),
            mul8(pixel.b, color.b),
            alpha,
        ),
        Blend::Or => RGBA::new(
            pixel.r.saturating_add(color.r),
            pixel.g.saturating_add(color.g),
            pixel.b.saturating_add(color.b),
            union_alpha(pixel.a, color.a),
        ),
        Blend::Overlay => over(color, pixel),
        Blend::Underlay => over(pixel, color),
    }
}

/// "#rgb", "#rgba", "#rrggbb" or "#rrggbbaa", or BYOND named colors.
pub fn parse_color(s: &str) -> Option<RGBA> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix('#') {
        if !h.is_ascii() {
            return None;
        }
        let n = |i: usize, len: usize| u8::from_str_radix(&h[i..i + len], 16).ok();
        return Some(match h.len() {
            3 => RGBA::new(n(0, 1)? * 17, n(1, 1)? * 17, n(2, 1)? * 17, 255),
            4 => RGBA::new(n(0, 1)? * 17, n(1, 1)? * 17, n(2, 1)? * 17, n(3, 1)? * 17),
            6 => RGBA::new(n(0, 2)?, n(2, 2)?, n(4, 2)?, 255),
            8 => RGBA::new(n(0, 2)?, n(2, 2)?, n(4, 2)?, n(6, 2)?),
            _ => return None,
        });
    }
    match s.to_ascii_lowercase().as_str() {
        "black" => Some(RGBA::new(0, 0, 0, 255)),
        "silver" => Some(RGBA::new(192, 192, 192, 255)),
        "gray" | "grey" => Some(RGBA::new(128, 128, 128, 255)),
        "white" => Some(RGBA::new(255, 255, 255, 255)),
        "maroon" => Some(RGBA::new(128, 0, 0, 255)),
        "red" => Some(RGBA::new(255, 0, 0, 255)),
        "purple" => Some(RGBA::new(128, 0, 128, 255)),
        "fuchsia" | "magenta" => Some(RGBA::new(255, 0, 255, 255)),
        "green" => Some(RGBA::new(0, 192, 0, 255)),
        "lime" => Some(RGBA::new(0, 255, 0, 255)),
        "olive" | "gold" => Some(RGBA::new(128, 128, 0, 255)),
        "yellow" => Some(RGBA::new(255, 255, 0, 255)),
        "navy" => Some(RGBA::new(0, 0, 128, 255)),
        "blue" => Some(RGBA::new(0, 0, 255, 255)),
        "teal" => Some(RGBA::new(0, 128, 128, 255)),
        "aqua" | "cyan" => Some(RGBA::new(0, 255, 255, 255)),
        "none" | "transparent" => Some(CLEAR),
        _ => None,
    }
}

pub fn color_text(p: RGBA) -> String {
    if p.a == 255 {
        format!("#{:02x}{:02x}{:02x}", p.r, p.g, p.b)
    } else {
        format!("#{:02x}{:02x}{:02x}{:02x}", p.r, p.g, p.b, p.a)
    }
}

pub fn swap_color(p: RGBA, from: RGBA, to: RGBA, match_alpha: bool) -> RGBA {
    if (from.a == 0 && p.a == 0)
        || (p.r == from.r
            && p.g == from.g
            && p.b == from.b
            && if match_alpha { p.a == from.a } else { p.a != 0 })
    {
        if to.a == 0 {
            CLEAR
        } else if match_alpha || p.a == 0 {
            to
        } else {
            RGBA::new(to.r, to.g, to.b, p.a)
        }
    } else {
        p
    }
}

/// A color matrix as 5 rows of 4 (r, g, b, a inputs, then constants).
pub type ColorMatrix = [[f32; 4]; 5];

pub fn apply_matrix(p: RGBA, m: &ColorMatrix) -> RGBA {
    let v = [p.r, p.g, p.b, p.a];
    let ch = |c: usize| {
        let mut x = f64::from(m[4][c]) * 255.0;
        for i in 0..4 {
            x += f64::from(v[i]) * f64::from(m[i][c]);
        }
        x.round() as u8
    };
    RGBA::new(ch(0), ch(1), ch(2), ch(3))
}

/// An icon: named states of one size.
#[derive(Clone)]
pub struct Icon {
    pub w: u32,
    pub h: u32,
    pub states: Vec<(String, Sprite)>,
}

impl Icon {
    /// Identify the input to DMI encoding, including metadata and frame order.
    pub fn render_key(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.w.to_le_bytes());
        hash.update(self.h.to_le_bytes());
        for (name, s) in &self.states {
            hash.update(name.len().to_le_bytes());
            hash.update(name.as_bytes());
            hash.update(s.w.to_le_bytes());
            hash.update(s.h.to_le_bytes());
            hash.update(s.dirs.to_le_bytes());
            hash.update(s.frames.to_le_bytes());
            hash.update([s.movement as u8, s.rewind as u8]);
            hash.update(s.loop_count.to_le_bytes());
            hash.update(s.delays.len().to_le_bytes());
            for delay in &s.delays { hash.update(delay.to_le_bytes()); }
            hash.update(s.images.len().to_le_bytes());
            for frame in &s.images {
                hash.update(frame.len().to_le_bytes());
                hash.update(frame_digest(frame));
            }
        }
        hash.finalize().into()
    }

    /// A generated slot remembers the delay even when a one-frame DMI export omits it.
    pub fn single_frame_delays(&self) -> impl Iterator<Item = (usize, f32)> + '_ {
        self.states
            .iter()
            .enumerate()
            .filter_map(|(i, (_, state))| {
                let delay = *state.delays.first()?;
                (state.frames == 1 && delay != 1.0).then_some((i, delay))
            })
    }

    pub fn names(&self) -> impl Iterator<Item = &String> {
        let mut seen = std::collections::HashSet::new();
        self.states
            .iter()
            .map(|(name, _)| name)
            .filter(move |name| seen.insert(*name))
    }

    pub fn state(&self, name: &str) -> Option<&Sprite> {
        self.states.iter().find(|(n, _)| n == name).map(|(_, s)| s)
    }

    pub fn select_sprite(
        sprite: &Sprite,
        dir: Option<usize>,
        frame: Option<usize>,
        moving: Option<bool>,
    ) -> Sprite {
        if frame.is_none() && dir.is_none() {
            let mut selected = sprite.clone();
            if moving.is_some() {
                selected.movement = false;
            }
            return selected;
        }
        let frames = frame.map_or(sprite.frames, |_| 1);
        let dirs = dir.map_or(sprite.dirs, |_| 1);
        let mut images = Vec::with_capacity(frames * dirs);
        for f in 0..frames {
            let sf = frame.unwrap_or(f);
            for d in 0..dirs {
                images.push(sprite.at(dir.unwrap_or(d), sf).clone());
            }
        }
        let delays = match frame {
            Some(f) => sprite.delays.get(f).copied().into_iter().collect(),
            None => sprite.delays.clone(),
        };
        Sprite {
            w: sprite.w,
            h: sprite.h,
            dirs,
            frames,
            movement: if moving.is_some() { false } else { sprite.movement },
            loop_count: sprite.loop_count,
            rewind: sprite.rewind,
            delays,
            images,
        }
    }

    pub fn select(
        &self,
        name: Option<&str>,
        dir: Option<usize>,
        frame: Option<usize>,
        moving: Option<bool>,
    ) -> Icon {
        if name.is_some_and(|n| self.state(n).is_none()) {
            return self.clone();
        }
        let mut states = Vec::new();
        let mut seen = HashSet::default();
        for (state, sprite) in &self.states {
            if name.is_some_and(|n| n != state)
                || moving.is_some_and(|m| m != sprite.movement)
                || !seen.insert((state.as_str(), sprite.movement))
                || dir.is_some_and(|d| d >= sprite.dirs)
                || frame.is_some_and(|f| f >= sprite.frames)
            {
                continue;
            }
            let selected = Self::select_sprite(sprite, dir, frame, moving);
            states.push((
                if name.is_some() {
                    String::new()
                } else {
                    state.clone()
                },
                selected,
            ));
        }
        Icon {
            w: self.w,
            h: self.h,
            states,
        }
    }

    /// Insert uses the first source state, including when the argument is a
    /// whole DMI. The selectors address destination cells. Their corresponding
    /// source facing and frame are used when available.
    pub fn insert(
        &mut self,
        other: &Icon,
        name: &str,
        dir: Option<usize>,
        frame: Option<usize>,
        moving: bool,
        delay: f32,
    ) {
        let Some((_, src)) = other.states.first() else {
            return;
        };
        if (self.w, self.h) != (other.w, other.h) {
            self.for_each(|s| s.scale(other.w, other.h));
            (self.w, self.h) = (other.w, other.h);
        }
        let pos = self
            .states
            .iter()
            .position(|(n, s)| n == name && s.movement == moving)
            .unwrap_or_else(|| {
                let mut sprite = Sprite::empty(self.w, self.h);
                sprite.movement = moving;
                sprite.loop_count = src.loop_count;
                sprite.rewind = src.rewind;
                self.states.push((name.into(), sprite));
                self.states.len() - 1
            });
        let dst = &mut self.states[pos].1;
        let old_frames = dst.frames;
        if frame.is_some_and(|f| f >= dst.frames + 16) {
            return;
        }
        let dirs = dst.dirs.max(match dir {
            None => src.dirs,
            Some(0) => 1,
            Some(1..=3) => 4,
            Some(_) => 8,
        });
        let frames = dst.frames.max(frame.map_or(src.frames, |f| f + 1));
        if (dirs, frames) != (dst.dirs, dst.frames) {
            let empty = Rc::new(vec![CLEAR; self.w as usize * self.h as usize]);
            let mut images = vec![empty; dirs * frames];
            for (f, row) in dst.images.chunks_exact(dst.dirs).enumerate() {
                images[f * dirs..f * dirs + dst.dirs].clone_from_slice(row);
            }
            dst.images = images;
            dst.dirs = dirs;
            dst.frames = frames;
        }
        if dst.delays.is_empty() {
            dst.delays.push(1.0);
        }
        let period = dst.delays.len();
        for f in period..frames {
            dst.delays.push(dst.delays[f % period]);
        }
        if delay != 0.0 || frame.is_some() {
            dst.rewind = delay < 0.0;
        }
        for f in 0..frames {
            if frame.is_some_and(|i| i != f)
                || (frame.is_none() && src.frames > 1 && f >= src.frames)
            {
                continue;
            }
            let sf = if f < src.frames { f } else { 0 };
            for d in 0..dirs {
                if dir.is_none_or(|i| i == d) && (dir.is_some() || src.dirs == 1 || d < src.dirs) {
                    dst.images[f * dirs + d] = src.at(d, sf).clone();
                }
            }
            if dir.is_none_or(|d| d == 0) {
                if delay != 0.0 {
                    dst.delays[f] = delay.abs();
                } else if frame.is_none() {
                    dst.delays[f] = src.delays.get(sf).copied().unwrap_or(1.0);
                } else if old_frames > 1 {
                    let neighbor = if f == 0 {
                        1
                    } else {
                        (f - 1).min(old_frames - 1)
                    };
                    dst.delays[f] = dst.delays[neighbor];
                }
            }
        }
    }

    pub fn blend_source<'a>(
        other: &'a Icon,
        name: &str,
        moving: bool,
    ) -> Option<&'a Sprite> {
        let mut fallback = other.states.first().map(|(_, s)| s);
        for (n, s) in &other.states {
            if s.movement == moving {
                if n == name {
                    return Some(s);
                }
                if n.is_empty() {
                    fallback = Some(s);
                }
            }
        }
        other
            .states
            .last()
            .filter(|(_, s)| s.movement != moving)
            .map(|(_, s)| s)
            .or(fallback)
    }

    pub fn blend_icon(&mut self, other: &Icon, mode: Blend, x: i32, y: i32) {
        for (name, s) in &mut self.states {
            if let Some(b) = Self::blend_source(other, name, s.movement) {
                if s.dirs >= b.dirs && s.frames >= b.frames {
                    for (i, image) in s.images.iter_mut().enumerate() {
                        let src = b.at(i % s.dirs, i / s.dirs);
                        blend_image(image, s.w, src, b.w, mode, x, y);
                    }
                } else {
                    *s = s.blend(b, mode, x, y);
                }
            }
        }
    }

    pub fn for_each(&mut self, mut f: impl FnMut(&mut Sprite)) {
        for (_, s) in &mut self.states {
            f(s);
        }
    }

    pub fn sync_size(&mut self) {
        if let Some((_, s)) = self.states.first() {
            self.w = s.w;
            self.h = s.h;
        }
    }
}

pub fn decode_icon(bitmap: lodepng::Bitmap<RGBA>, meta: Metadata) -> Icon {
    decode_layout(bitmap, &meta)
}

pub fn decode_layout(bitmap: lodepng::Bitmap<RGBA>, meta: &Metadata) -> Icon {
    if meta.states.is_empty() {
        let (w, h) = (bitmap.width as u32, bitmap.height as u32);
        let sp = Sprite {
            w,
            h,
            dirs: 1,
            frames: 1,
            movement: false,
            loop_count: 0,
            rewind: false,
            delays: Vec::new(),
            images: vec![Rc::new(bitmap.buffer)],
        };
        Icon {
            w,
            h,
            states: vec![(String::new(), sp)],
        }
    } else {
        let (w, h) = (meta.width, meta.height);
        let cols = (bitmap.width as u32 / w.max(1)).max(1);
        let mut states = Vec::with_capacity(meta.states.len());
        let mut decoded: HashMap<u64, Pixels> = HashMap::default();
        for st in &meta.states {
            let dirs = st.dirs.count();
            let frames = st.frames.count();
            let mut images = Vec::with_capacity(dirs * frames);
            for i in 0..dirs * frames {
                let idx = (st.offset + i) as u32;
                let (x0, y0) = ((idx % cols) * w, (idx / cols) * h);
                let mut img = Vec::with_capacity((w * h) as usize);
                for y in 0..h {
                    let row = (y0 + y) as usize;
                    let count = if row < bitmap.height {
                        bitmap.width.saturating_sub(x0 as usize).min(w as usize)
                    } else { 0 };
                    if count > 0 {
                        let start = row * bitmap.width + x0 as usize;
                        img.extend_from_slice(&bitmap.buffer[start..start + count]);
                    }
                    img.resize(img.len() + w as usize - count, CLEAR);
                }
                use std::hash::BuildHasher;
                let hash = decoded.hasher().hash_one(lodepng::bytemuck::cast_slice::<RGBA, u8>(&img));
                let frame = match decoded.get(&hash) {
                    Some(hit) if hit.as_slice() == img.as_slice() => hit.clone(),
                    _ => {
                        let frame = Rc::new(img);
                        decoded.insert(hash, frame.clone());
                        frame
                    }
                };
                images.push(frame);
            }
            let delays = if frames > 1 || st.frames.delay(0) != 1.0 {
                (0..frames).map(|i| st.frames.delay(i)).collect()
            } else {
                Vec::new()
            };
            states.push((
                st.name.clone(),
                Sprite {
                    w,
                    h,
                    dirs,
                    frames,
                    delays,
                    images,
                    movement: st.movement,
                    rewind: st.rewind,
                    loop_count: st.loop_,
                },
            ));
        }
        Icon { w, h, states }
    }
}

fn fmt_delay(n: f32) -> String {
    if n.is_nan() {
        return "nan".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if n.fract() == 0.0 && n.abs() <= 16_777_216.0 {
        return format!("{}", n as i64);
    }
    let x = n as f64;
    if x == 0.0 {
        return "0".into();
    }
    let prec = 6usize;
    let sci = format!("{:.*e}", prec - 1, x);
    let (mant, e) = sci.split_once('e').unwrap();
    let e: i32 = e.parse().unwrap_or(0);
    fn trim_zeros(s: &str) -> &str {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.')
        } else {
            s
        }
    }
    if e < -4 || e >= prec as i32 {
        format!("{}e{}{:02}", trim_zeros(mant), if e < 0 { '-' } else { '+' }, e.abs())
    } else {
        let decimals = (prec as i32 - 1 - e).max(0) as usize;
        trim_zeros(&format!("{:.*}", decimals, x)).to_string()
    }
}

/// Encode states as a DMI (PNG sprite sheet + "Description" metadata).
pub fn encode_dmi(icon: &Icon) -> Result<Vec<u8>, String> {
    let (w, h) = match icon.states.first() {
        Some((_, s)) if icon.w == 0 => (s.w, s.h),
        _ => (icon.w.max(1), icon.h.max(1)),
    };
    let total: usize = icon.states.iter().map(|(_, s)| s.images.len()).sum::<usize>().max(1);
    let cols = (total as f64).sqrt().ceil() as usize;
    let rows = total.div_ceil(cols);
    let (sw, sh) = (cols * w as usize, rows * h as usize);
    let mut sheet = vec![CLEAR; sw * sh];
    let mut meta = format!("# BEGIN DMI\nversion = 4.0\n\twidth = {w}\n\theight = {h}\n");
    let mut idx = 0;
    for (name, s) in &icon.states {
        meta += &format!(
            "state = \"{}\"\n\tdirs = {}\n\tframes = {}\n",
            crate::dmi::escape_name(name),
            s.dirs,
            s.frames
        );
        if s.frames > 1 {
            let d: Vec<String> = (0..s.frames)
                .map(|i| fmt_delay(s.delays.get(i).copied().unwrap_or(1.0)))
                .collect();
            meta += &format!("\tdelay = {}\n", d.join(","));
        }
        if s.loop_count != 0 {
            meta += &format!("\tloop = {}\n", s.loop_count);
        }
        if s.rewind {
            meta += "\trewind = 1\n";
        }
        if s.movement {
            meta += "\tmovement = 1\n";
        }
        for img in &s.images {
            let (x0, y0) = ((idx % cols) * w as usize, (idx / cols) * h as usize);
            for y in 0..(h.min(s.h)) as usize {
                let width = w.min(s.w) as usize;
                let dst = (y0 + y) * sw + x0;
                let src = y * s.w as usize;
                sheet[dst..dst + width].copy_from_slice(&img[src..src + width]);
            }
            idx += 1;
        }
    }
    meta += "# END DMI\n";
    let mut enc = lodepng::Encoder::new();
    enc.set_auto_convert(false);
    enc.set_filter_strategy(lodepng::FilterStrategy::ZERO, false);
    enc.settings_mut().set_level(1);
    use std::io::Write;
    let mut description = flate2::write::ZlibEncoder::new(
        b"Description\0\0".to_vec(),
        flate2::Compression::fast(),
    );
    description.write_all(meta.as_bytes()).map_err(|e| e.to_string())?;
    let chunk = description.finish().map_err(|e| e.to_string())?;
    enc.info_png_mut().create_chunk(lodepng::ChunkPosition::IHDR, b"zTXt", &chunk)
        .map_err(|e| e.to_string())?;
    enc.encode(&sheet, sw, sh).map_err(|e| e.to_string())
}

/// The recipe stores the zero-based frame in a signed byte. All negative
/// byte values select every frame, including when a large DM argument wraps.
pub fn wire_frame(byte: u8) -> Option<usize> {
    (byte as i8 >= 0).then_some(byte as usize)
}

pub fn icon_frame(number: f32) -> Option<usize> {
    (number >= 1.0)
        .then(|| (number as i32 - 1) as u8)
        .and_then(wire_frame)
}

/// DMI dir index (S N E W SE SW NE NW) of a BYOND dir.
pub fn dir_index(dir: i32) -> usize {
    match dir {
        1 => 1,
        4 => 2,
        8 => 3,
        6 => 4,
        10 => 5,
        5 => 6,
        9 => 7,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_turn_rasterizer_also_matches_every_integer_oracle_map() {
        for side in [2, 4, 8, 16, 32, 64] {
            for angle in -359..=359 {
                if angle % 90 == 0 {
                    continue;
                }
                let expected = turn::coordinates(side, angle as f32).unwrap();
                for (i, (index, &reference)) in rotation_map(side, angle as f32)
                    .into_iter()
                    .zip(expected)
                    .enumerate()
                {
                    assert_eq!(
                        index as u16, reference,
                        "{side}px at {angle} degrees, pixel {i}"
                    );
                }
            }
        }
    }
}
