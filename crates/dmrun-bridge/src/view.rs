//! The basic 516.1689 map stream. A grid is an upstream cache rectangle,
//! often larger than the view. Only publish rows at the current camera.
//! All coordinates on the wire and in this decoder are zero based.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Instant;

use serde_json::{json, Value};

use super::click::Target;
mod animation;
mod images;
mod particles;
mod screen;
mod visual;

type Result<T> = std::result::Result<T, &'static str>;
const SHORT: &str = "truncated map frame";
const MAX_SIDE: u16 = 127;
const MAX_ENTITIES: usize = 65_536;
const MAX_APPS: usize = 131_072;
const MAX_AREA_APPS: usize = 131_072;
const MAX_MAP_STRING: usize = 65_536;
const BLIND: u32 = 1;
const SEE_MOBS: u32 = 4;
const SEE_OBJS: u32 = 8;
const SEE_TURFS: u32 = 16;
const SEE_SELF: u32 = 32;
const SEE_THRU: u32 = 512;
// The palette is shared, but the browser receives inline appearance trees.
// Bound both stored edges and the expansion of repeated edges across a view.
const MAX_LAYER_REFS: usize = 256;
const MAX_LAYER_DEPTH: usize = 8;
const MAX_LAYERS_PER_ATOM: usize = 256;
const MAX_LAYERS_PER_VIEW: usize = 8192;
const MAX_LAYER_BYTES: usize = 4 * 1024 * 1024;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).ok_or(SHORT)?;
        self.0 = tail;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn word(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn id(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn string(&mut self) -> Result<&'a [u8]> {
        let n = self
            .0
            .iter()
            .take(MAX_MAP_STRING + 1)
            .position(|&b| b == 0)
            .ok_or("unsupported map string")?;
        Ok(&self.take(n + 1)?[..n])
    }
    fn end(&self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("unsupported map frame suffix")
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Geometry {
    world: [u16; 2],
    buffer: [u16; 2],
    radius: [u16; 2],
}

impl Geometry {
    fn read(r: &mut Reader) -> Result<Self> {
        let world = [r.word()?, r.word()?];
        let buffer = [r.word()?, r.word()?];
        r.take(4)?;
        let view = [r.word()?, r.word()?];
        r.take(8)?;
        r.end()?;
        for i in 0..2 {
            if world[i] == 0
                || !(1..=65).contains(&view[i])
                || buffer[i] < view[i]
                || buffer[i] > MAX_SIDE
            {
                return Err("unsupported map or viewport dimensions");
            }
        }
        Ok(Self {
            world,
            buffer,
            radius: view.map(|n| n / 2),
        })
    }
}

// A marker contributes its byte count plus one additional copies of the
// preceding literal. Each stream has an independently known expanded length.
fn runs(r: &mut Reader, len: usize) -> Result<Vec<u32>> {
    let mut values = Vec::with_capacity(len);
    while values.len() < len {
        let id = r.id()?;
        if id == u32::MAX {
            let previous = *values.last().ok_or("turf run has no preceding cell")?;
            let end = values.len() + usize::from(r.byte()?) + 1;
            if end > len {
                return Err("turf run crosses block boundary");
            }
            values.resize(end, previous);
        } else {
            values.push(id);
        }
    }
    Ok(values)
}

struct Grid {
    origin: [u16; 3],
    width: usize,
    cells: Vec<u32>,
    areas: Vec<Option<u32>>,
    pending_areas: Vec<usize>,
}

impl Grid {
    fn read(r: &mut Reader, geo: Geometry, previous: Option<&Self>) -> Result<Self> {
        let origin = [r.word()?, r.word()?, r.word()?];
        let [w, h] = [0, 1].map(|i| geo.world[i].min(geo.buffer[i]));
        if origin[0].checked_add(w).is_none_or(|x| x > geo.world[0])
            || origin[1].checked_add(h).is_none_or(|y| y > geo.world[1])
        {
            return Err("unsupported turf rectangle");
        }
        if origin[2] == u16::MAX {
            return Err("unsupported turf z coordinate");
        }
        let width = usize::from(w);
        let len = width * usize::from(h);
        let coords = || {
            (origin[1]..origin[1] + h)
                .flat_map(|y| (origin[0]..origin[0] + w).map(move |x| (x, y)))
        };
        let mut areas = vec![None; len];
        let mut pending_areas = Vec::new();
        let cells = if let Some(prev) = previous {
            if prev.origin[2] != origin[2] {
                return Err("scroll changed z without a full grid");
            }
            // A type-20 block contains just the uncovered cells, including
            // diagonal shifts, in scanline order within the new rectangle.
            let missing = coords().filter(|&(x, y)| prev.at(x, y).is_none()).count();
            let mut strip = runs(r, missing)?.into_iter();
            coords()
                .enumerate()
                .map(|(index, (x, y))| {
                    if let Some(old) = prev.index(x, y) {
                        areas[index] = prev.areas[old];
                        Ok(prev.cells[old])
                    } else {
                        pending_areas.push(index);
                        strip.next().ok_or(SHORT)
                    }
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            pending_areas.extend(0..len);
            runs(r, len)?
        };
        r.end()?;
        Ok(Self {
            origin,
            width,
            cells,
            areas,
            pending_areas,
        })
    }

    fn read_areas(&mut self, r: &mut Reader) -> Result<Vec<(u32, u32)>> {
        let ids = runs(r, self.pending_areas.len())?;
        let apps = area_apps(r)?;
        for (index, id) in self.pending_areas.drain(..).zip(ids) {
            self.areas[index] = Some(id);
        }
        Ok(apps)
    }

    fn patch(
        &mut self,
        r: &mut Reader,
        geo: Geometry,
        is_turf_opaque: impl Fn(u32) -> bool,
    ) -> Result<(Vec<(u32, u32)>, bool)> {
        let n = usize::from(r.word()?);
        if n > usize::from(MAX_SIDE).pow(2) {
            return Err("too many changed turfs");
        }
        let mut coords = Vec::with_capacity(n);
        let width = u32::from(geo.world[0]);
        let level_size = width * u32::from(geo.world[1]);
        for _ in 0..n {
            let cell = r.id()?;
            let z = cell / level_size;
            if z >= u32::from(u16::MAX) {
                return Err("unsupported changed turf index");
            }
            let within_level = cell % level_size;
            coords.push((z == u32::from(self.origin[2]))
                .then_some(((within_level % width) as u16, (within_level / width) as u16)));
        }
        let apps = runs(r, n)?;
        let areas = runs(r, n)?;
        let area_apps = if r.0.is_empty() { Vec::new() } else { area_apps(r)? };
        let mut opacity_changed = false;
        for ((pos, app), area) in coords.into_iter().zip(apps).zip(areas) {
            if let Some(i) = pos.and_then(|(x, y)| self.index(x, y)) {
                let prev = self.cells[i];
                if prev != app && !opacity_changed && is_turf_opaque(prev) != is_turf_opaque(app) {
                    opacity_changed = true;
                }
                self.cells[i] = app;
                self.areas[i] = Some(area);
            }
        }
        Ok((area_apps, opacity_changed))
    }

    fn at(&self, x: u16, y: u16) -> Option<u32> {
        self.index(x, y).map(|index| self.cells[index])
    }

    fn index(&self, x: u16, y: u16) -> Option<usize> {
        let dx = usize::from(x.checked_sub(self.origin[0])?);
        let dy = usize::from(y.checked_sub(self.origin[1])?);
        if dx >= self.width {
            return None;
        }
        let index = dy * self.width + dx;
        (index < self.cells.len()).then_some(index)
    }
}

fn area_apps(r: &mut Reader) -> Result<Vec<(u32, u32)>> {
    let count = r.word()?;
    let apps = (0..count).map(|_| Ok((r.id()?, r.id()?))).collect::<Result<Vec<_>>>()?;
    r.end()?;
    Ok(apps)
}

struct DecodedFilter {
    kind: &'static str,
    mask: u32,
    size: f32,
    x: f32,
    y: f32,
    extra_f32: f32,
    flags_or_space: u16,
    density_or_repeat: f32,
    icon_slot: Option<u32>,
    render_source: String,
    rgba: [u8; 4],
    color_matrix: Option<Box<[f32; 20]>>,
    falloff_or_threshold: f32,
    factor: f32,
    blend_mode: u8,
    transform: Option<[f32; 6]>,
}

struct Appearance {
    name: String,
    slot: u32,
    state: String,
    maptext: String,
    maptext_size: [u16; 2],
    maptext_pos: [i16; 2],
    dir: u8,
    opaque: bool,
    mouse: u8,
    invisibility: u8,
    layer: f32,
    verbs: Vec<u32>,
    screen_loc: String,
    plane: i16,
    offset: [i16; 4],
    glide: f32,
    vis_flags: u16,
    appearance_flags: u32,
    image_override: bool,
    explicit_dir: bool,
    blend_mode: u8,
    transform: Option<[f32; 6]>,
    rgba: [u8; 4],
    matrix: Option<Box<[f32; 20]>>,
    filters: Vec<DecodedFilter>,
    render_source: String,
    render_target: String,
    cursor_apps: [Option<u32>; 3],
    layers: [Vec<u32>; 2],
    layers_omitted: bool,
}

fn filter_name_from_id(id: u8) -> Option<&'static str> {
    Some(match id {
        1 => "blur",
        2 => "outline",
        3 => "drop_shadow",
        4 => "motion_blur",
        5 => "wave",
        6 => "ripple",
        7 => "alpha",
        8 => "displace",
        9 => "color",
        10 => "radial_blur",
        11 => "angular_blur",
        12 => "rays",
        13 => "layer",
        14 => "bloom",
        _ => return None,
    })
}

fn read_var_mask(r: &mut Reader) -> Result<u32> {
    let b0 = r.byte()?;
    if b0 & 0x80 != 0 {
        let t = r.take(3)?;
        Ok(u32::from_le_bytes([b0 & 0x7f, t[0], t[1], t[2]]))
    } else {
        Ok(u32::from(b0))
    }
}

fn read_f32(r: &mut Reader, msg: &'static str) -> Result<f32> {
    let f = f32::from_bits(r.id()?);
    if !f.is_finite() { return Err(msg); }
    Ok(f)
}

impl Appearance {
    fn read(r: &mut Reader, wide_verbs: bool) -> Result<Self> {
        let name = r.string()?;
        // 0xff,0x16 is the stock improper-name prefix in the hello AI area/toy.
        let name = name.strip_prefix(&[255, 22]).unwrap_or(name);
        let name = String::from_utf8_lossy(name).into_owned();
        r.string()?; // description
        let slot = r.id()?;
        let state = String::from_utf8_lossy(r.string()?).into_owned();
        r.string()?; // text-mode glyph
        let maptext = String::from_utf8_lossy(r.string()?).into_owned();
        let maptext_size = [r.word()?, r.word()?];
        let maptext_pos = [r.word()? as i16, r.word()? as i16];
        let dir = r.byte()?;
        let opaque = r.byte()? & 1 != 0;
        let fixed = r.take(3)?;
        let fixed12 = u16::from_le_bytes([fixed[1], fixed[2]]);
        let mut appearance_flags = u32::from(fixed12 >> 5);
        let explicit_dir = fixed12 & 2 != 0;
        let image_override = fixed12 & 4 != 0;
        let mouse = match fixed[0] & 0x30 {
            0x30 => 0,
            0x10 => 2,
            _ => 1,
        };
        let mut cursor_apps = [None; 3];
        for cursor_app in &mut cursor_apps {
            let cursor = r.byte()?;
            if cursor > 7 {
                return Err("unsupported appearance header flags");
            }
            if cursor == 2 {
                *cursor_app = Some(r.id()?);
            }
        }
        if r.take(4)? != [255, 255, 0, 0] {
            return Err("unsupported appearance header");
        }
        let verb_count = usize::from(r.word()?);
        let verb_width = if wide_verbs { 4 } else { 2 };
        let verbs = r.take(verb_count * verb_width)?.chunks_exact(verb_width).map(|bytes| {
            if wide_verbs {
                u32::from_le_bytes(bytes.try_into().unwrap())
            } else {
                u32::from(u16::from_le_bytes(bytes.try_into().unwrap()))
            }
        }).collect();
        let mut layers = [Vec::new(), Vec::new()];
        let mut edges = 0;
        for ids in &mut layers {
            let count = usize::from(r.word()?);
            edges += count;
            let bytes = r.take(count * 4)?;
            if edges <= MAX_LAYER_REFS {
                ids.extend(
                    bytes
                        .chunks_exact(4)
                        .map(|b| u32::from_le_bytes(b.try_into().unwrap())),
                );
            }
        }
        let layers_omitted = edges > MAX_LAYER_REFS;
        if layers_omitted {
            layers = Default::default();
        }
        let layer = read_f32(r, "unsupported appearance layer")?;
        let screen_loc = std::str::from_utf8(r.string()?)
            .map_err(|_| "invalid appearance screen_loc")?
            .to_owned();
        let ext = read_var_mask(r)?;
        if ext & !(2 | 4 | 8 | 0x10 | 0x20 | 0x40 | 0x100 | 0x200 | 0x400 | 0x800 | 0x1000 | 0x2000 | 0x4000) != 0 {
            return Err("unsupported extended appearance");
        }
        if ext & 2 != 0 {
            r.byte()?;
        } // area luminosity
        let invisibility = if ext & 4 != 0 { r.byte()? } else { 0 };
        let mut offset = [0; 4];
        if ext & 8 != 0 {
            for v in &mut offset {
                *v = r.word()? as i16;
            }
        }
        let glide = if ext & 0x10 != 0 { read_f32(r, "invalid appearance glide size")? } else { 0.0 };
        let transform = if ext & 0x20 != 0 {
            let mut t = [0.0f32; 6];
            for v in &mut t { *v = read_f32(r, "non-finite appearance transform")?; }
            Some(t)
        } else {
            None
        };
        let rgba = if ext & 0x40 != 0 {
            r.take(4)?.try_into().unwrap()
        } else {
            [255; 4]
        };
        let blend_mode = if ext & 0x100 != 0 { r.byte()? } else { 0 };
        let plane = if ext & 0x200 != 0 {
            r.word()? as i16
        } else {
            0
        };
        let matrix = if ext & 0x400 != 0 {
            let mut m = [0.0; 20];
            for value in &mut m {
                *value = read_f32(r, "non-finite appearance color matrix")?;
            }
            Some(Box::new(m))
        } else {
            None
        };
        let mut filters = Vec::new();
        if ext & 0x800 != 0 {
            let count = usize::from(r.byte()?);
            for _ in 0..count {
                let ftype = r.byte()?;
                let kind = filter_name_from_id(ftype).ok_or("unsupported filter type")?;
                let _ver = r.byte()?;
                let _name_id = r.id()?;
                let mask = read_var_mask(r)?;
                if mask & !0x7f7f != 0 {
                    return Err("unsupported filter field mask");
                }
                let size = if mask & 0x0001 != 0 { read_f32(r, "non-finite filter size")? } else { 0.0 };
                let frgba = if mask & 0x0002 != 0 { r.take(4)?.try_into().unwrap() } else { [255; 4] };
                let x = if mask & 0x0004 != 0 { read_f32(r, "non-finite filter x")? } else { 0.0 };
                let y = if mask & 0x0008 != 0 { read_f32(r, "non-finite filter y")? } else { 0.0 };
                let extra_f32 = if mask & 0x0010 != 0 { read_f32(r, "non-finite filter offset")? } else { 0.0 };
                let flags_or_space = if mask & 0x0020 != 0 { r.word()? } else { 0 };
                let density_or_repeat = if mask & 0x0040 != 0 { read_f32(r, "non-finite filter rate")? } else { 0.0 };
                let icon_slot = if mask & 0x0100 != 0 { Some(r.id()?) } else { None };
                let f_rs = if mask & 0x0200 != 0 {
                    String::from_utf8_lossy(r.string()?).into_owned()
                } else { String::new() };
                let f_cm = if mask & 0x0400 != 0 {
                    let mut m = [0.0f32; 20];
                    for v in &mut m { *v = read_f32(r, "non-finite filter color matrix")?; }
                    Some(Box::new(m))
                } else { None };
                let falloff_or_threshold = if mask & 0x0800 != 0 { read_f32(r, "non-finite filter threshold")? } else { 0.0 };
                let factor = if mask & 0x1000 != 0 { read_f32(r, "non-finite filter factor")? } else { 0.0 };
                let f_bm = if mask & 0x2000 != 0 { r.byte()? } else { 0 };
                let f_tr = if mask & 0x4000 != 0 {
                    if r.byte()? != 0 {
                        let mut t = [0.0f32; 6];
                        for v in &mut t { *v = read_f32(r, "non-finite filter transform")?; }
                        Some(t)
                    } else { None }
                } else { None };
                filters.push(DecodedFilter {
                    kind,
                    mask,
                    size,
                    x,
                    y,
                    extra_f32,
                    flags_or_space,
                    density_or_repeat,
                    icon_slot,
                    render_source: f_rs,
                    rgba: frgba,
                    color_matrix: f_cm,
                    falloff_or_threshold,
                    factor,
                    blend_mode: f_bm,
                    transform: f_tr,
                });
            }
        }
        let (render_source, render_target) = if ext & 0x1000 != 0 {
            let rs = std::str::from_utf8(r.string()?).map_err(|_| "invalid render_source")?.to_owned();
            let rt = std::str::from_utf8(r.string()?).map_err(|_| "invalid render_target")?.to_owned();
            (rs, rt)
        } else {
            (String::new(), String::new())
        };
        let vis_flags = if ext & 0x2000 != 0 { r.word()? } else { 0 };
        if ext & 0x4000 != 0 {
            appearance_flags |= r.id()? << 11;
        }
        r.end()?;
        Ok(Self {
            name,
            slot,
            state,
            maptext,
            maptext_size,
            maptext_pos,
            dir,
            opaque,
            mouse,
            invisibility,
            layer,
            verbs,
            screen_loc,
            plane,
            offset,
            glide,
            vis_flags,
            appearance_flags,
            image_override,
            explicit_dir,
            blend_mode,
            transform,
            rgba,
            matrix,
            filters,
            render_source,
            render_target,
            cursor_apps,
            layers,
            layers_omitted,
        })
    }

    fn visible_to(&self, see_invisible: u8) -> bool {
        self.invisibility <= see_invisible && self.invisibility < 101
    }

    #[allow(dead_code)]
    fn sprite(&self, path: Option<&str>) -> Value {
        self.sprite_resolved(path, &mut |_| None)
    }

    fn sprite_resolved<'a>(&self, path: Option<&str>, resolve_slot: &mut dyn FnMut(u32) -> Option<&'a str>) -> Value {
        let mut sprite = json!({"s":self.state,"l":self.layer});
        if let Some(path) = path {
            sprite["i"] = path.into();
        }
        if self.plane != 0 {
            sprite["p"] = self.plane.into();
        }
        if self.appearance_flags != 0 {
            sprite["f"] = self.appearance_flags.into();
        }
        if self.blend_mode != 0 {
            sprite["b"] = self.blend_mode.into();
        }
        if let Some(tr) = self.transform {
            sprite["tr"] = json!(tr.to_vec());
        }
        if !self.render_source.is_empty() {
            sprite["rs"] = self.render_source.as_str().into();
        }
        if !self.render_target.is_empty() {
            sprite["rt"] = self.render_target.as_str().into();
        }
        if !self.maptext.is_empty() {
            sprite["mt"] = self.maptext.as_str().into();
            sprite["mw"] = self.maptext_size[0].into();
            sprite["mh"] = self.maptext_size[1].into();
            if self.maptext_pos[0] != 0 { sprite["mx"] = self.maptext_pos[0].into(); }
            if self.maptext_pos[1] != 0 { sprite["my"] = self.maptext_pos[1].into(); }
        }
        for (field, offset) in ["x", "y", "w", "z"].into_iter().zip(self.offset) {
            if offset != 0 {
                sprite[field] = offset.into();
            }
        }
        // DD retains the prior packed RGBA after setting a matrix. The stock
        // client uses the matrix alone, including its alpha row/column.
        if let Some(m) = &self.matrix {
            sprite["c"] = json!(m);
        } else {
            let [r, g, b, a] = self.rgba;
            if [r, g, b] != [255; 3] {
                sprite["c"] = format!("#{r:02x}{g:02x}{b:02x}").into();
            }
            if a != 255 {
                sprite["a"] = a.into();
            }
        }
        if !self.filters.is_empty() {
            let list: Vec<Value> = self.filters.iter().map(|f| {
                let mut m = serde_json::Map::new();
                m.insert("type".into(), json!(f.kind));
                if f.mask & 0x0001 != 0 { m.insert("size".into(), json!(f.size)); }
                if f.mask & 0x0002 != 0 {
                    let [r, g, b, a] = f.rgba;
                    if f.kind == "bloom" {
                        m.insert("threshold".into(), json!(format!("#{r:02x}{g:02x}{b:02x}")));
                        m.insert("alpha".into(), json!(a));
                    } else if a == 255 {
                        m.insert("color".into(), json!(format!("#{r:02x}{g:02x}{b:02x}")));
                    } else {
                        m.insert("color".into(), json!(format!("#{r:02x}{g:02x}{b:02x}{a:02x}")));
                    }
                }
                if f.mask & 0x0004 != 0 { m.insert("x".into(), json!(f.x)); }
                if f.mask & 0x0008 != 0 { m.insert("y".into(), json!(f.y)); }
                if f.mask & 0x0010 != 0 {
                    let key = if f.kind == "ripple" { "radius" } else { "offset" };
                    m.insert(key.into(), json!(f.extra_f32));
                }
                if f.mask & 0x0020 != 0 {
                    let key = if f.kind == "color" { "space" } else { "flags" };
                    m.insert(key.into(), json!(f.flags_or_space));
                }
                if f.mask & 0x0040 != 0 {
                    let key = if f.kind == "ripple" { "repeat" } else { "density" };
                    m.insert(key.into(), json!(f.density_or_repeat));
                }
                if f.mask & 0x0100 != 0 && f.render_source.is_empty() {
                    if let Some(slot) = f.icon_slot.filter(|&s| s != 0xffff && s != u32::MAX) {
                        if let Some(p) = resolve_slot(slot) {
                            m.insert("icon".into(), json!(p));
                        }
                    }
                }
                if f.mask & 0x0200 != 0 && !f.render_source.is_empty() {
                    m.insert("render_source".into(), json!(f.render_source));
                }
                if f.mask & 0x0400 != 0 {
                    if let Some(cm) = &f.color_matrix {
                        m.insert("color".into(), json!(cm));
                    }
                }
                if f.mask & 0x0800 != 0 {
                    let key = if f.kind == "ripple" { "falloff" } else { "threshold" };
                    m.insert(key.into(), json!(f.falloff_or_threshold));
                }
                if f.mask & 0x1000 != 0 { m.insert("factor".into(), json!(f.factor)); }
                if f.mask & 0x2000 != 0 { m.insert("blend_mode".into(), json!(f.blend_mode)); }
                if f.mask & 0x4000 != 0 {
                    if let Some(tr) = f.transform {
                        m.insert("transform".into(), json!(tr.to_vec()));
                    }
                }
                Value::Object(m)
            }).collect();
            sprite["filters"] = Value::Array(list);
        }
        sprite
    }
}

// Per-snapshot accounting is shared by all visible tiles and movables. Count
// each attempted edge (also missing and cyclic ones), not just unique IDs.
struct LayerView<'p, F> {
    palette: &'p HashMap<u32, Appearance>,
    icon: F,
    watched: HashSet<u32>,
    omissions: BTreeSet<&'static str>,
    remaining: usize,
    bytes: usize,
    see_invisible: u8,
    /// Per-publish memo for leaf appearances (`layers` empty) keyed by `(app_id, dir)`,
    /// avoiding hundreds of duplicate `sprite_resolved` JSON map builds for repeated turfs/items.
    leaf_cache: HashMap<(u32, u8), Value>,
}

impl<'i, F: FnMut(u32) -> Option<&'i str>> LayerView<'_, F> {
    fn render(&mut self, id: u32, a: &Appearance, dir: u8) -> Value {
        let has_layers = a.layers.iter().any(|v| !v.is_empty());
        if !has_layers {
            if let Some(cached) = self.leaf_cache.get(&(id, dir)) {
                return cached.clone();
            }
        }
        let path = (self.icon)(a.slot);
        let mut sprite = a.sprite_resolved(path, &mut |s| (self.icon)(s));
        sprite["d"] = dir.into();
        sprite["m"] = a.mouse.into();
        if has_layers {
            let mut ancestors = vec![id];
            let mut remaining = MAX_LAYERS_PER_ATOM;
            self.children(a, a.slot, &mut sprite, &mut ancestors, &mut remaining);
        } else {
            self.leaf_cache.insert((id, dir), sprite.clone());
        }
        sprite
    }

    fn children(
        &mut self,
        a: &Appearance,
        parent_slot: u32,
        sprite: &mut Value,
        ancestors: &mut Vec<u32>,
        remaining: &mut usize,
    ) {
        for (field, ids) in ["o", "u"].into_iter().zip(&a.layers) {
            let mut list = Vec::new();
            for id in ids {
                if *remaining == 0 || self.remaining == 0 || self.bytes == 0 {
                    self.omissions.insert("equipment expansion limit");
                    break;
                }
                *remaining -= 1;
                self.remaining -= 1;
                self.watched.insert(*id);
                if ancestors.contains(id) || ancestors.len() > MAX_LAYER_DEPTH {
                    self.omissions.insert("cyclic or deeply nested equipment");
                    continue;
                }
                let Some(child) = self.palette.get(id) else {
                    self.omissions.insert("unresolved equipment appearance");
                    continue;
                };
                if !child.visible_to(self.see_invisible) {
                    continue;
                }
                // A text overlay uses its immediate parent's icon. An explicit
                // resource slot stays explicit even if the DMI is unavailable.
                let slot = if child.slot == 0xffff {
                    parent_slot
                } else {
                    child.slot
                };
                let path = (self.icon)(slot);
                // Include JSON string escaping, numerical fields and a matrix.
                let cost = 768 + 6 * (child.state.len() + path.map_or(0, str::len));
                if self.bytes < cost {
                    self.bytes = 0;
                    self.omissions.insert("equipment expansion limit");
                    break;
                }
                self.bytes -= cost;
                let mut node = child.sprite_resolved(path, &mut |s| (self.icon)(s));
                // An absent browser plane inherits. Native zero is absolute.
                if child.plane == 0 {
                    node["p"] = 0.into();
                }
                if child.explicit_dir {
                    node["d"] = child.dir.into();
                }
                ancestors.push(*id);
                self.children(child, slot, &mut node, ancestors, remaining);
                ancestors.pop();
                list.push(node);
            }
            if !list.is_empty() {
                sprite[field] = Value::Array(list);
            }
        }
    }
}

