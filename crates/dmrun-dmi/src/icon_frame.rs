//! Pure DMI frame selection, cropping, metadata export, and raw RGBA export
//! shared between DMRun's HTTP server and `dmrun-bridge`.

use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use dmrun_core::cached_file::CachedFile;
use lodepng::{Bitmap, RGBA};
use sha2::{Digest as _, Sha256};

use crate::dmi::{Dir, Metadata, MAX_DMI_SPRITES, MAX_PNG_BYTES};
use crate::icons::dir_index;

const ATLAS_CACHE_CAP: usize = 24;
const TILE_CACHE_CAP: usize = 512;
const TILE_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

type TileKey = (PathBuf, Option<SystemTime>, u64, usize);

struct Atlas {
    modified: Option<SystemTime>,
    size: u64,
    pixels: Bitmap<RGBA>,
    meta: Metadata,
}

#[derive(Clone)]
pub struct CachedTile {
    pub bytes: Arc<[u8]>,
    pub version: Arc<str>,
}

pub struct TileCache {
    entries: lru::LruCache<TileKey, CachedTile>,
    bytes: usize,
    limit: usize,
}

impl TileCache {
    pub fn new(entries: usize, limit: usize) -> Self {
        Self {
            entries: lru::LruCache::new(NonZeroUsize::new(entries.max(1)).unwrap()),
            bytes: 0,
            limit,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn get(&mut self, key: &TileKey) -> Option<CachedTile> {
        self.entries.get(key).cloned()
    }

    pub fn insert(&mut self, key: TileKey, tile: CachedTile) {
        let len = tile.bytes.len();
        if len > self.limit {
            return;
        }
        if let Some(previous) = self.entries.pop(&key) {
            self.bytes -= previous.bytes.len();
        }
        while self.bytes + len > self.limit || self.entries.len() == self.entries.cap().get() {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                break;
            };
            self.bytes -= evicted.bytes.len();
        }
        self.bytes += len;
        self.entries.put(key, tile);
    }
}

pub struct FrameCache {
    atlases: lru::LruCache<PathBuf, Arc<Atlas>>,
    tiles: TileCache,
}

impl Default for FrameCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameCache {
    pub fn new() -> Self {
        Self {
            atlases: lru::LruCache::new(NonZeroUsize::new(ATLAS_CACHE_CAP).unwrap()),
            tiles: TileCache::new(TILE_CACHE_CAP, TILE_CACHE_MAX_BYTES),
        }
    }

    pub fn atlas_count(&self) -> usize {
        self.atlases.len()
    }

    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }
}

/// Percent-decode a URL query/path segment (preserving literal `+`).
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = s
                .get(i + 1..i + 3)
                .filter(|hex| hex.bytes().all(|c| c.is_ascii_hexdigit()))
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, key: &str) -> String {
    query
        .split('&')
        .find_map(|part| {
            let (k, v) = part.split_once('=')?;
            (k == key).then(|| dmrun_core::encoding::url_decode(v))
        })
        .unwrap_or_default()
}

/// Some TGUI retry helpers (e.g. `tgui-core/Image.js`) append `?attempt=N` onto
/// URLs that already have a query string, yielding `frame=1?attempt=0`. Treat
/// any stray `?` inside the query string as a `&` separator.
pub fn sanitize_query(query: &str) -> Cow<'_, str> {
    if query.contains('?') {
        Cow::Owned(query.replace('?', "&"))
    } else {
        Cow::Borrowed(query)
    }
}

/// Whether the URL query contains DMI frame selection parameters.
pub fn selects_icon_frame(url: &str) -> bool {
    url.split_once('?').is_some_and(|(_, query)| {
        query.split(['&', '?']).any(|part| {
            let key = part.split_once('=').map_or(part, |(key, _)| key);
            matches!(
                percent_decode(key).to_ascii_lowercase().as_str(),
                "frame" | "dir" | "width" | "height" | "w" | "h" | "state" | "movement"
            )
        })
    })
}