#[derive(Default)]
struct Entity {
    serial: u16,
    pos: Option<[u16; 3]>,
    /// Section 2 tile-pile linked-list `next` pointer (`0xffff` = top of pile;
    /// otherwise wire ID of the entity directly above this one on the same tile).
    loc: Option<u32>,
    app: Option<u32>,
    dir: Option<u8>,
    pixel: Option<[i16; 4]>,
    step: [i16; 2],
    visual: Vec<visual::Member>,
    particles: Option<Box<particles::Particles>>,
}

impl Entity {
    fn on_map_pos(&self, z: u16, world: [u16; 2]) -> Option<[u16; 2]> {
        let [x, y, ez] = self.pos?;
        if ez != z || x == u16::MAX || y == u16::MAX || ez == u16::MAX
            || x >= world[0] || y >= world[1]
        {
            return None;
        }
        Some([x, y])
    }
    fn append_particles<'a>(&self, sprite: &mut Value, resolve_slot: &mut impl FnMut(u32) -> Option<&'a str>) {
        if let Some(particles) = &self.particles {
            sprite["particles"] = particles.json(resolve_slot);
        }
    }

    fn place_sprite(&self, app: &Appearance, sprite: &mut Value) {
        let pixel = self.pixel.unwrap_or(app.offset);
        let step = [self.step[0], self.step[1], 0, 0];
        for ((field, pixel), step) in ["x", "y", "w", "z"].into_iter().zip(pixel).zip(step) {
            let offset = i32::from(pixel) + i32::from(step);
            if offset != 0 || sprite.get(field).is_some() {
                sprite[field] = offset.into();
            }
        }
    }
}

#[derive(Debug)]
enum Field {
    Remove,
    Position([u16; 3]),
    Location(u32),
    Direction(u8),
    Appearance(u32),
    Pixel([i16; 4]),
    Step([i16; 2]),
    Visual(Vec<visual::Member>),
    Particles(Option<Box<particles::Particles>>),
}

struct Update {
    camera: Option<[u16; 2]>,
    camera_pixel_xy: Option<[i16; 2]>,
    camera_pixel_xywz: Option<[i16; 4]>,
    sight: Option<u32>,
    see_invisible: Option<u8>,
    fields: Vec<(u32, u16, Field)>,
    partial: bool,
}

impl Update {
    fn read(r: &mut Reader, mob: bool) -> Result<Self> {
        let flags = r.byte()?;
        let mut camera = None;
        let mut camera_pixel_xy = None;
        let mut camera_pixel_xywz = None;
        let mut sight = None;
        let mut see_invisible = None;
        if mob {
            if flags & 2 != 0 {
                r.take(4)?;
            }
            if flags & 4 != 0 {
                r.take(4)?;
            }
            if flags & 6 != 0 {
                if r.byte()? == 0 {
                    r.take(5)?;
                }
                r.take(17)?;
                camera = Some([r.word()?, r.word()?]);
            }
            if flags & 8 != 0 {
                r.take(2)?;
            }
            if flags & 16 != 0 {
                r.take(2)?;
            }
            if flags & 32 != 0 {
                sight = Some(u32::from(r.byte()?));
            }
            if flags & 64 != 0 {
                let n = match r.byte()? {
                    0 => 0,
                    1 | 4 => 8,
                    2 | 3 => 10,
                    _ => return Err("unsupported camera reference"),
                };
                r.take(n)?;
            }
            if flags & 128 != 0 {
                let extra = r.byte()?;
                if extra & 128 != 0 {
                    return Err("unsupported camera extension");
                }
                for (bit, n) in [1, 1, 4, 8, 4, 8, 8].into_iter().enumerate() {
                    if extra & (1 << bit) != 0 {
                        match bit {
                            1 => see_invisible = Some(r.byte()?),
                            2 => sight = Some(r.id()?),
                            4 => camera_pixel_xy = Some([r.word()? as i16, r.word()? as i16]),
                            5 => {
                                camera_pixel_xywz = Some([
                                    r.word()? as i16,
                                    r.word()? as i16,
                                    r.word()? as i16,
                                    r.word()? as i16,
                                ]);
                            }
                            _ => { r.take(n)?; }
                        }
                    }
                }
            }
        } else {
            if flags & !7 != 0 {
                return Err("unsupported object header");
            }
            if flags & 2 != 0 {
                r.take(2)?;
            }
            if flags & 4 != 0 {
                r.take(2)?;
            }
        }

        let mut fields = Vec::new();
        let mut partial = false;
        for section in 0..10 {
            if section >= 5 && r.0.is_empty() {
                break;
            }
            for _ in 0..r.byte()? {
                let id = r.id()?;
                let serial = r.word()?;
                let field = match section {
                    0 => Field::Remove,
                    1 => Field::Position([r.word()?, r.word()?, r.word()?]),
                    2 => Field::Location(r.id()?),
                    3 => Field::Direction(r.byte()?),
                    4 => Field::Appearance(r.id()?),
                    5 => Field::Pixel([r.word()? as i16, r.word()? as i16, r.word()? as i16, r.word()? as i16]),
                    7 => {
                        let step = [r.word()? as i16, r.word()? as i16];
                        r.take(4)?;
                        Field::Step(step)
                    }
                    6 => {
                        // All-zero default offsets occur on initial stock positions.
                        if r.take(8)?.iter().all(|&b| b == 0) {
                            continue;
                        }
                        partial = true;
                        continue;
                    }
                    8 => Field::Visual(visual::members(r)?),
                    _ => match particles::Particles::read(r)? {
                        Some(field) => field,
                        None => continue,
                    },
                };
                fields.push((id, serial, field));
            }
        }
        if matches!(r.0, [0] | [1]) {
            r.byte()?;
        }
        r.end()?;
        Ok(Self {
            camera,
            camera_pixel_xy,
            camera_pixel_xywz,
            sight,
            see_invisible,
            fields,
            partial,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LosKey {
    center: [u16; 2],
    z: u16,
    world: [u16; 2],
    radius: [u16; 2],
    blind: bool,
    see_thru: bool,
    opacity_gen: u64,
}

struct LosCache {
    key: LosKey,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    visible: Vec<bool>,
}

impl LosCache {
    #[inline]
    fn is_visible(&self, x: u16, y: u16) -> bool {
        let Some(dx) = x.checked_sub(self.x0).map(usize::from) else {
            return false;
        };
        let Some(dy) = y.checked_sub(self.y0).map(usize::from) else {
            return false;
        };
        dx < self.width && dy < self.height && self.visible[dy * self.width + dx]
    }
}

#[derive(Default)]
pub(super) struct MapView {
    start: Option<Instant>,
    wide_verbs: bool,
    client_appearance: Option<u32>,
    icon_size: [u16; 2],
    geometry: Option<Geometry>,
    grid: Option<Grid>,
    area_apps: HashMap<u32, u32>,
    turf_visual: BTreeMap<[u16; 3], Vec<visual::Member>>,
    animations: BTreeMap<(u8, u32), animation::Animation>,
    camera: Option<[u16; 2]>,
    camera_pixel: [i16; 4],
    controlled_mob: Option<u32>,
    sight: u32,
    see_invisible: u8,
    tick_ms: Option<u32>,
    apps: HashMap<u32, Appearance>,
    watched_layers: HashSet<u32>,
    dirty_apps: HashSet<u32>,
    reported_layers: BTreeSet<&'static str>,
    entities: BTreeMap<(u8, u32), Entity>,
    screen: screen::Membership,
    // A granted handle can temporarily lack a supported binding.
    images: BTreeMap<u32, Option<images::TurfImage>>,
    opacity_gen: u64,
    los_cache: Option<LosCache>,
    los_solid_scratch: Vec<bool>,
    last: Option<Snapshot>,
    dirty: bool,
}

#[derive(PartialEq)]
struct Snapshot {
    camera: [u16; 2],
    eye_pixel: [i32; 2],
    mob_id: Option<u64>,
    radius: [u16; 2],
    tick_ms: Option<u32>,
    rows: HashMap<u64, Value>,
    row_order: Vec<u64>,
    screen: HashMap<u64, Value>,
    screen_order: Vec<u64>,
    targets: HashMap<u64, (u8, u32, u16, u16)>,
    visual_picks: visual::Picks,
}

// Namespace + serial (or z) + ref, exactly representable as a JS Number.
fn browser_id(kind: u8, serial: u16, reference: u32) -> u64 {
    (u64::from(kind) << 48) | (u64::from(serial) << 32) | u64::from(reference)
}

impl MapView {
    pub(super) fn with_wide_verbs(wide_verbs: bool) -> Self {
        Self { wide_verbs, start: Some(Instant::now()), ..Self::default() }
    }

    pub(super) fn time_ds(&self) -> f32 {
        self.start.map_or(0.0, |start| start.elapsed().as_secs_f32() * 10.0)
    }

    pub(super) fn is_client_verb(&self, id: u32) -> bool {
        self.client_appearance
            .and_then(|appearance| self.apps.get(&appearance))
            .is_some_and(|appearance| appearance.verbs.contains(&id))
    }

    pub(super) fn resources_changed(&mut self) {
        self.dirty = true;
    }

    /// True if any appearance currently known to this view references `slot`
    /// directly or inside a filter. Used to avoid redundant `publish_map` calls
    /// when stock BYOND announces another player's unrelated late `0x000e` icon.
    pub(super) fn uses_slot(&self, slot: u32) -> bool {
        self.apps.values().any(|app| {
            app.slot == slot
                || app
                    .filters
                    .iter()
                    .any(|f| f.icon_slot == Some(slot))
        })
    }

    pub(super) fn icon_size(&self) -> [u16; 2] {
        [
            if self.icon_size[0] == 0 { 32 } else { self.icon_size[0] },
            if self.icon_size[1] == 0 { 32 } else { self.icon_size[1] },
        ]
    }

    #[allow(dead_code)]
    pub(super) fn set_icon_size(&mut self, width: u16, height: u16) {
        let next = [width.clamp(1, 256), height.clamp(1, 256)];
        if self.icon_size() != next {
            self.icon_size = next;
            self.dirty = true;
        }
    }

    fn bump_opacity(&mut self) {
        self.opacity_gen = self.opacity_gen.wrapping_add(1);
    }

    fn is_entity_opaque(&self, app: Option<u32>) -> bool {
        app.and_then(|id| self.apps.get(&id))
            .is_some_and(|a| a.opaque)
    }

    fn eye_pixel(&self) -> [i32; 2] {
        [
            i32::from(self.camera_pixel[0]) + i32::from(self.camera_pixel[2]),
            i32::from(self.camera_pixel[1]) + i32::from(self.camera_pixel[3]),
        ]
    }

    fn uses_any_app(&self, ids: &HashSet<u32>) -> bool {
        ids.iter().any(|id| self.watched_layers.contains(id))
            || self
                .grid
                .as_ref()
                .is_some_and(|g| g.cells.iter().any(|id| ids.contains(id)))
            || self
                .entities
                .values()
                .any(|e| e.app.is_some_and(|id| ids.contains(&id)))
            || self.screen.uses_any(ids)
            || self
                .images
                .values()
                .flatten()
                .any(|img| ids.contains(&img.appearance()))
            || self.area_apps.values().any(|id| ids.contains(id))
            || self.animations.values().any(|anim| anim.uses_any(ids))
    }

    fn sweep_apps(&mut self) {
        let mut live = HashSet::new();
        let mut stack = Vec::new();
        if let Some(id) = self.client_appearance {
            stack.push(id);
        }
        if let Some(grid) = &self.grid {
            stack.extend(grid.cells.iter().copied());
            for area_id in grid.areas.iter().flatten() {
                if let Some(&app_id) = self.area_apps.get(area_id) {
                    stack.push(app_id);
                }
            }
        }
        for e in self.entities.values() {
            if let Some(id) = e.app {
                stack.push(id);
            }
        }
        stack.extend(self.screen.appearances());
        for img in self.images.values().flatten() {
            stack.push(img.appearance());
        }
        for anim in self.animations.values() {
            stack.extend(anim.appearances());
        }
        while let Some(aid) = stack.pop() {
            if !live.insert(aid) {
                continue;
            }
            if let Some(app) = self.apps.get(&aid) {
                for layer_ids in &app.layers {
                    for &child in layer_ids {
                        if !live.contains(&child) {
                            stack.push(child);
                        }
                    }
                }
                for cursor_app in app.cursor_apps.into_iter().flatten() {
                    if !live.contains(&cursor_app) {
                        stack.push(cursor_app);
                    }
                }
            }
        }
        self.apps.retain(|aid, _| live.contains(aid));
        self.dirty_apps.retain(|aid| live.contains(aid));
    }

    fn prune_offmap_entities(&mut self) {
        let mut keep: HashSet<(u8, u32)> = HashSet::new();
        let mut stack: Vec<(u8, u32)> = Vec::new();
        if let (Some(geo), Some(grid)) = (self.geometry, self.grid.as_ref()) {
            let z = grid.origin[2];
            for (&key, e) in &self.entities {
                if let Some([x, y]) = e.on_map_pos(z, geo.world) {
                    if grid.at(x, y).is_some() {
                        stack.push(key);
                    }
                }
            }
        }
        if let Some(mob) = self.controlled_mob {
            stack.push((2, mob));
        }
        stack.extend(self.screen.entities());
        for img in self.images.values().flatten() {
            if let Some(host) = img.host_entity() {
                stack.push(host);
            }
            for member in img.visual() {
                if let visual::Member::Entity(k, id) = *member {
                    stack.push((k, id));
                }
            }
        }
        for members in self.turf_visual.values() {
            for member in members {
                if let visual::Member::Entity(k, id) = *member {
                    stack.push((k, id));
                }
            }
        }
        while let Some(key) = stack.pop() {
            if !keep.insert(key) {
                continue;
            }
            if let Some(e) = self.entities.get(&key) {
                for member in &e.visual {
                    if let visual::Member::Entity(k, id) = *member {
                        if !keep.contains(&(k, id)) {
                            stack.push((k, id));
                        }
                    }
                }
            }
        }
        let before = self.entities.len();
        self.entities.retain(|key, _| keep.contains(key));
        self.animations.retain(|&(anim_kind, id), _| {
            match anim_kind {
                2 => keep.contains(&(1, id)),
                3 => keep.contains(&(2, id)),
                _ => true,
            }
        });
        if self.entities.len() != before {
            self.bump_opacity();
        }
    }

    pub(super) fn set_controlled_mob(&mut self, reference: u32) {
        if self.controlled_mob != Some(reference) {
            self.controlled_mob = Some(reference);
            self.dirty = true;
        }
    }

    pub(super) fn set_tick_ms(&mut self, value: u32) {
        if value > 0 && self.tick_ms != Some(value) {
            self.tick_ms = Some(value);
            self.dirty = true;
        }
    }

    pub(super) fn pick(&self, browser_id: u64) -> Option<Target> {
        let &(kind, reference, x, y) = self.last.as_ref()?.targets.get(&browser_id)?;
        Some(Target {
            kind,
            reference,
            x,
            y,
        })
    }

    pub(super) fn entity_browser_id(&self, wire_atom_kind: u8, reference: u32) -> Option<u64> {
        let actor = match wire_atom_kind {
            0 => 2,
            2 => 1,
            _ => return None,
        };
        let e = self.entities.get(&(actor, reference))?;
        Some(browser_id(actor, e.serial, reference))
    }

    pub(super) fn stat_turf_reference(&self, reference: u32) -> Option<u32> {
        let [width, height] = self.geometry?.world.map(u32::from);
        if width == 0 || height == 0 || reference / (width * height) != u32::from(self.grid.as_ref()?.origin[2]) {
            return None;
        }
        Some((reference % width) | (((reference / width) % height) << 16))
    }

    pub(super) fn screen_flick_id(&self, id: u64) -> Option<u64> {
        let screen_id = id + (3 << 48);
        self.last.as_ref()?.screen.contains_key(&screen_id).then_some(screen_id)
    }

    pub(super) fn app_name(&self, app_id: u32) -> Option<String> {
        let app = self.apps.get(&app_id)?;
        (app.visible_to(self.see_invisible) && !app.name.is_empty()).then(|| app.name.clone())
    }

    pub(super) fn apply(&mut self, kind: u16, body: &[u8]) -> Result<()> {
        let mut r = Reader(body);
        match kind {
            62 => {
                self.dirty = true;
                let geo = Geometry::read(&mut r);
                if self.geometry != geo.as_ref().ok().copied() {
                    self.grid = None;
                    self.geometry = geo.as_ref().ok().copied();
                    self.bump_opacity();
                }
                geo?;
            }
            97 | 20 => {
                self.dirty = true;
                self.bump_opacity();
                let previous = self.grid.take();
                let base = if kind == 20 {
                    Some(
                        previous
                            .as_ref()
                            .ok_or("scroll arrived without a full grid")?,
                    )
                } else {
                    None
                };
                let grid = Grid::read(&mut r, self.geometry.ok_or("missing map geometry")?, base)?;
                if previous.is_some_and(|g| g.origin[2] != grid.origin[2]) {
                    self.camera = None;
                }
                self.turf_visual.retain(|&[x, y, z], _| z == grid.origin[2] && grid.at(x, y).is_some());
                self.grid = Some(grid);
            }
            241 => {
                self.dirty = true;
                let geo = self.geometry.ok_or("missing map geometry")?;
                let apps_ref = &self.apps;
                let grid = self
                    .grid
                    .as_mut()
                    .ok_or("turf patch arrived without a grid")?;
                match grid.patch(&mut r, geo, |id| {
                    apps_ref.get(&id).is_none_or(|a| a.opaque)
                }) {
                    Ok((apps, opacity_changed)) => {
                        if opacity_changed {
                            self.bump_opacity();
                        }
                        self.update_areas(apps)?;
                    }
                    Err(e) => {
                        self.grid = None;
                        self.bump_opacity();
                        return Err(e);
                    }
                }
            }
            32 => {
                let grid = self.grid.as_mut().ok_or("area map arrived without a turf grid")?;
                let apps = grid.read_areas(&mut r)?;
                self.update_areas(apps)?;
            }
            38 => {
                let id = r.id()?;
                if self.apps.len() >= MAX_APPS && !self.apps.contains_key(&id) {
                    self.sweep_apps();
                    if self.apps.len() >= MAX_APPS {
                        return Err("appearance cache limit reached");
                    }
                }
                let app = match Appearance::read(&mut r, self.wide_verbs) {
                    Ok(app) => app,
                    Err(error) => {
                        if error == SHORT && self.apps.remove(&id).is_some() {
                            self.dirty = true;
                            self.bump_opacity();
                        }
                        return Err(error);
                    }
                };
                let prev_opaque = self.apps.get(&id).map(|old| old.opaque);
                if prev_opaque != Some(app.opaque) {
                    self.bump_opacity();
                }
                if !self.dirty {
                    if prev_opaque.is_some() || self.watched_layers.contains(&id) {
                        self.dirty = true;
                    } else {
                        self.dirty_apps.insert(id);
                    }
                }
                let omitted = app.layers_omitted;
                self.apps.insert(id, app);
                if omitted {
                    return Err("equipment list exceeds appearance limit");
                }
            }
            118 => {
                self.dirty = true;
                self.screen.apply(body)?;
            }
            56 => {
                let appearance = r.id()?;
                if r.take(8)? != [0; 8] {
                    self.client_appearance = None;
                    return Err("unsupported client appearance binding");
                }
                r.end()?;
                self.client_appearance = Some(appearance);
            }
            216 => self.apply_visual_contents(&mut r)?,
            51..=53 => self.apply_image(kind, &mut r)?,
            7 | 8 => {
                let actor = if kind == 7 { 2 } else { 1 };
                let update = match Update::read(&mut r, kind == 7) {
                    Ok(u) => u,
                    Err(e) if e != SHORT => return Err(e),
                    Err(e) => {
                        self.dirty = true;
                        self.bump_opacity();
                        self.entities.retain(|&(k, _), _| k != actor);
                        self.animations.retain(|&(kind, _), _| kind != actor + 1);
                        if kind == 7 {
                            self.camera = None;
                            self.camera_pixel = [0; 4];
                            self.sight = 0;
                            self.see_invisible = 0;
                        }
                        return Err(e);
                    }
                };
                self.dirty |= !update.fields.is_empty();
                if let Some(camera) = update.camera {
                    self.dirty |= self.camera != Some(camera);
                    self.camera = Some(camera);
                }
                if let Some(xywz) = update.camera_pixel_xywz {
                    self.dirty |= self.camera_pixel != xywz;
                    self.camera_pixel = xywz;
                } else if let Some([x, y]) = update.camera_pixel_xy {
                    let next = [x, y, self.camera_pixel[2], self.camera_pixel[3]];
                    self.dirty |= self.camera_pixel != next;
                    self.camera_pixel = next;
                }
                if let Some(sight) = update.sight {
                    self.dirty |= self.sight != sight;
                    self.sight = sight;
                }
                if let Some(see_invisible) = update.see_invisible {
                    self.dirty |= self.see_invisible != see_invisible;
                    self.see_invisible = see_invisible;
                }
                // Snapshot pre-frame opaque positions per touched key so multi-section
                // spawns (Section 1 pos -> Section 4 non-opaque app) do not spuriously
                // invalidate `los_cache`.
                let mut touched_opacity: dmrun_core::fast::HashMap<(u8, u32), Option<[u16; 3]>> =
                    Default::default();
                for (id, serial, field) in update.fields {
                    let key = (actor, id);
                    if matches!(field, Field::Remove) {
                        if self.entities.get(&key).is_some_and(|e| e.serial == serial) {
                            touched_opacity.entry(key).or_insert_with(|| {
                                self.entities.get(&key).and_then(|e| {
                                    e.pos.filter(|_| self.is_entity_opaque(e.app))
                                })
                            });
                            self.entities.remove(&key);
                            self.animations.remove(&(actor + 1, id));
                        }
                        continue;
                    }
                    if self.entities.len() >= MAX_ENTITIES && !self.entities.contains_key(&key) {
                        self.prune_offmap_entities();
                        if self.entities.len() >= MAX_ENTITIES {
                            self.entities.clear();
                            self.animations.retain(|&(k, _), _| k != 2 && k != 3);
                            self.bump_opacity();
                            return Err("visible entity cache limit reached");
                        }
                    }
                    if matches!(field, Field::Position(_) | Field::Appearance(_))
                        || self.entities.get(&key).is_some_and(|e| e.serial != serial)
                    {
                        touched_opacity.entry(key).or_insert_with(|| {
                            self.entities.get(&key).and_then(|e| {
                                e.pos.filter(|_| self.is_entity_opaque(e.app))
                            })
                        });
                    }
                    let e = self.entities.entry(key).or_default();
                    if e.serial != serial {
                        *e = Entity {
                            serial,
                            ..Default::default()
                        };
                    }
                    match field {
                        Field::Remove => unreachable!(),
                        Field::Position(p) => e.pos = Some(p),
                        Field::Location(l) => e.loc = Some(l),
                        Field::Direction(d) => e.dir = Some(d),
                        Field::Appearance(a) => e.app = Some(a),
                        Field::Pixel(pixel) => e.pixel = Some(pixel),
                        Field::Step(step) => e.step = step,
                        Field::Visual(visual) => e.visual = visual,
                        Field::Particles(particles) => e.particles = particles,
                    }
                }
                let opacity_dirty = touched_opacity.into_iter().any(|(key, before)| {
                    let after = self.entities.get(&key).and_then(|e| {
                        e.pos.filter(|_| self.is_entity_opaque(e.app))
                    });
                    before != after
                });
                if opacity_dirty {
                    self.bump_opacity();
                }
                if update.partial {
                    return Err("extended entity fields omitted");
                }
            }
            9 => {
                let id = r.id()?;
                let app = r.id()?;
                if r.take(1)? != [0] {
                    return Err("unsupported mob binding");
                }
                r.end()?;
                let new_opaque = self.is_entity_opaque(Some(app));
                let mut opacity_dirty = false;
                if let Some((old_app, has_pos)) = self.entities.get(&(2, id)).map(|e| (e.app, e.pos.is_some())) {
                    if has_pos && self.is_entity_opaque(old_app) != new_opaque {
                        opacity_dirty = true;
                    }
                }
                if let Some(e) = self.entities.get_mut(&(2, id)) {
                    self.dirty |= e.app != Some(app);
                    e.app = Some(app);
                }
                if opacity_dirty {
                    self.bump_opacity();
                }
            }
            199 => {
                // Pre-flick / appearance hint: `[kind u8][id u32][dir u16][app_id u32]`.
                let _ = r.take(11)?;
                r.end()?;
            }
            200 => {
                // MapLayout: `[icon_w u16][icon_h u16][format u16]`.
                let width = r.word()?;
                let height = r.word()?;
                let _format = r.word()?;
                r.end()?;
                self.set_icon_size(width, height);
            }
            240 => self.apply_animation(body)?,
            10 | 18 | 36 | 50 | 66 => {
                // Harmless unimplemented native view opcodes routed by is_view_frame.
            }
            _ => return Err("unsupported native map frame"),
        }
        Ok(())
    }

    fn update_areas(&mut self, apps: Vec<(u32, u32)>) -> Result<()> {
        if self.area_apps.len() + apps.len() > MAX_AREA_APPS {
            let mut live_areas = HashSet::new();
            if let Some(grid) = &self.grid {
                live_areas.extend(grid.areas.iter().flatten().copied());
            }
            self.area_apps.retain(|id, _| live_areas.contains(id));
            let incoming_new = apps
                .iter()
                .filter(|(id, _)| !self.area_apps.contains_key(id))
                .count();
            if self.area_apps.len() + incoming_new > MAX_AREA_APPS {
                return Err("area appearance cache limit reached");
            }
        }
        self.area_apps.extend(apps);
        self.dirty = true;
        Ok(())
    }

    fn ensure_los(&mut self) -> Option<()> {
        let geo = self.geometry?;
        if geo.world.contains(&0) {
            return None;
        }
        let center = self.camera?;
        let grid = self.grid.as_ref()?;
        if grid.at(center[0], center[1]).is_none() {
            return None;
        }
        let [cx, cy] = center;
        let [rx, ry] = geo.radius;
        let z = grid.origin[2];
        let blind = self.sight & BLIND != 0;
        let see_thru = self.sight & SEE_THRU != 0;
        let key = LosKey {
            center,
            z,
            world: geo.world,
            radius: geo.radius,
            blind,
            see_thru,
            opacity_gen: self.opacity_gen,
        };
        if self.los_cache.as_ref().is_some_and(|c| c.key == key) {
            return Some(());
        }
        let x0 = cx.saturating_sub(rx);
        let x1 = cx.saturating_add(rx).min(geo.world[0] - 1);
        let y0 = cy.saturating_sub(ry);
        let y1 = cy.saturating_add(ry).min(geo.world[1] - 1);
        let width = usize::from(x1 - x0) + 1;
        let height = usize::from(y1 - y0) + 1;
        let len = width * height;
        let mut visible = self.los_cache.take().map(|c| c.visible).unwrap_or_default();
        visible.clear();
        visible.resize(len, false);
        if !blind {
            if see_thru {
                visible.fill(true);
            } else {
                self.los_solid_scratch.clear();
                self.los_solid_scratch.resize(len, false);
                let solid = &mut self.los_solid_scratch;
                for dy in 0..height {
                    let y = y0 + dy as u16;
                    let row_off = dy * width;
                    for dx in 0..width {
                        let x = x0 + dx as u16;
                        solid[row_off + dx] = grid
                            .at(x, y)
                            .and_then(|id| self.apps.get(&id))
                            .is_none_or(|a| a.opaque);
                    }
                }
                for e in self.entities.values() {
                    if let Some([x, y]) = e.on_map_pos(z, geo.world) {
                        if x >= x0 && x <= x1 && y >= y0 && y <= y1
                            && e.app.and_then(|id| self.apps.get(&id)).is_some_and(|a| a.opaque)
                        {
                            solid[usize::from(y - y0) * width + usize::from(x - x0)] = true;
                        }
                    }
                }
                let is_solid = |x: u16, y: u16| -> bool {
                    solid[usize::from(y - y0) * width + usize::from(x - x0)]
                };
                for dy in 0..height {
                    let y = y0 + dy as u16;
                    let row_off = dy * width;
                    for dx in 0..width {
                        let x = x0 + dx as u16;
                        if clear_ray(center, [x, y], is_solid) {
                            visible[row_off + dx] = true;
                        }
                    }
                }
            }
        }
        self.los_cache = Some(LosCache {
            key,
            x0,
            y0,
            width,
            height,
            visible,
        });
        Some(())
    }

    fn snapshot<'a>(
        &self,
        los: &LosCache,
        layers: &mut LayerView<'_, impl FnMut(u32) -> Option<&'a str>>,
    ) -> Option<(Snapshot, usize)> {
        let geo = self.geometry?;
        if geo.world.contains(&0) {
            return None;
        }
        let center = self.camera?;
        let grid = self.grid.as_ref()?;
        if grid.at(center[0], center[1]).is_none() {
            return None;
        }
        let [cx, cy] = center;
        let [rx, ry] = geo.radius;
        let z = grid.origin[2];
        let mut snap = Snapshot::empty(center, self.eye_pixel(), geo.radius);
        if let Some(prev) = self.last.as_ref() {
            snap.rows.reserve(prev.rows.len());
            snap.row_order.reserve(prev.row_order.len());
            snap.targets.reserve(prev.targets.len());
        }
        snap.visual_picks = visual::Picks::after(self.last.as_ref().map(|prev| &prev.visual_picks));
        let blind = self.sight & BLIND != 0;
        if blind && self.sight & (SEE_TURFS | SEE_OBJS | SEE_MOBS | SEE_SELF) == 0 {
            return Some((snap, 0));
        }
        let x0 = cx.saturating_sub(rx);
        let x1 = cx.saturating_add(rx).min(geo.world[0] - 1);
        let y0 = cy.saturating_sub(ry);
        let y1 = cy.saturating_add(ry).min(geo.world[1] - 1);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let in_sight = los.is_visible(x, y);
                if !in_sight && self.sight & SEE_TURFS == 0 {
                    continue;
                }
                let Some((app_id, a)) = grid.at(x, y).and_then(|id| self.apps.get_key_value(&id))
                else {
                    continue;
                };
                if !a.visible_to(self.see_invisible) {
                    continue;
                }
                let reference = u32::from(x) | (u32::from(y) << 16);
                let mut sprite = layers.render(*app_id, a, a.dir);
                let turf_ref = visual::turf_ref(geo.world, [x, y, z]);
                if let Some(visual) = self.turf_visual.get(&[x, y, z]) {
                    let mut ancestors = turf_ref.map(visual::Member::Turf).into_iter().collect();
                    let placement = visual::Placement { host: browser_id(3, z, reference), location: Some([x + 1, y + 1]) };
                    self.append_visual(layers, visual, &mut sprite, &mut ancestors, placement, &mut snap.visual_picks);
                }
                if let Some(id) = turf_ref {
                    self.append_animation((1, id), [0; 2], &mut sprite, layers);
                }
                snap.push(3, z, reference, x, y, a, sprite);
                let area = grid.index(x, y).and_then(|i| grid.areas[i]);
                if let Some(app_id) = area.and_then(|id| self.area_apps.get(&id)) {
                    layers.watched.insert(*app_id);
                    if let Some(area) = self.apps.get(app_id).filter(|area| {
                        area.visible_to(self.see_invisible)
                            && (area.slot != 0xffff || area.layers.iter().any(|l| !l.is_empty()))
                    }) {
                        let mut sprite = layers.render(*app_id, area, area.dir);
                        sprite["m"] = 0.into();
                        let id = browser_id(7, z, reference);
                        let host = browser_id(3, z, reference);
                        snap.insert_row(id, json!([id, x + 1, y + 1, 0, "", sprite, 0, host]));
                    }
                }
            }
        }
        // Collect visible on-map entities and order same-tile piles bottom-to-top
        // using the Section 2 `next` linked-list pointer.
        let mut visible_entities: Vec<(u8, u16, u16, u32)> = Vec::new();
        let mut offmap_entities = 0usize;
        for (&(kind, reference), e) in &self.entities {
            let Some([x, y]) = e.on_map_pos(z, geo.world) else {
                offmap_entities += 1;
                continue;
            };
            if x < x0 || x > x1 || y < y0 || y > y1 {
                continue;
            }
            let Some(turf_app_id) = grid.at(x, y) else {
                continue;
            };
            let tile_in_sight = los.is_visible(x, y) && self.apps.contains_key(&turf_app_id);
            let see_kind = if kind == 2 { SEE_MOBS } else { SEE_OBJS };
            let see_self = kind == 2
                && self.controlled_mob == Some(reference)
                && (self.sight & SEE_SELF != 0);
            if !tile_in_sight && !((self.sight & see_kind != 0) || see_self) {
                continue;
            }
            if let Some(a) = e.app.and_then(|id| self.apps.get(&id)) {
                if !a.visible_to(self.see_invisible) {
                    continue;
                }
                visible_entities.push((kind, x, y, reference));
            }
        }
        visible_entities.sort_unstable_by_key(|&(kind, x, y, reference)| (kind, y, x, reference));
        for pile in visible_entities.chunk_by(|a, b| (a.0, a.1, a.2) == (b.0, b.1, b.2)) {
            let (kind, x, y, _) = pile[0];
            if pile.len() == 1 {
                let reference = pile[0].3;
                self.push_entity_row(kind, reference, x, y, layers, &mut snap);
            } else {
                for reference in order_pile(kind, [x, y, z], pile, &self.entities) {
                    self.push_entity_row(kind, reference, x, y, layers, &mut snap);
                }
            }
        }
        self.append_images(&mut snap, grid, geo.world, z, layers);
        Some((snap, offmap_entities))
    }

    fn push_entity_row<'a>(
        &self,
        kind: u8,
        reference: u32,
        x: u16,
        y: u16,
        layers: &mut LayerView<'_, impl FnMut(u32) -> Option<&'a str>>,
        snap: &mut Snapshot,
    ) {
        let Some(e) = self.entities.get(&(kind, reference)) else {
            return;
        };
        let Some((app_id, a)) = e.app.and_then(|id| self.apps.get_key_value(&id)) else {
            return;
        };
        let mut sprite = layers.render(*app_id, a, e.dir.unwrap_or(a.dir));
        e.place_sprite(a, &mut sprite);
        e.append_particles(&mut sprite, &mut layers.icon);
        if !e.visual.is_empty() {
            let placement = visual::Placement {
                host: browser_id(kind, e.serial, reference),
                location: Some([x + 1, y + 1]),
            };
            self.append_visual(
                layers,
                &e.visual,
                &mut sprite,
                &mut vec![visual::Member::Entity(kind, reference)],
                placement,
                &mut snap.visual_picks,
            );
        }
        self.append_animation((kind + 1, reference), e.step, &mut sprite, layers);
        snap.push(kind, e.serial, reference, x, y, a, sprite);
    }