/// Resolve the zero-based DMI tile index selected by a browser query string.
pub fn frame_index(meta: &Metadata, query: &str) -> Option<usize> {
    let query = sanitize_query(query);
    let query = query.as_ref();
    let name = query
        .split('&')
        .find_map(|part| part.strip_prefix("state="))
        .map(percent_decode);
    let parameter = |key| {
        query
            .split('&')
            .map(|part| part.split_once('=').unwrap_or((part, "")))
            .find_map(|(name, value)| (name == key).then(|| percent_decode(value)))
    };
    let frame = match parameter("frame") {
        Some(raw) => {
            let frame = raw.parse::<usize>().ok()?.checked_sub(1)?;
            if frame >= MAX_DMI_SPRITES {
                return None;
            }
            frame
        }
        None => 0,
    };
    let dir = match parameter("dir") {
        Some(raw) => Dir::from_int(raw.parse().ok()?)?.to_int(),
        None => 2,
    };
    let moving = matches!(query_param(query, "movement").as_str(), "true" | "1");
    let Some(first) = meta.states.first() else {
        return (name.as_deref().unwrap_or_default().is_empty() && frame == 0).then_some(0);
    };
    let state = match name {
        None => first,
        Some(name) => {
            let state = meta
                .states
                .iter()
                .find(|s| s.name == name && s.movement == moving)
                .or_else(|| meta.states.iter().find(|s| s.name == name && !s.movement));
            // DreamSeeker returns the first tile for a missing name, even
            // when dir and frame would select another tile of the first state.
            let Some(state) = state else { return Some(0) };
            state
        }
    };
    if frame >= state.frames.count() {
        return None;
    }
    let dirs = state.dirs.count();
    let face = dir_index(dir);
    state
        .offset
        .checked_add(frame.checked_mul(dirs)?)?
        .checked_add(if face < dirs { face } else { 0 })
}

impl Atlas {
    fn encode_frame(&self, index: usize) -> Option<Vec<u8>> {
        let (w, h) = (self.meta.width as usize, self.meta.height as usize);
        let cols = self.pixels.width.checked_div(w)?;
        let x = index.checked_rem(cols)?.checked_mul(w)?;
        let y = index.checked_div(cols)?.checked_mul(h)?;
        if h == 0 || y.checked_add(h)? > self.pixels.height {
            return None;
        }
        let mut tile = Vec::with_capacity(w.checked_mul(h)?);
        for row in y..y + h {
            let offset = row.checked_mul(self.pixels.width)?.checked_add(x)?;
            tile.extend_from_slice(self.pixels.buffer.get(offset..offset.checked_add(w)?)?);
        }
        lodepng::encode32(&tile, w, h).ok()
    }
}

fn short_digest(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
    )
}

/// Crop and PNG-encode the DMI tile selected by `query`, with bounded LRU caching.
pub fn render_frame(cache: &Mutex<FrameCache>, path: &Path, query: &str) -> Option<CachedTile> {
    let info = path.metadata().ok()?;
    let modified = info.modified().ok();
    let size = info.len();

    let atlas = if modified.is_some() {
        let mut guard = cache.lock().unwrap();
        guard
            .atlases
            .get(path)
            .filter(|a| a.modified == modified && a.size == size)
            .cloned()
    } else {
        None
    };

    let atlas = match atlas {
        Some(atlas) => atlas,
        None => {
            let bytes = CachedFile::from(path.to_owned())
                .read_vec(MAX_PNG_BYTES)
                .ok()?;
            let (pixels, meta) = Metadata::from_bytes(&bytes).ok()?;
            let atlas = Arc::new(Atlas {
                modified,
                size,
                pixels,
                meta,
            });
            if modified.is_some() {
                cache
                    .lock()
                    .unwrap()
                    .atlases
                    .put(path.to_owned(), Arc::clone(&atlas));
            }
            atlas
        }
    };

    let index = frame_index(&atlas.meta, query)?;
    let tile_key = (path.to_owned(), modified, size, index);
    if modified.is_some() {
        if let Some(tile) = cache.lock().unwrap().tiles.get(&tile_key) {
            return Some(tile);
        }
    }

    let png = atlas.encode_frame(index)?;
    let version: Arc<str> = short_digest(&png).into();
    let tile = CachedTile {
        bytes: png.into(),
        version,
    };
    if modified.is_some() {
        cache.lock().unwrap().tiles.insert(tile_key, tile.clone());
    }
    Some(tile)
}