    pub(super) fn publish<'a>(
        &mut self,
        allow_deltas: bool,
        icon: impl FnMut(u32) -> Option<&'a str>,
    ) -> Option<Value> {
        let dirty_apps = std::mem::take(&mut self.dirty_apps);
        if !std::mem::take(&mut self.dirty) {
            if dirty_apps.is_empty() || !self.uses_any_app(&dirty_apps) {
                return None;
            }
        }
        let full = !allow_deltas || self.last.is_none();
        let has_los = self.ensure_los().is_some();
        let mut layers = LayerView {
            palette: &self.apps,
            icon,
            watched: HashSet::new(),
            omissions: BTreeSet::new(),
            remaining: MAX_LAYERS_PER_VIEW,
            bytes: MAX_LAYER_BYTES,
            see_invisible: self.see_invisible,
            leaf_cache: HashMap::new(),
        };
        let mut offmap_entities = 0usize;
        let map = if has_los {
            let los = self.los_cache.as_ref().unwrap();
            self.snapshot(los, &mut layers).map(|(snap, offmap)| {
                offmap_entities = offmap;
                snap
            })
        } else {
            None
        };
        let has_map = map.is_some();
        let mut snap = map.or_else(|| {
            let prev = self.last.as_ref();
            let center = self.camera.or_else(|| prev.map(|s| s.camera))?;
            let radius = self
                .geometry
                .map(|g| g.radius)
                .or_else(|| prev.map(|s| s.radius))?;
            let mut snap = Snapshot::empty(center, self.eye_pixel(), radius);
            snap.visual_picks = visual::Picks::after(prev.map(|prev| &prev.visual_picks));
            Some(snap)
        })?;
        self.append_screen(&mut snap, &mut layers);
        if !has_map && snap.screen.is_empty() && self.last.is_none() {
            return None;
        }
        snap.tick_ms = self.tick_ms;
        snap.mob_id = self.controlled_mob.and_then(|reference| self.entity_browser_id(0, reference));
        self.watched_layers = layers.watched;
        for issue in layers.omissions {
            if self.reported_layers.insert(issue) {
                eprintln!("[bridge] {issue}: some layers omitted");
            }
        }
        if self.entities.len() > 512 && offmap_entities.saturating_mul(2) > self.entities.len() {
            self.prune_offmap_entities();
        }
        // Single-pass diff against `self.last`: avoids double deep PartialEq on every tick.
        let prev = self.last.as_ref();
        let header_changed = prev.is_none_or(|p| {
            p.camera != snap.camera
                || p.eye_pixel != snap.eye_pixel
                || p.mob_id != snap.mob_id
                || p.radius != snap.radius
                || p.tick_ms != snap.tick_ms
        });
        let order_changed = prev.is_none_or(|p| {
            p.row_order != snap.row_order || p.screen_order != snap.screen_order
        });
        let mut rows_changed = prev.is_none();
        let mut changed_rows: Vec<&Value> = Vec::new();
        if let Some(p) = prev {
            for id in &snap.row_order {
                let row = &snap.rows[id];
                if p.rows.get(id) != Some(row) {
                    rows_changed = true;
                    if !full {
                        changed_rows.push(row);
                    }
                }
            }
        }
        let mut screen_changed = prev.is_none();
        let mut changed_screen: Vec<&Value> = Vec::new();
        if let Some(p) = prev {
            for id in &snap.screen_order {
                let row = &snap.screen[id];
                if p.screen.get(id) != Some(row) {
                    screen_changed = true;
                    if !full {
                        changed_screen.push(row);
                    }
                }
            }
        }
        if !header_changed && !order_changed && !rows_changed && !screen_changed {
            if prev.is_some_and(|p| p.targets == snap.targets && p.visual_picks == snap.visual_picks)
            {
                return None;
            }
        }
        let rows: Vec<&Value> = if full {
            snap.row_order.iter().map(|id| &snap.rows[id]).collect()
        } else {
            changed_rows
        };
        let screen: Vec<&Value> = if full {
            snap.screen_order.iter().map(|id| &snap.screen[id]).collect()
        } else {
            changed_screen
        };
        let mut msg = json!({
            "t":if full { "view" } else { "view_delta" },
            "cx":u32::from(snap.camera[0])+1,"cy":u32::from(snap.camera[1])+1,
            "rx":snap.radius[0],"ry":snap.radius[1],"atoms":rows,"screen":screen
        });
        if snap.eye_pixel != [0, 0] {
            msg["eyePixel"] = json!(snap.eye_pixel);
        }
        if let Some(tick_ms) = snap.tick_ms {
            msg["tl"] = (f64::from(tick_ms) / 100.0).into();
        }
        if let Some(mob_id) = snap.mob_id {
            msg["mobId"] = mob_id.into();
        }
        // The simple renderer paints every plane to the page. Native plane
        // masters with named targets need the compositor to keep those
        // surfaces offscreen until a render_source uses them.
        if snap.screen.values().any(|row| row[3].get("rt").is_some() || row[3].get("rs").is_some()) {
            msg["pipeline"] = true.into();
        }
        if !full {
            msg["atom_order"] = json!(snap.row_order);
            msg["screen_order"] = json!(snap.screen_order);
        }
        self.last = Some(snap);
        Some(msg)
    }
}

/// Order entities on the same tile bottom-to-top following BYOND's Section 2 `next`
/// linked-list pointer (`0xffff` = top of pile), hopping over invisible members
/// and breaking any corrupted cycles deterministically.
fn order_pile(
    kind: u8,
    tile: [u16; 3],
    pile: &[(u8, u16, u16, u32)],
    entities: &BTreeMap<(u8, u32), Entity>,
) -> Vec<u32> {
    let n = pile.len();
    let max_hops = entities.len().min(4096);
    if n <= 16 {
        let mut succ = [None; 16];
        let mut in_deg = [0usize; 16];
        for i in 0..n {
            let start_ref = pile[i].3;
            let mut cur = entities.get(&(kind, start_ref)).and_then(|e| e.loc);
            let mut hops = 0;
            let mut seen_invisible: Option<HashSet<u32>> = None;
            while let Some(next_ref) = cur {
                if next_ref == 0xffff || next_ref == start_ref || hops >= max_hops {
                    break;
                }
                if let Some(j) = pile.iter().position(|&(_, _, _, r)| r == next_ref) {
                    succ[i] = Some(j);
                    in_deg[j] += 1;
                    break;
                }
                let Some(next_ent) = entities.get(&(kind, next_ref)) else {
                    break;
                };
                if next_ent.pos != Some(tile) {
                    break;
                }
                if !seen_invisible.get_or_insert_with(HashSet::new).insert(next_ref) {
                    break;
                }
                cur = next_ent.loc;
                hops += 1;
            }
        }
        let mut ordered = Vec::with_capacity(n);
        let mut emitted = [false; 16];
        let mut ready: VecDeque<usize> = (0..n).filter(|&i| in_deg[i] == 0).collect();
        loop {
            while let Some(u) = ready.pop_front() {
                if emitted[u] {
                    continue;
                }
                emitted[u] = true;
                ordered.push(pile[u].3);
                if let Some(v) = succ[u] {
                    if !emitted[v] {
                        in_deg[v] -= 1;
                        if in_deg[v] == 0 {
                            ready.push_front(v);
                        }
                    }
                }
            }
            if ordered.len() == n {
                break;
            }
            let Some(u) = (0..n).find(|&i| !emitted[i]) else {
                break;
            };
            emitted[u] = true;
            ordered.push(pile[u].3);
            if let Some(v) = succ[u] {
                if !emitted[v] {
                    in_deg[v] -= 1;
                    if in_deg[v] == 0 {
                        ready.push_front(v);
                    }
                }
            }
        }
        return ordered;
    }
    let index_of: dmrun_core::fast::HashMap<u32, usize> = pile
        .iter()
        .enumerate()
        .map(|(idx, &(_, _, _, r))| (r, idx))
        .collect();
    let mut succ = vec![None; n];
    let mut in_deg = vec![0usize; n];
    for i in 0..n {
        let start_ref = pile[i].3;
        let mut cur = entities.get(&(kind, start_ref)).and_then(|e| e.loc);
        let mut hops = 0;
        let mut seen_invisible: Option<HashSet<u32>> = None;
        while let Some(next_ref) = cur {
            if next_ref == 0xffff || next_ref == start_ref || hops >= max_hops {
                break;
            }
            if let Some(&j) = index_of.get(&next_ref) {
                succ[i] = Some(j);
                in_deg[j] += 1;
                break;
            }
            let Some(next_ent) = entities.get(&(kind, next_ref)) else {
                break;
            };
            if next_ent.pos != Some(tile) {
                break;
            }
            if !seen_invisible.get_or_insert_with(HashSet::new).insert(next_ref) {
                break;
            }
            cur = next_ent.loc;
            hops += 1;
        }
    }
    let mut ordered = Vec::with_capacity(n);
    let mut emitted = vec![false; n];
    let mut ready: VecDeque<usize> = (0..n).filter(|&i| in_deg[i] == 0).collect();
    loop {
        while let Some(u) = ready.pop_front() {
            if emitted[u] {
                continue;
            }
            emitted[u] = true;
            ordered.push(pile[u].3);
            if let Some(v) = succ[u] {
                if !emitted[v] {
                    in_deg[v] -= 1;
                    if in_deg[v] == 0 {
                        ready.push_front(v);
                    }
                }
            }
        }
        if ordered.len() == n {
            break;
        }
        let Some(u) = (0..n).find(|&i| !emitted[i]) else {
            break;
        };
        emitted[u] = true;
        ordered.push(pile[u].3);
        if let Some(v) = succ[u] {
            if !emitted[v] {
                in_deg[v] -= 1;
                if in_deg[v] == 0 {
                    ready.push_front(v);
                }
            }
        }
    }
    ordered
}

impl Snapshot {
    fn empty(camera: [u16; 2], eye_pixel: [i32; 2], radius: [u16; 2]) -> Self {
        Self {
            camera,
            eye_pixel,
            mob_id: None,
            radius,
            tick_ms: None,
            rows: HashMap::new(),
            row_order: Vec::new(),
            screen: HashMap::new(),
            screen_order: Vec::new(),
            targets: HashMap::new(),
            visual_picks: visual::Picks::default(),
        }
    }

    fn insert_row(&mut self, id: u64, row: Value) {
        if self.rows.insert(id, row).is_none() {
            self.row_order.push(id);
        }
    }

    fn push(
        &mut self,
        kind: u8,
        serial: u16,
        reference: u32,
        x: u16,
        y: u16,
        a: &Appearance,
        app: Value,
    ) {
        // The dmrun native sender uses an empty, iconless appearance for unknown turfs.
        if a.slot == 0xffff
            && a.name.is_empty()
            && a.state.is_empty()
            && app.get("particles").is_none()
            && a.mouse == 0
            && a.layers.iter().all(Vec::is_empty)
        {
            return;
        }
        let id = browser_id(kind, serial, reference);
        let rank = if kind == 3 { 0 } else { kind };
        self.insert_row(
            id,
            Value::Array(vec![
                id.into(),
                (x + 1).into(),
                (y + 1).into(),
                rank.into(),
                a.name.as_str().into(),
                app,
                a.glide.into(),
            ]),
        );
        if a.mouse != 0 {
            self.targets.insert(id, (kind, reference, x + 1, y + 1));
        }
    }
}