/// Export a DMI/PNG's browser `/meta/*` JSON descriptor.
pub fn dmi_meta_bytes(bytes: &[u8]) -> anyhow::Result<String> {
    let (width, _, meta) = Metadata::inspect(bytes)?;
    let mut states = serde_json::Map::new();
    for st in &meta.states {
        if states
            .get(&st.name)
            .is_some_and(|state: &serde_json::Value| st.movement || state["movement"] == false)
        {
            continue;
        }
        let frames = st.frames.count();
        let delays: Vec<f32> = (0..frames).map(|i| st.frames.delay(i)).collect();
        states.insert(
            st.name.clone(),
            serde_json::json!({
                "o": st.offset,
                "d": st.dirs.count(),
                "f": frames,
                "delays": delays,
                "loop": st.loop_,
                "rewind": st.rewind,
                "movement": st.movement,
            }),
        );
    }
    if states.is_empty() {
        states.insert(
            String::new(),
            serde_json::json!({
                "o": 0,
                "d": 1,
                "f": 1,
                "delays": [],
                "loop": 0,
                "rewind": false,
                "movement": false,
            }),
        );
    }
    Ok(serde_json::json!({
        "w": meta.width,
        "h": meta.height,
        "cols": width as u32 / meta.width,
        "states": states,
    })
    .to_string())
}

/// Export a DMI/PNG's browser `/rgba/*` wire format (`[w u32 LE][h u32 LE][RGBA...]`).
pub fn raw_rgba_bytes(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let (bitmap, _) = Metadata::from_bytes(bytes)?;
    let mut data = Vec::with_capacity(8 + bitmap.buffer.len() * 4);
    data.extend_from_slice(&(bitmap.width as u32).to_le_bytes());
    data.extend_from_slice(&(bitmap.height as u32).to_le_bytes());
    for pixel in bitmap.buffer {
        data.extend_from_slice(&[pixel.r, pixel.g, pixel.b, pixel.a]);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_webview_state_selection() {
        let named = "# BEGIN DMI\nversion = 4.0\nstate = \"one\"\n\tdirs = 4\n\tframes = 2\n";
        for second_name in ["two", ""] {
            let description =
                format!("{named}state = \"{second_name}\"\n\tdirs = 1\n\tframes = 1\n# END DMI\n");
            let meta = Metadata::meta_from_str(&description).unwrap();
            assert_eq!(frame_index(&meta, "dir=4&frame=2"), Some(6));
            assert_eq!(frame_index(&meta, "state=one&dir=4&frame=2"), Some(6));
            assert_eq!(
                frame_index(&meta, "state=one&dir=4&frame=2?attempt=0"),
                Some(6)
            );
            assert_eq!(frame_index(&meta, "state=absent&dir=4&frame=2"), Some(0));
            let expected_empty = if second_name.is_empty() { 8 } else { 0 };
            assert_eq!(frame_index(&meta, "state="), Some(expected_empty));
        }
    }

    #[test]
    fn selects_icon_frame_recognizes_frame_queries() {
        assert!(selects_icon_frame("/rgba/Icon.PNG?frame=-1"));
        assert!(selects_icon_frame("/meta/Icon.PNG?Dir=32"));
        assert!(selects_icon_frame("/rgba/Icon.PNG?%77idth=0"));
        assert!(!selects_icon_frame("/rgba/Icon.PNG?v=5"));
    }
}