// Basic opaque-tile occlusion. Use tile-center rays and block a diagonal
// corner if both neighbors are opaque. This is not the native lighting model.
fn clear_ray([x0, y0]: [u16; 2], [x1, y1]: [u16; 2], solid: impl Fn(u16, u16) -> bool) -> bool {
    let (mut x, mut y) = (i32::from(x0), i32::from(y0));
    let (tx, ty) = (i32::from(x1), i32::from(y1));
    let (dx, dy) = ((tx - x).abs(), (ty - y).abs());
    let (sx, sy) = ((tx - x).signum(), (ty - y).signum());
    let (mut ix, mut iy) = (0, 0);
    while x != tx || y != ty {
        let cmp = ((2 * ix + 1) * dy).cmp(&((2 * iy + 1) * dx));
        if cmp.is_eq() && solid((x + sx) as u16, y as u16) && solid(x as u16, (y + sy) as u16) {
            return false;
        }
        if !cmp.is_gt() {
            x += sx;
            ix += 1;
        }
        if !cmp.is_lt() {
            y += sy;
            iy += 1;
        }
        if (x != tx || y != ty) && solid(x as u16, y as u16) {
            return false;
        }
    }
    true
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    mod private_images {
        include!("view/images_tests.rs");
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn stock_large_world_turf_keeps_its_sprite_and_plane() {
        let body = hex(concat!(
            "37380100666c6f6f720000891a0000776f6f6400660000",
            "2000200000000000020c083020000001ffff000000000000000000481c460082220000018fff2000"
        ));
        let mut map = MapView::default();
        map.apply(38, &body).unwrap();
        let turf = &map.apps[&0x13837];
        assert_eq!((turf.slot, turf.state.as_str(), turf.plane), (6793, "wood", -113));
    }

    #[test]
    fn stock_sight_updates_allow_only_the_authorized_view() {
        let mut map = MapView::default();
        for app in [FLOOR, WALL, TOY] {
            map.apply(38, &hex(app)).unwrap();
        }
        map.geometry = Some(Geometry { world: [5, 1], buffer: [5, 1], radius: [4, 0] });
        map.grid = Some(Grid {
            origin: [0, 0, 0], width: 5, cells: vec![2, 0, 2, 2, 2],
            areas: vec![None; 5], pending_areas: Vec::new(),
        });
        map.camera = Some([0, 0]);
        map.entities.insert((1, 42), Entity {
            pos: Some([2, 0, 0]), loc: Some(0xffff), app: Some(8), ..Default::default()
        });
        map.resources_changed();
        let count = |map: &mut MapView| map.publish(false, icon).unwrap()["atoms"].as_array().unwrap().len();
        assert_eq!(count(&mut map), 2);

        // Short and extended forms captured while toggling sight in stock 516.
        map.apply(7, &hex("21100000000000000000000000")).unwrap();
        assert_eq!(count(&mut map), 5);
        map.apply(7, &hex("8104000200000000000000000000000000")).unwrap();
        assert_eq!(count(&mut map), 6);
        map.apply(7, &hex("21000000000000000000000000")).unwrap();
        assert_eq!(count(&mut map), 2);
    }

    // Server-to-client bodies captured from the local hello world on DD 516.1689.
    // Only the disposable guest display name has been shortened.
    const GEOMETRY: &str = "0f000b0019001900110011000d000d000200020002000200";
    const WALL: &str = concat!(
        "0000000077616c6c000001000000726976657465640077000020002000000000000207000000000001ffff0000000000",
        "000000000000400000",
    );
    const FLOOR: &str = concat!(
        "02000000666c6f6f72000000000000666c6f6f720066000020002000000000000204000000000001ffff000000000000",
        "0000000000400000",
    );
    const DARK: &str = concat!(
        "03000000666c6f6f720000000000006461726b0066000020002000000000000204000000000001ffff00000000000000",
        "00000000400000",
    );
    const TOY: &str = concat!(
        "08000000746f79206d6563680000030000007269706c6579746f790074000020002000000000000204000000000001ff",
        "ff0000000000000000000040400000",
    );
    const NUKE: &str = concat!(
        "060000006e75636c6561722066697373696f6e206578706c6f7369766520746f790000030000006e756b65746f79006e",
        "000020002000000000000204000000000001ffff0000000000000000000040400000",
    );
    const AI: &str = concat!(
        "07000000ff16414920746f7900000300000041490041000020002000000000000204000000000001ffff000000000000",
        "0000000040400000",
    );
    const PLAYER: &str = concat!(
        "0f00000054657374206775657374000002000000636f7267690070000020002000000000000206000000000001ffff00",
        "0007000b000a000900080007000600050000000000000080400000",
    );
    const CAT_EAST: &str = concat!(
        "0b0000006361740000020000006361740063000020002000000000000406020000000001ffff00000000000000000000",
        "80400000",
    );
    const CAT_SOUTHEAST: &str = concat!(
        "0c0000006361740000020000006361740063000020002000000000000606020000000001ffff00000000000000000000",
        "80400000",
    );
    const RUNTIME: &str = concat!(
        "0a00000052756e74696d65000002000000636174320052000020002000000000000686020000000001ffff0000000000",
        "000000000080400000",
    );
    const GRID: &str = concat!(
        "00000000000000000000ffffffff0e02000000ffffffff050000000003000000ffffffff030000000000000000020000",
        "00ffffffff050000000003000000ffffffff03000000000000000002000000ffffffff050000000003000000ffffffff",
        "03000000000000000002000000ffffffff050000000003000000ffffffff03000000000000000002000000ffffffff06",
        "03000000ffffffff03000000000000000002000000ffffffff050000000003000000ffffffff03000000000000000002",
        "000000ffffffff050000000003000000ffffffff03000000000000000002000000ffffffff050000000003000000ffff",
        "ffff03000000000000000002000000ffffffff050000000003000000ffffffff0300000000ffffffff0e",
    );
    const OBJECTS: &str = concat!(
        "0100030000000002000600030000000100000003000c000400000002000000050002000700000003000000000200ffff",
        "0000010000000300ffff0000020000000500ffff00000300000000020002010000000300020200000005000203000000",
        "000200060000000100000003000700000002000000050008000000030000000002000000000000000000010000000300",
        "000000000000000002000000050000000000000000000000000000",
    );
    const MOBS: &str = concat!(
        "e70300030003000500012106000000000000000000000000000042030003000004000000000100000073020000000000",
        "0000000000000000000000000e00ffff0004000000000100040001000000010000000400060004000000020000000600",
        "0c000700000003000000070003000300000004000000000100ffff0000010000000400ffff0000020000000600ffff00",
        "00030000000700ffff00000400000000010004010000000400060200000006000603000000070002040000000001000b",
        "0000000100000004000c0000000200000006000a0000000300000007000f000000040000000001000000000000000000",
        "0100000004000000000000000000020000000600000000000000000003000000070000000000000000000000000000",
    );

    pub(crate) fn hello() -> MapView {
        let mut map = MapView::default();
        let frames = [
            (62, GEOMETRY),
            (38, WALL),
            (38, FLOOR),
            (38, DARK),
            (38, TOY),
            (38, NUKE),
            (38, AI),
            (38, PLAYER),
            (38, CAT_EAST),
            (38, CAT_SOUTHEAST),
            (38, RUNTIME),
            (97, GRID),
            (8, OBJECTS),
            (7, MOBS),
        ];
        for (kind, body) in frames {
            map.apply(kind, &hex(body)).unwrap();
        }
        map
    }

    fn icon(slot: u32) -> Option<&'static str> {
        ["floor.dmi", "wall.dmi", "pets.dmi", "toys.dmi"]
            .get(slot as usize)
            .copied()
    }

    #[test]
    fn stock_hello_map_camera_and_sparse_motion() {
        let mut map = hello();
        map.set_controlled_mob(3);
        let view = map.publish(true, icon).unwrap();
        assert_eq!(view["t"], "view");
        assert_eq!(
            [&view["cx"], &view["cy"], &view["rx"], &view["ry"]],
            [&json!(4), &json!(4), &json!(6), &json!(6)]
        );
        let rows = view["atoms"].as_array().unwrap();
        let toy = rows.iter().find(|r| r[5]["s"] == "ripleytoy").unwrap();
        assert_eq!(
            (&toy[1], &toy[2], &toy[5]["i"]),
            (&json!(3), &json!(8), &json!("toys.dmi"))
        );
        let target = map.pick(toy[0].as_u64().unwrap()).unwrap();
        assert_eq!(
            (target.kind, target.reference, target.x, target.y),
            (1, 2, 3, 8)
        );
        let floor = rows
            .iter()
            .find(|r| r[1] == 4 && r[2] == 4 && r[3] == 0)
            .unwrap();
        let target = map.pick(floor[0].as_u64().unwrap()).unwrap();
        assert_eq!(
            (target.kind, target.reference, target.x, target.y),
            (3, 3 | (3 << 16), 4, 4)
        );
        let player = rows.iter().find(|r| r[5]["s"] == "corgi").unwrap()[0]
            .as_u64()
            .unwrap();
        assert_eq!(map.pick(player).unwrap().reference, 3);
        assert_eq!(view["mobId"], player);
        assert!(map.publish(true, icon).is_none());
        map.apply(38,&hex(concat!(
            "1300000054657374206775657374000002000000636f7267690070000020002000000000000406020000000001ff",
            "ff000007000b000a000900080007000600050000000000000080400000",
        ))).unwrap();
        map.apply(7,&hex(concat!(
            "03040004000121060200000000000000000000000000420400030000010300000007000400030000000103000000",
            "0700ffff000001030000000700040103000000070013000000000000000000",
        ))).unwrap();

        let delta = map.publish(true, icon).unwrap();
        assert_eq!(delta["t"], "view_delta");
        assert_eq!((&delta["cx"], &delta["cy"]), (&json!(5), &json!(4)));
        let changes = delta["atoms"].as_array().unwrap();
        let moved = changes.iter().find(|r| r[0] == player).unwrap();
        assert_eq!(
            (&moved[1], &moved[2], &moved[5]["d"]),
            (&json!(5), &json!(4), &json!(4))
        );
        assert!(!changes.iter().any(|r| r[0] == toy[0]));
        assert!(delta["atom_order"].as_array().unwrap().contains(&toy[0]));
        assert_eq!(map.pick(player).unwrap().x, 5);
        assert!(map.pick(u64::MAX).is_none());
    }
    #[test]
    fn unnegotiated_clients_receive_complete_views_after_movement() {
        let mut map = hello();
        let initial = map.publish(false, icon).unwrap();
        assert_eq!(initial["t"], "view");
        let update = hex("01000101000000040007000300000001010000000400ffff00000000000000000000");
        map.apply(7, &update).unwrap();
        let moved = map.publish(false, icon).unwrap();
        assert_eq!(moved["t"], "view");
        assert!(moved.get("atom_order").is_none());
        assert_eq!(
            initial["atoms"].as_array().unwrap().len(),
            moved["atoms"].as_array().unwrap().len()
        );
        assert!(moved["atoms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r[5]["s"] == "ripleytoy"));
        assert!(moved["atoms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r[1] == 8 && r[2] == 4 && r[5]["s"] == "cat"));
    }

    #[test]
    fn invalid_grid_revokes_previous_targets_then_recovers() {
        let mut map = hello();
        let full = map.publish(true, icon).unwrap();
        let id = full["atoms"][0][0].as_u64().unwrap();
        assert!(map.pick(id).is_some());
        assert!(map.apply(97, &hex("000000000000ffffffff01")).is_err());
        let clear = map.publish(true, icon).unwrap();
        assert_eq!(clear["atom_order"], json!([]));
        assert!(map.pick(id).is_none());
        assert!(map.apply(20, &hex("000000000000")).is_err());
        map.apply(97, &hex(GRID)).unwrap();
        assert!(!map.publish(true, icon).unwrap()["atoms"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(map.pick(id).is_some());
    }
    #[test]
    fn stock_scrolling_grid_and_individual_turf_changes() {
        // The 80x55 DD fixture has a 19x19 buffer around a 7x7 view. The
        // first five-column scroll contains exactly 95 new cells.
        let mut map = MapView::default();
        map.apply(62, &hex("50003700130013000b000b00070007000200020002000200"))
            .unwrap();
        map.apply(97, &hex("1d000f00000000000000fffffffffe00000000ffffffff67"))
            .unwrap();
        map.apply(20, &hex("22000f00000000000000ffffffff5d"))
            .unwrap();
        let grid = map.grid.as_ref().unwrap();
        assert_eq!(grid.origin, [34, 15, 0]);
        assert_eq!(grid.at(33, 15), None);
        assert_eq!(grid.at(52, 33), Some(0));
        map.apply(97, &hex("2e001b00010000000000fffffffffe00000000ffffffff67"))
            .unwrap();
        assert_eq!(map.grid.as_ref().unwrap().origin, [46, 27, 1]);

        // A different 40x35 patterned world changed (15,14), (14,15), (16,15).
        map.apply(62, &hex("28002300130013000b000b00070007000200020002000200"))
            .unwrap();
        map.apply(97, &hex("04000400000000000000fffffffffe00000000ffffffff67"))
            .unwrap();
        map.apply(241, &hex("0100160200001100000000000000"))
            .unwrap();
        map.apply(
            241,
            &hex("02003d0200003f020000110000001200000000000000ffffffff00"),
        )
        .unwrap();
        let grid = map.grid.as_ref().unwrap();
        assert_eq!(grid.at(14, 13), Some(17));
        assert_eq!(grid.at(13, 14), Some(17));
        assert_eq!(grid.at(15, 14), Some(18));
        assert_eq!(grid.at(14, 14), Some(0));

        // Stock reports a world-wide index, including the level offset.
        map.apply(97, &hex("04000400010000000000fffffffffe00000000ffffffff67")).unwrap();
        map.apply(241, &hex("01008f0700000500000000000000")).unwrap();
        assert_eq!(map.grid.as_ref().unwrap().at(15, 13), Some(5));
        map.apply(241, &hex("01001f0200000900000000000000")).unwrap();
        assert_eq!(map.grid.as_ref().unwrap().at(15, 13), Some(5));
    }

    #[test]
    fn stock_removal_and_outdated_serial_revoke_only_the_matching_target() {
        let mut map = hello();
        let before = map.publish(true, icon).unwrap();
        let toy = before["atoms"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r[5]["s"] == "ripleytoy")
            .unwrap()[0]
            .as_u64()
            .unwrap();
        // The removals in the real "Hidden" fixture carry both ref and serial.
        let mut remove = hex("010100000000020000000000000000000000");
        remove[2..6].copy_from_slice(&2u32.to_le_bytes());
        map.apply(8, &remove).unwrap();
        assert!(map.publish(true, icon).is_none());
        assert!(map.pick(toy).is_some());
        remove[6..8].copy_from_slice(&5u16.to_le_bytes());
        map.apply(8, &remove).unwrap();
        let delta = map.publish(true, icon).unwrap();
        assert_eq!(delta["atoms"], json!([]));
        assert!(!delta["atom_order"]
            .as_array()
            .unwrap()
            .contains(&json!(toy)));
        assert!(map.pick(toy).is_none());
    }

    #[test]
    fn incomplete_entity_update_and_invisible_appearance_do_not_create_targets() {
        let mut map = hello();
        map.publish(true, icon).unwrap();
        let toy = browser_id(1, 5, 2);
        assert!(map.pick(toy).is_some());
        let hidden = hex("0800000056697369626c650000000000007468696e67006f000020002000000000000200000000000001ffff000000000000000000004040000464");
        map.apply(38, &hidden).unwrap();
        map.publish(true, icon).unwrap();
        assert!(map.pick(toy).is_none());
        map.apply(7, &hex("8102640000000000000000000000")).unwrap();
        map.publish(true, icon).unwrap();
        assert!(map.pick(toy).is_some());
        map.apply(7, &hex("8102000000000000000000000000")).unwrap();
        map.publish(true, icon).unwrap();
        assert!(map.pick(toy).is_none());
        // A complete first update followed by a truncated section must not
        // leave a partially applied camera or a stale click mapping.
        let truncated = hex("0100000000010300000007001300000001");
        assert!(map.apply(7, &truncated).is_err());
        assert_eq!(map.publish(true, icon).unwrap()["atom_order"], json!([]));
    }

    #[test]
    fn tick_timing_is_sent_in_full_views_and_clock_only_deltas() {
        let mut map = hello();
        map.set_tick_ms(50);
        assert_eq!(map.publish(true, icon).unwrap()["tl"], json!(0.5));
        map.set_tick_ms(50);
        assert!(map.publish(true, icon).is_none());
        map.set_tick_ms(100);
        let delta = map.publish(true, icon).unwrap();
        assert_eq!(delta["t"], "view_delta");
        assert_eq!(delta["tl"], json!(1.0));
        assert_eq!(delta["atoms"], json!([]));
    }

    #[test]
    fn iconless_client_appearance_keeps_verbs_with_mouse_metadata() {
        let mut map = MapView::with_wide_verbs(true);
        // A stock client appearance with its verb table reduced to one entry.
        map.apply(56, &hex("e5d401000000000000000000")).unwrap();
        for flags in ["14dc", "1991"] {
            let frame = hex(&format!("e5d40100636c69656e740000ffff0000006300002000200000000000020000000002{flags}01000001ffff00000100608f000000000000000000000000"));
            map.apply(38, &frame).unwrap();
            assert!(map.is_client_verb(36704));
        }
    }

    #[test]
    fn particle_records_keep_related_object_rows_and_targets() {
        let mut map = hello();
        map.publish(true, icon).unwrap();
        let toy = browser_id(1, 5, 2);
        let definition = "0000000031001700640029000000b04000007ac400007ac400007ac400007a4400007a4400007a440000000000000000000000000000002b00050b00000100010000000000803f2c00060c00000100626f6479000000803f0000";
        // Stock 516.1689 sends one definition per object, even if they share a
        // particle datum. There is no enclosing size for the entire section.
        let frame = hex(&format!("0100000000000000000002020000000500{definition}040000000600{definition}00"));
        map.apply(8, &frame).unwrap();
        let delta = map.publish(true, icon).unwrap();
        let row = delta["atoms"].as_array().unwrap().iter().find(|row| row[0] == json!(toy)).unwrap();
        assert_eq!(row[5]["particles"]["height"], 100);
        assert_eq!(row[5]["particles"]["count"], 41);
        assert_eq!(row[5]["particles"]["spawning"], 5.5);
        assert_eq!(row[5]["particles"]["icon"], "wall.dmi");
        assert_eq!(row[5]["particles"]["icon_state"], "body");
        assert!(map.pick(toy).is_some());
        let detach = hex("0100000000000000000001020000000500ffff000000");
        map.apply(8, &detach).unwrap();
        let delta = map.publish(true, icon).unwrap();
        let row = delta["atoms"].as_array().unwrap().iter().find(|row| row[0] == json!(toy)).unwrap();
        assert!(row[5].get("particles").is_none());
        assert!(map.pick(toy).is_some());
    }

    #[test]
    fn stock_particle_transform_gradient_choices_and_generators() {
        let mut map = hello();
        // 516.1689 with distinct values in each fixed field and mixed overrides.
        let definition = concat!(
            "0000000063009700980099000000a840000030c1000040c1000050c10000a8410000b0410000b8410000f84100000042",
            "00000442060000803f00008040000000400000a040000040400000c040030000000000a02345ff0000803effcceeff00",
            "00803fabcdefff01024501800500000000744246010009000300003041000040412b0005130000020000000000000000",
            "4001000000000040402c00061400000200726f770000008040626f6479000000a0404701201900010000304100004041",
            "000050410000a8410000b0410000b8414801041900006b00210b000003000000803f000000408005000000001442f200",
            "0209000312345678fedcba984a01800500000000403f4b01800500003333b33e4c01210b000201000000803f00000040",
            "4d01810d00000000a2420000a442000000004e01042500003e0004170000400000090002000060410000704180050000",
            "0000004080050000000080404f01800500000000b8425901210b000302000000803f000000405a01000900010000803f",
            "000000400000",
        );
        let frame = hex(&format!("0100000000000000000001020000000500{definition}00"));
        map.apply(8, &frame).unwrap();
        let view = map.publish(false, icon).unwrap();
        let toy = browser_id(1, 5, 2);
        let row = view["atoms"].as_array().unwrap().iter().find(|row| row[0] == toy).unwrap();
        let p = &row[5]["particles"];
        assert_eq!(p["id"], 0);
        assert_eq!(p["width"], 151);
        assert_eq!(p["height"], 152);
        assert_eq!(p["count"], 153);
        assert_eq!(p["spawning"], 5.25);
        assert_eq!(p["bound1"], json!([-11.0, -12.0, -13.0]));
        assert_eq!(p["bound2"], json!([21.0, 22.0, 23.0]));
        assert_eq!(p["gravity"], json!([31.0, 32.0, 33.0]));
        assert_eq!(p["transform"], json!([1.0, 2.0, 3.0, 4.0, 5.0, 6.0]));
        assert_eq!(p["gradient"], json!({"stops":[0.0,"#a02345ff",0.25,"#ffcceeff",1.0,"#abcdefff","loop"], "space":2}));
        assert_eq!(p["lifespan"], 61.0);
        assert_eq!(p["fade"], json!({"gen":"num", "a":11.0, "b":12.0, "rand":3}));
        assert_eq!(p["icon"], json!({"choices":[["floor.dmi",2.0],["wall.dmi",3.0]]}));
        assert_eq!(p["icon_state"], json!({"choices":[["row",4.0],["body",5.0]]}));
        assert_eq!(p["position"], json!({"gen":"box","a":[11.0,12.0,13.0],"b":[21.0,22.0,23.0],"rand":1}));
        assert_eq!(p["velocity"], json!({"turn":37.0,"of":{"gen":"cube","a":1.0,"b":2.0,"rand":0}}));
        assert_eq!(p["color"], json!({"gen":"color","a":"#12345678","b":"#fedcba98","rand":3}));
        assert_eq!(p["rotation"], json!({"op":"+","x":4.0,"of":{
            "op":"*","x":2.0,"of":{"gen":"num","a":14.0,"b":15.0,"rand":2}
        }}));

        map.resources_changed();
        let view = map.publish(false, |slot| (slot == 0).then_some("installed.dmi")).unwrap();
        let row = view["atoms"].as_array().unwrap().iter().find(|row| row[0] == toy).unwrap();
        assert_eq!(row[5]["particles"]["icon"], json!({"choices":[["installed.dmi",2.0],["",3.0]]}));
    }

    #[test]
    fn unknown_extensions_preserve_map_entities_and_following_records() {
        let mut map = hello();
        let initial = map.publish(true, icon).unwrap();
        let toy = browser_id(1, 5, 2);
        let mut unsupported = hex(TOY);
        *unsupported.last_mut().unwrap() = 1;
        assert_eq!(map.apply(38, &unsupported), Err("unsupported extended appearance"));
        assert_eq!(map.apply(8, &[0x80]), Err("unsupported object header"));
        assert_eq!(map.apply(7, &[0x80, 0x80]), Err("unsupported camera extension"));
        assert!(map.publish(true, icon).is_none());
        assert!(map.pick(toy).is_some());

        // Unknown fixed block on the first entity. The second emitter has an
        // unknown override followed by a valid lifespan override.
        let fixed = "31001700640029000000b04000007ac400007ac400007ac400007a4400007a4400007a44000000000000000000000000000000";
        let frame = hex(&format!(
            "0100000000000000000002040000000600010000000300123456feffa00200abff000002000000050002000000{fixed}feffa00200abff45018005000000007442000000"
        ));
        map.apply(8, &frame).unwrap();
        let delta = map.publish(true, icon).unwrap();
        assert_eq!(delta["atom_order"].as_array().unwrap().len(), initial["atoms"].as_array().unwrap().len());
        let row = delta["atoms"].as_array().unwrap().iter().find(|row| row[0] == toy).unwrap();
        assert_eq!(row[5]["particles"]["id"], 2);
        assert_eq!(row[5]["particles"]["lifespan"], 61.0);
        assert!(map.pick(toy).is_some());
    }

    #[test]
    fn stock_area_map_tracks_sparse_appearance_updates() {
        let mut map = MapView::default();
        map.apply(62, &hex("0f000f00170017000f000f000b000b000200020002000200")).unwrap();
        map.apply(97, &hex("00000000000000000000ffffffffdf")).unwrap();
        map.apply(32, &hex("00000000ffffffffdf01000000000001000000")).unwrap();
        assert_eq!(map.area_apps.get(&0), Some(&1));
        assert_eq!(map.grid.as_ref().unwrap().areas[127], Some(0));
        map.apply(241, &hex("01007f000000000000000100000001000100000008000000")).unwrap();
        assert_eq!(map.area_apps.get(&1), Some(&8));
        assert_eq!(map.grid.as_ref().unwrap().areas[127], Some(1));
        map.apply(241, &hex("00000100010000000c000000")).unwrap();
        assert_eq!(map.area_apps.get(&1), Some(&12));
    }

    #[test]
    fn stock_visual_contents_attach_and_detach_from_turf() {
        let mut map = hello();
        let app = map.entities.get(&(1, 2)).and_then(|e| e.app).unwrap();
        map.entities.insert((1, 0), Entity { app: Some(app), ..Default::default() });
        let pos = [7, 8, 0];
        map.apply(216, &hex("0100010700080000000000000001000200000000")).unwrap();
        assert_eq!(map.turf_visual[&pos], [visual::Member::Entity(1, 0)]);
        let turf = browser_id(3, 0, 7 | (8 << 16));
        let first = map.publish(false, icon).unwrap();
        let row = first["atoms"].as_array().unwrap().iter().find(|row| row[0] == turf).unwrap();
        assert_eq!(row[5]["o"][0]["s"], "ripleytoy");
        let id = row[5]["o"][0]["vi"].as_u64().unwrap();
        let target = map.pick_at(id, None).unwrap();
        assert_eq!((target.kind, target.reference, target.x, target.y), (1, 0, 8, 9));
        map.apply(216, &hex("010001070008000000ffff00000000")).unwrap();
        assert!(!map.turf_visual.contains_key(&pos));
        let next = map.publish(false, icon).unwrap();
        let row = next["atoms"].as_array().unwrap().iter().find(|row| row[0] == turf).unwrap();
        assert!(row[5].get("o").is_none());
        assert!(map.pick_at(id, None).is_none());
        map.apps.get_mut(&app).unwrap().vis_flags = 32;
        map.apply(216, &hex("0100010700080000000000000001000200000000")).unwrap();
        let view = map.publish(false, icon).unwrap();
        let row = view["atoms"].as_array().unwrap().iter().find(|row| row[0] == turf).unwrap();
        assert!(row[5]["o"][0].get("vi").is_none());
    }

    #[test]
    fn stock_object_animation_reuses_appearance_tracks_and_stops() {
        let mut map = hello();
        for body in [
            "0e0000006f7261636c6520686f7374000000000000626f6479006f000020002000000000000204000000000001ffff00000000000000000000404000180c00f8ff0000000000008040",
            "0f0000006f7261636c6520686f7374000000000000626f6479006f000020002000000000000204000000000001ffff00000000000000000000404000180000f8ff0000000000008040",
        ] {
            map.apply(38, &hex(body)).unwrap();
        }
        map.apply(240, &hex(concat!(
            "02020000000200000000000102000e0000000f00000000002041010000000000010000000000",
            "0f0000000e000000000020410100000000006964"
        ))).unwrap();
        let toy = browser_id(1, 5, 2);
        let view = map.publish(false, icon).unwrap();
        let row = view["atoms"].as_array().unwrap().iter().find(|row| row[0] == toy).unwrap();
        assert_eq!(row[5]["an"][0]["st"][0]["v"][0], json!(["x", 12, 0]));
        assert_eq!(row[5]["x"], 12);
        map.apply(240, &hex("0202000000020000000000010000")).unwrap();
        let view = map.publish(false, icon).unwrap();
        let row = view["atoms"].as_array().unwrap().iter().find(|row| row[0] == toy).unwrap();
        assert!(row[5].get("an").is_none());
    }

    #[test]
    fn decodes_capture_a_extended_appearances_and_plane_masters() {
        let raw = include_str!("../../../tests/native/protocol-probe/captures/capture_a.jsonl");
        let frames: Vec<(u16, Vec<u8>)> = raw.lines().map(|line| {
            let v: Value = serde_json::from_str(line).unwrap();
            let k = v["kind"].as_u64().unwrap() as u16;
            let bytes = hex(v["hex"].as_str().unwrap());
            (k, bytes)
        }).collect();

        let icon = |slot: u32| -> Option<&'static str> {
            match slot {
                0 => Some("equipment.dmi"),
                _ => None,
            }
        };

        let by_name = |want: &str| -> (Appearance, Value) {
            for (k, bytes) in &frames {
                if *k != 38 { continue; }
                let mut r = Reader(bytes);
                let _id = r.id().unwrap();
                let app = Appearance::read(&mut r, false).unwrap();
                if app.name == want {
                    let sprite = app.sprite_resolved(icon(app.slot), &mut |s| icon(s));
                    return (app, sprite);
                }
            }
            panic!("missing Capture A appearance {want}");
        };

        let (af2048, s2048) = by_name("af_2048");
        assert_eq!(af2048.appearance_flags, 2048);
        assert_eq!(s2048["f"], json!(2048));

        let (bm4, sbm4) = by_name("bm_4");
        assert_eq!(bm4.blend_mode, 4);
        assert_eq!(sbm4["b"], json!(4));

        let (_, strans) = by_name("tr_nonint");
        assert_eq!(strans["tr"], json!([0.5, -0.25, 3.5, 0.25, 0.5, -1.5]));

        let (_, smt) = by_name("mt_sized");
        assert_eq!(smt["mt"], json!("<b>Hi!</b>"));
        assert_eq!(smt["mw"], json!(64));
        assert_eq!(smt["mh"], json!(48));
        assert_eq!(smt["mx"], json!(-8));
        assert_eq!(smt["my"], json!(12));

        let (_, srays) = by_name("flt_rays");
        let rays = &srays["filters"][0];
        assert_eq!(rays["type"], json!("rays"));
        assert_eq!(rays["density"], json!(12.0));
        assert!((rays["threshold"].as_f64().unwrap() - 0.4).abs() < 1e-5);
        assert_eq!(rays["factor"], json!(0.5));
        assert_eq!(rays["flags"], json!(2));

        let (_, slayers) = by_name("flt_layer_icon");
        let lf = &slayers["filters"][0];
        assert_eq!(lf["type"], json!("layer"));
        assert_eq!(lf["icon"], json!("equipment.dmi"));
        assert_eq!(lf["blend_mode"], json!(2));
        assert_eq!(lf["transform"], json!([2.0, 0.0, 0.0, 0.0, 2.0, 0.0]));

        let (_, srip) = by_name("flt_ripple");
        assert_eq!(srip["filters"][0]["radius"], json!(10.0));
        assert_eq!(srip["filters"][0]["repeat"], json!(3.0));
        assert_eq!(srip["filters"][0]["falloff"], json!(2.0));

        let (_, sbloom) = by_name("flt_bloom");
        assert_eq!(sbloom["filters"][0]["threshold"], json!("#808080"));
        assert_eq!(sbloom["filters"][0]["alpha"], json!(200));

        let (_, sall) = by_name("all_ext");
        assert_eq!(sall["rt"], json!("*all_tgt"));
        assert_eq!(sall["rs"], json!("*tgt2"));
        assert_eq!(sall["f"], json!(34));
        assert_eq!(sall["b"], json!(2));
        assert_eq!(sall["mt"], json!("All!"));

        // Every Capture A type-38 appearance and plane master parses cleanly,
        // and PLANE_MASTER objects with empty screen_loc remain publishable.
        let mut decoded_pm = 0;
        let mut map = MapView::default();
        assert!(map.apply(62, &frames[3].1).is_ok()); // geometry
        for (k, bytes) in &frames {
            if *k == 38 {
                let mut r = Reader(&bytes[4..]);
                let app = Appearance::read(&mut r, false).unwrap();
                if app.appearance_flags & 128 != 0 && app.screen_loc.is_empty() {
                    decoded_pm += 1;
                }
                assert!(map.apply(38, bytes).is_ok());
            }
        }
        assert!(decoded_pm >= 2);
    }

    #[test]
    fn decodes_capture_d_media_statpanels_flick_and_animate() {
        use std::io::Write;
        use flate2::{write::GzEncoder, Compression};

        let mut map = MapView::default();
        // #19: type 38 ProbeObj (app_id = 6), #20: type 8 ProbeObj pos (kind=2, id=0, serial=1)
        let f19 = hex("0600000050726f62654f626a000000000000666c6f6f720070000020002000000000000204000000000001ffff0000000000000000000040400000");
        let f20 = hex("01000100000000020008000700000001000000000200ffff0000010000000002000201000000000200060000000100000000020000000000000000000000000000");
        assert!(map.apply(38, &f19).is_ok());
        assert!(map.apply(8, &f20).is_ok());
        assert!(map.entity_browser_id(2, 0).is_some());
        assert_eq!(map.app_name(6).as_deref(), Some("ProbeObj"));

        // #46 type 199 pre-flick, #60/#63/#68 type 240 animate
        let f46 = hex("0200000000020006000000");
        let f60 = hex("0200000000020000000000010100060000000700000000002041010000000000010000000000");
        let f63 = hex("02000000000200000040c001030006000000070000000000204101000000000001000000000007000000090000000000a04002000000418000400000000002000000000009000000070000000000a0400100000000000000");
        let f68 = hex("020000000002000000c0c001040006000000070000000000204101000000000001000000000007000000090000000000a0400200000041800040000040c002000000000009000000070000000000a0400100000000000000070000000b0000000000c04001000000000400000000030000000000");
        for (kind, body) in [(199, &f46), (240, &f60), (240, &f63), (240, &f68)] {
            assert!(map.apply(kind, body).is_ok(), "failed frame {kind}");
        }

        // #47 state flick, #53 icon flick
        let f47 = hex("00626f6479000200000000000000000200");
        let f53 = hex("010000000002000000000200");
        assert!(matches!(dmrun_protocol::byond_media::decode_flick(&f47), Some(dmrun_protocol::byond_media::FlickTarget::State { .. })));
        assert!(matches!(dmrun_protocol::byond_media::decode_flick(&f53), Some(dmrun_protocol::byond_media::FlickTarget::Icon { .. })));

        // #40/#42/#44 statpanels resolved with MapView::app_name
        let mut st = dmrun_protocol::byond_media::StatPanelState::default();
        let w40 = hex("06010100537461747573000000030048503a002a0000c84200004e616d653a00064865726f00010000020000000002000600000002000000");
        let j40 = st.apply(&w40, |app_id| map.app_name(app_id)).unwrap();
        assert_eq!(j40["panels"][0]["lines"][2], json!(["", "ProbeObj", 3]));
        let w42 = hex("02010200537461747573004765617200010048503a002a0000be4200000000");
        assert!(st.apply(&w42, |app_id| map.app_name(app_id)).is_some());
        let w44 = hex("040101000200536c6f743a000648656c6d000000436f756e743a002a0000404001000000");
        let j44 = st.apply(&w44, |app_id| map.app_name(app_id)).unwrap();
        assert_eq!(j44["active"], json!("Gear"));

        // ResourceSession extracts static SOUND (rtype=2) alongside ICON (rtype=3).
        let root = tempfile::tempdir().unwrap();
        let mut session = crate::resources::ResourceSession::new(root.path(), "soundtest").unwrap();
        let mut table = Vec::new();
        table.extend(0xe8cbe4e0u32.to_le_bytes());
        table.push(2);
        table.extend(0x1c8cc8bau32.to_le_bytes());
        table.push(3);
        session.announce(&table).unwrap();
        let req = session.request().unwrap().unwrap();
        assert_eq!(req.len(), 8);

        let wav = include_bytes!("../../../tests/native/protocol-probe/beep.wav");
        let dmi = include_bytes!("../../../tests/native/equipment.dmi");
        let mut raw = Vec::new();
        for (rtype, id, name, payload) in [
            (2u8, 0xe8cbe4e0u32, b"beep.wav".as_slice(), wav.as_slice()),
            (3u8, 0x1c8cc8bau32, b"equipment.dmi".as_slice(), dmi.as_slice()),
        ] {
            raw.extend(((18 + name.len() + payload.len()) as u32).to_le_bytes());
            raw.extend([1, rtype]);
            raw.extend(id.to_le_bytes());
            raw.extend([0; 8]);
            raw.extend((payload.len() as u32).to_le_bytes());
            raw.extend(name);
            raw.push(0);
            raw.extend(payload);
        }
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&raw).unwrap();
        let gzip = enc.finish().unwrap();
        let mut offer: Vec<u8> = [0x11223344u32, u32::MAX, 0, 2]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        offer.push(1);
        offer.extend((raw.len() as u32).to_le_bytes());
        offer.extend(b"\x0aresources\0##action=load_rsc\0\x01");
        offer.extend((gzip.len() as u32).to_le_bytes());
        assert!(matches!(session.receive(&offer).unwrap(), crate::resources::TransferStep::Ack(_)));
        let mut chunk: Vec<u8> = [0x11223344u32, u32::MAX, 1, 2, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        chunk.extend(&gzip);
        assert_eq!(session.receive(&chunk).unwrap(), crate::resources::TransferStep::Complete);
        assert!(session.sound_path(0).is_some_and(|p| p.ends_with(".wav")));
        assert!(session.icon_path(0).is_none());
        assert!(session.icon_path(1).is_some_and(|p| p.ends_with(".dmi")));
        assert!(session.sound_path(1).is_none());
    }

    fn build_appearance(
        id: u32,
        name: &str,
        desc: &str,
        state: &str,
        maptext: &str,
        flags: u8,
        fixed0: u8,
        cursors: &[(u8, Option<u32>)],
    ) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&id.to_le_bytes());
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        b.extend_from_slice(desc.as_bytes());
        b.push(0);
        b.extend_from_slice(&0u32.to_le_bytes()); // icon slot 0
        b.extend_from_slice(state.as_bytes());
        b.push(0);
        b.extend_from_slice(b"a\0"); // glyph
        b.extend_from_slice(maptext.as_bytes());
        b.push(0);
        b.extend_from_slice(&32u16.to_le_bytes());
        b.extend_from_slice(&32u16.to_le_bytes());
        b.extend_from_slice(&0i16.to_le_bytes());
        b.extend_from_slice(&0i16.to_le_bytes());
        b.push(2); // dir
        b.push(flags);
        b.push(fixed0);
        b.extend_from_slice(&0u16.to_le_bytes()); // fixed12
        assert_eq!(cursors.len(), 3);
        for &(shape, app_id) in cursors {
            b.push(shape);
            if shape == 2 {
                b.extend_from_slice(&app_id.unwrap().to_le_bytes());
            }
        }
        b.extend_from_slice(&[255, 255, 0, 0]);
        b.extend_from_slice(&0u16.to_le_bytes()); // verbs
        b.extend_from_slice(&0u16.to_le_bytes()); // overlays
        b.extend_from_slice(&0u16.to_le_bytes()); // underlays
        b.extend_from_slice(&3.0f32.to_le_bytes()); // layer
        b.push(0); // screen_loc
        b.push(0); // ext
        b
    }

    #[test]
    fn stacked_pile_next_chain_renders_all_items_bottom_to_top_and_breaks_cycles() {
        let mut map = hello();
        // Spawn a 5-item pile on tile (4,4) (0-based [3,3,0]) where wire IDs are NOT
        // in bottom-to-top order: bottom=104 -> 101 -> 103 -> 100 -> 102 (top=0xffff).
        let chain: &[(u32, u32)] = &[
            (104, 101),
            (101, 103),
            (103, 100),
            (100, 102),
            (102, 0xffff),
        ];
        // Also add a nullspace object [0xffff, 0xffff, 0xffff] that must NOT render.
        let mut frame = vec![1u8]; // header flags
        frame.push(0); // section 0: removed
        frame.push((chain.len() + 1) as u8); // section 1: pos
        for &(id, _) in chain {
            frame.extend_from_slice(&id.to_le_bytes());
            frame.extend_from_slice(&1u16.to_le_bytes());
            frame.extend_from_slice(&3u16.to_le_bytes());
            frame.extend_from_slice(&3u16.to_le_bytes());
            frame.extend_from_slice(&0u16.to_le_bytes());
        }
        frame.extend_from_slice(&999u32.to_le_bytes());
        frame.extend_from_slice(&1u16.to_le_bytes());
        frame.extend_from_slice(&[0xff; 6]);

        frame.push((chain.len() + 1) as u8); // section 2: next pointer
        for &(id, next) in chain {
            frame.extend_from_slice(&id.to_le_bytes());
            frame.extend_from_slice(&1u16.to_le_bytes());
            frame.extend_from_slice(&next.to_le_bytes());
        }
        frame.extend_from_slice(&999u32.to_le_bytes());
        frame.extend_from_slice(&1u16.to_le_bytes());
        frame.extend_from_slice(&0xffffu32.to_le_bytes());

        frame.push(0); // section 3: dir
        frame.push((chain.len() + 1) as u8); // section 4: appearance
        for &(id, _) in chain {
            frame.extend_from_slice(&id.to_le_bytes());
            frame.extend_from_slice(&1u16.to_le_bytes());
            frame.extend_from_slice(&8u32.to_le_bytes()); // TOY
        }
        frame.extend_from_slice(&999u32.to_le_bytes());
        frame.extend_from_slice(&1u16.to_le_bytes());
        frame.extend_from_slice(&8u32.to_le_bytes());
        frame.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // sections 5..9 + more=0
        map.apply(8, &frame).unwrap();

        let view = map.publish(false, icon).unwrap();
        let atoms = view["atoms"].as_array().unwrap();
        let pile_ids: Vec<u32> = atoms
            .iter()
            .filter(|r| r[1] == 4 && r[2] == 4 && r[3] == 1)
            .map(|r| r[0].as_u64().unwrap() as u32)
            .collect();
        assert_eq!(pile_ids, vec![104, 101, 103, 100, 102]);
        assert!(!atoms.iter().any(|r| r[0].as_u64().unwrap() as u32 == 999));

        // Corrupt the pile into a cycle (102 -> 104) and confirm graceful termination with all 5 items.
        let mut cyc = vec![1, 0, 0, 1];
        cyc.extend_from_slice(&102u32.to_le_bytes());
        cyc.extend_from_slice(&1u16.to_le_bytes());
        cyc.extend_from_slice(&104u32.to_le_bytes());
        cyc.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
        map.apply(8, &cyc).unwrap();
        let view = map.publish(false, icon).unwrap();
        let cyc_ids: Vec<u32> = view["atoms"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r[1] == 4 && r[2] == 4 && r[3] == 1)
            .map(|r| r[0].as_u64().unwrap() as u32)
            .collect();
        assert_eq!(cyc_ids.len(), 5);

        // Opaque entity buried under another entity (loc != 0xffff) must still block LOS!
        let mut map2 = MapView::default();
        for app in [FLOOR, WALL, TOY] {
            map2.apply(38, &hex(app)).unwrap();
        }
        map2.geometry = Some(Geometry { world: [5, 1], buffer: [5, 1], radius: [4, 0] });
        map2.grid = Some(Grid {
            origin: [0, 0, 0], width: 5, cells: vec![2, 2, 2, 2, 2],
            areas: vec![None; 5], pending_areas: Vec::new(),
        });
        map2.camera = Some([0, 0]);
        // Entity 10 is opaque (WALL=0) at (1,0) buried beneath entity 11 (TOY=8, non-opaque).
        map2.entities.insert((1, 10), Entity {
            serial: 1, pos: Some([1, 0, 0]), loc: Some(11), app: Some(0), ..Default::default()
        });
        map2.entities.insert((1, 11), Entity {
            serial: 1, pos: Some([1, 0, 0]), loc: Some(0xffff), app: Some(8), ..Default::default()
        });
        map2.resources_changed();
        let view2 = map2.publish(false, icon).unwrap();
        // Turfs at x=3,4,5 (1-based) are occluded behind opaque buried entity at x=2!
        let visible_xs: Vec<u64> = view2["atoms"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r[3] == 0)
            .map(|r| r[1].as_u64().unwrap())
            .collect();
        assert_eq!(visible_xs, vec![1, 2]);
    }

    #[test]
    fn type38_parses_three_cursor_slots_true_mouse_opacity_and_long_strings() {
        let mut map = MapView::default();
        // All cursor shapes: MOUSE_HAND_POINTER (7), MOUSE_CROSSHAIRS_POINTER (6),
        // MOUSE_DRAG_POINTER (3), MOUSE_DROP_POINTER (4), MOUSE_ICON_POINTER (2) with 4-byte ID,
        // and MOUSE_INACTIVE_POINTER (0) in slot 2 without corrupting mouse_opacity!
        let cases: &[(u32, u8, u8, [(u8, Option<u32>); 3])] = &[
            (100, 0x00, 1, [(7, None), (0, None), (1, None)]),           // hand pointer
            (101, 0x00, 1, [(6, None), (3, None), (4, None)]),           // crosshairs + drag + drop
            (102, 0x00, 1, [(0, None), (2, Some(777)), (0, None)]),      // [0, 2, 0] + mouse_opacity=1!
            (103, 0x10, 2, [(2, Some(888)), (2, Some(889)), (2, Some(890))]), // 3 icon pointers + opacity=2
            (104, 0x30, 0, [(5, None), (1, None), (1, None)]),           // arrow + mouse_opacity=0
        ];
        for &(id, fixed0, expected_mouse, cursors) in cases {
            let body = build_appearance(id, "crate", "", "crate", "", 4, fixed0, &cursors);
            map.apply(38, &body).unwrap();
            let app = &map.apps[&id];
            assert_eq!(app.mouse, expected_mouse, "case {id}");
            assert_eq!(app.cursor_apps, cursors.map(|(_, cid)| cid), "case {id}");
        }

        // Long description & maptext (> 4096 bytes, e.g., Chinese paper / flavor text) must succeed.
        let long_desc = "纸张内容测试".repeat(1000); // 18,000 UTF-8 bytes
        let long_maptext = "地图文本".repeat(600); // 7,200 UTF-8 bytes
        assert!(long_desc.len() > 4096 && long_maptext.len() > 4096);
        let body = build_appearance(105, "paper", &long_desc, "paper", &long_maptext, 4, 0, &[(0, None), (0, None), (1, None)]);
        map.apply(38, &body).unwrap();
        assert_eq!(map.apps[&105].maptext, long_maptext);
    }

    #[test]
    fn accepts_even_viewports_type7_more_flag_harmless_opcodes_and_eye_pixel() {
        let mut map = hello();
        // Even viewport 16x16 and 20x16 in Type 62 (Geometry).
        for (vw, vh, rx, ry) in [(16u16, 16u16, 8u16, 8u16), (20, 16, 10, 8)] {
            let mut geo = Vec::new();
            for v in [64u16, 64, vw + 4, vh + 4, vw + 2, vh + 2, vw, vh, 2, 2, 2, 2] {
                geo.extend_from_slice(&v.to_le_bytes());
            }
            map.apply(62, &geo).unwrap();
            assert_eq!(map.geometry.unwrap().radius, [rx, ry]);
        }

        // Restore hello world, test harmless opcodes, Type-7 more=1, and client.pixel_x/y.
        let mut map = hello();
        for opcode in [10u16, 18, 36, 50, 66] {
            map.apply(opcode, &[0xde, 0xad, 0xbe, 0xef]).unwrap();
        }
        let initial = map.publish(true, icon).unwrap();
        assert!(initial.get("eyePixel").is_none());

        // Type-7 with extra & 0x30 (eye pixel x=12, y=-8, w=4, z=2 -> eyePixel=[16, -6]) and trailing more=1!
        let mut mob_frame = vec![0x81, 0x30];
        for v in [12i16, -8, 12, -8, 4, 2] {
            mob_frame.extend_from_slice(&v.to_le_bytes());
        }
        mob_frame.extend_from_slice(&[0; 10]); // 10 empty sections
        mob_frame.push(1); // more == 1 on Type-7 mob frame!
        map.apply(7, &mob_frame).unwrap();
        let delta = map.publish(true, icon).unwrap();
        assert_eq!(delta["eyePixel"], json!([16, -6]));

        // Reset client.pixel_x/y/w/z back to 0 -> omits eyePixel cleanly.
        let mut reset_frame = vec![0x81, 0x30];
        for v in [0i16; 6] {
            reset_frame.extend_from_slice(&v.to_le_bytes());
        }
        reset_frame.extend_from_slice(&[0; 10]);
        reset_frame.push(0);
        map.apply(7, &reset_frame).unwrap();
        let delta2 = map.publish(true, icon).unwrap();
        assert!(delta2.get("eyePixel").is_none());
    }

    #[test]
    fn appearance_and_entity_caches_evict_unreferenced_entries_before_failing() {
        let mut map = hello();
        let live_turf_app = map.grid.as_ref().unwrap().cells[0];
        let live_entity_app = map.entities.values().next().unwrap().app.unwrap();
        let base_count = map.apps.len();
        // Insert unreferenced dummy appearances.
        let sample = build_appearance(900_000, "stale", "", "stale", "", 4, 0, &[(0, None), (0, None), (1, None)]);
        for id in 900_000..900_050 {
            let mut r = Reader(&sample[4..]);
            map.apps.insert(id, Appearance::read(&mut r, false).unwrap());
        }
        assert_eq!(map.apps.len(), base_count + 50);
        map.sweep_apps();
        // Stale unreferenced appearances are evicted while live turf/entity appearances survive!
        assert!(!map.apps.contains_key(&900_000));
        assert!(map.apps.contains_key(&live_turf_app));
        assert!(map.apps.contains_key(&live_entity_app));

        // Nullspace / off-z entities are pruned by prune_offmap_entities while on-map entities survive!
        let on_map_count = map.entities.len();
        for id in 50_000..50_020 {
            map.entities.insert((1, id), Entity {
                serial: 1,
                pos: Some([0xffff, 0xffff, 0xffff]),
                loc: Some(0xffff),
                app: Some(live_entity_app),
                ..Default::default()
            });
        }
        assert_eq!(map.entities.len(), on_map_count + 20);
        map.prune_offmap_entities();
        assert_eq!(map.entities.len(), on_map_count);
    }

    #[test]
    fn los_cache_hits_when_unchanged_and_recomputes_on_opacity_change() {
        let mut map = hello();
        let _ = map.publish(true, icon).unwrap();
        let gen0 = map.opacity_gen;
        assert!(map.los_cache.is_some());
        // Non-opaque entity movement must NOT bump opacity_gen.
        let update = hex("01000101000000040007000300000001010000000400ffff00000000000000000000");
        map.apply(7, &update).unwrap();
        assert_eq!(map.opacity_gen, gen0);
        let _ = map.publish(true, icon).unwrap();
        assert_eq!(map.los_cache.as_ref().unwrap().key.opacity_gen, gen0);

        // Changing a non-opaque floor turf (cell 0x10) to opaque void (0) via Type 241 MUST bump opacity_gen.
        map.apply(241, &hex("0100100000000000000000000000")).unwrap();
        assert_ne!(map.opacity_gen, gen0);
        let gen1 = map.opacity_gen;

        // Patching an opaque turf (cell 0x35) to another opaque value (0) does NOT change opacity_gen.
        map.apply(241, &hex("0100350000000000000000000000")).unwrap();
        assert_eq!(map.opacity_gen, gen1);
    }

    #[test]
    fn map_view_prunes_stale_offmap_entities_and_reuses_layer_leaf_cache() {
        let mut map = hello();
        map.geometry = Some(Geometry { world: [100, 100], buffer: [15, 15], radius: [7, 7] });
        map.grid = Some(Grid {
            origin: [43, 43, 0],
            width: 15,
            cells: vec![2; 15 * 15],
            areas: vec![None; 15 * 15],
            pending_areas: Vec::new(),
        });
        map.camera = Some([50, 50]);
        for h in 0..70u32 {
            map.entities.insert((2, 1000 + h), Entity {
                serial: 1,
                pos: Some([45 + (h % 11) as u16, 45 + (h / 11) as u16, 0]),
                loc: Some(0xffff),
                app: Some(8),
                ..Default::default()
            });
        }
        for off in 0..900u32 {
            map.entities.insert((1, 10_000 + off), Entity {
                serial: 1,
                pos: Some([0xffff, 0xffff, 0xffff]),
                loc: Some(0xffff),
                app: Some(8),
                ..Default::default()
            });
        }
        map.resources_changed();
        let snap = map.publish(false, icon).unwrap();
        assert!(
            map.entities.len() < 100,
            "stale off-map entities must auto-prune once >50% of table is off-map (left {})",
            map.entities.len()
        );
        // All 70 visible on-map entities + 15x15 turfs remain present in the published snapshot.
        let atoms = snap["atoms"].as_array().unwrap();
        assert!(atoms.len() >= 70 + 15 * 15, "got {} atoms", atoms.len());
    }

    #[test]
    fn new_non_opaque_entity_spawn_preserves_los_cache_while_opaque_invalidates() {
        let mut map = hello();
        let _ = map.publish(true, icon).unwrap();
        let non_opaque_app = *map.apps.iter().find(|(_, a)| !a.opaque).unwrap().0;
        let opaque_app = *map.apps.iter().find(|(_, a)| a.opaque).unwrap().0;

        let build_type8_spawn = |id: u32, pos: [u16; 3], app: u32| -> Vec<u8> {
            let mut b = vec![1u8]; // header flags = 1 (no scroll change)
            b.push(0); // section 0: removed = 0
            b.push(1); // section 1: position = 1
            b.extend_from_slice(&id.to_le_bytes());
            b.extend_from_slice(&1u16.to_le_bytes()); // serial
            for coord in pos {
                b.extend_from_slice(&coord.to_le_bytes());
            }
            b.push(0); // section 2: next = 0
            b.push(0); // section 3: dir = 0
            b.push(1); // section 4: appearance = 1
            b.extend_from_slice(&id.to_le_bytes());
            b.extend_from_slice(&1u16.to_le_bytes());
            b.extend_from_slice(&app.to_le_bytes());
            b.extend_from_slice(&[0; 5]); // sections 5..9 = 0
            b.push(0); // more = 0
            b
        };

        let gen0 = map.opacity_gen;
        // Spawning a brand-new non-opaque entity (Section 1 + Section 4 in the same frame) must NOT bump opacity_gen.
        map.apply(8, &build_type8_spawn(7001, [7, 3, 0], non_opaque_app)).unwrap();
        assert_eq!(map.opacity_gen, gen0, "non-opaque entity spawn must preserve LOS cache");

        // Spawning a brand-new opaque entity MUST bump opacity_gen.
        map.apply(8, &build_type8_spawn(7002, [7, 4, 0], opaque_app)).unwrap();
        assert_ne!(map.opacity_gen, gen0, "opaque entity spawn must invalidate LOS cache");
    }
}

#[cfg(test)]
#[path = "../../../tests/native/reverse-equipment/view_tests.rs"]
pub mod equipment_tests;
