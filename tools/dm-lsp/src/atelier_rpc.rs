//! Native Rust DMI/DMM inspection, rendering, full-icon DMM scene resolution,
//! and lossless editing helpers for `dmrun-lsp`.
//!
//! Backed directly by `dmrun-atelier` (`dmi_codec`, `dmm_inspector`, `sprite_batch`,
//! `gags_preview`), `dmrun-lang` (`ObjectTree`), and `lodepng`, enabling standalone IDE
//! DMI editing, inline hover sprite previews, icon_state validation/completion, and
//! World-Builder-grade full-icon DMM map rendering with zero external tools.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::{anyhow, ensure, Context, Result};
use dm::ast::{Expression, Follow, StringLiteral, Term, UnaryOp};
use dm::constants::Constant;
use dm::objtree::{ObjectTree, VarValue};
use dmrun_atelier::base64;
use dmrun_atelier::dmi_codec::{
    inspect_dmi_bytes, write_dmi_bytes, DmiMetaResponse, DmiSaveResult, DmiStateDto,
};
use dmrun_atelier::dmm_inspector::{
    inspect_parsed_tile, parse_dmm_file, search_parsed_dmm, summarize_parsed_dmm,
    DmmSearchResponse, DmmSummaryResponse, DmmTileResponse, DmmVarDto, MinimapLegendItem,
    ParsedDmm,
};
use dmrun_atelier::gags_preview::{list_gags_configs, render_gags_preview, GagsRenderRequest};
use dmrun_atelier::sprite_batch::{
    load_dmi_bundle, DmiBundleBatchItem, DmiBundleBatchResponse, SpriteResolveItemRequest,
    SpriteResolveItemResult, SpriteResolveResponse,
};
use dmrun_atelier::{list_files_by_ext, FileEntry};
use lodepng::{Encoder, RGBA};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::workspace::{discover_dme, normalize_path, WorkspaceIndex};

const MAX_BUNDLE_BATCH: usize = 32;
const MAX_SPRITE_RESOLVE_BATCH: usize = 64;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DmiStatePreview {
    pub path: String,
    pub state: String,
    pub width: u32,
    pub height: u32,
    pub dirs: u32,
    pub frames: u32,
    pub delays: Vec<f32>,
    pub rewind: bool,
    pub movement: bool,
    pub loop_count: i32,
    pub data_uri: String,
    pub total_states: usize,
}

/// Visual metadata resolved for one placed prefab inside a DMM tile dictionary key
/// (combining `ObjectTree` type defaults with the DMM entry's own variable overrides).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DmmScenePrefab {
    pub path: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_icon_state: Option<String>,
    pub dir: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub alpha: u8,
    pub layer: f32,
    pub plane: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub pixel_x: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub pixel_y: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub pixel_w: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub pixel_z: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub invisibility: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gags_config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gags_colors: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vars: Vec<DmmVarDto>,
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DmmSceneKey {
    pub key: String,
    pub prefabs: Vec<DmmScenePrefab>,
}

/// Complete World-Builder-style scene payload for one Z-level of a `.dmm` map.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DmmSceneResponse {
    pub path: String,
    pub z_level: i32,
    pub width: u32,
    pub height: u32,
    pub z_levels: Vec<i32>,
    pub total_keys: usize,
    pub areas: usize,
    pub unique_areas: usize,
    pub turfs: usize,
    pub objs: usize,
    pub mobs: usize,
    pub tile_size: u32,
    pub minimap_width: u32,
    pub minimap_height: u32,
    pub scale: u32,
    pub minimap_png_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_center: Option<[u32; 2]>,
    pub legend: Vec<MinimapLegendItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dme_path: Option<String>,
    pub asset_root: String,
    pub resolved_types: usize,
    pub total_types: usize,
    /// Ordered tile dictionary entries referenced on this Z-level.
    pub keys: Vec<DmmSceneKey>,
    /// Row-major grid of length `width * height` indexed by `(y - 1) * width + (x - 1)`
    /// (BYOND coordinates: y=1 is south/bottom, y=height is north/top). `-1` means empty.
    pub grid: Vec<i32>,
    /// Deduplicated `.dmi` / `.png` asset paths relative to `asset_root`, sorted by frequency desc.
    pub dmi_paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<SystemTime>,
    len: u64,
}

struct CachedDmiMeta {
    stamp: Option<FileStamp>,
    meta: DmiMetaResponse,
}

struct CachedParsedDmm {
    stamp: Option<FileStamp>,
    parsed: Arc<ParsedDmm>,
}

struct CachedStandaloneIndex {
    stamp: Option<FileStamp>,
    index: Arc<WorkspaceIndex>,
}

static DMI_META_CACHE: Mutex<Option<HashMap<PathBuf, CachedDmiMeta>>> = Mutex::new(None);
static DMM_PARSE_CACHE: Mutex<Option<HashMap<PathBuf, CachedParsedDmm>>> = Mutex::new(None);
static SCENE_INDEX_CACHE: Mutex<Option<HashMap<PathBuf, CachedStandaloneIndex>>> = Mutex::new(None);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let md = fs::metadata(path).ok()?;
    Some(FileStamp {
        mtime: md.modified().ok(),
        len: md.len(),
    })
}

/// Cached DMI metadata reader keyed by normalized path, mtime, and file length.
pub fn cached_inspect_dmi(path: &Path) -> Result<DmiMetaResponse> {
    let norm = normalize_path(path);
    let stamp = file_stamp(&norm);
    {
        let mut guard = DMI_META_CACHE.lock().unwrap();
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(entry) = map.get(&norm) {
            if entry.stamp == stamp && stamp.is_some() {
                return Ok(entry.meta.clone());
            }
        }
    }

    let bytes = fs::read(&norm)
        .with_context(|| format!("failed to read DMI file '{}'", norm.display()))?;
    let rel = norm
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("icon.dmi");
    let meta = inspect_dmi_bytes(&bytes, rel)?;

    let mut guard = DMI_META_CACHE.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() > 2048 {
        map.clear();
    }
    map.insert(
        norm,
        CachedDmiMeta {
            stamp,
            meta: meta.clone(),
        },
    );
    Ok(meta)
}

/// Cached DMM parser keyed by normalized path, mtime, and length.
pub fn cached_parse_dmm(path: &Path) -> Result<Arc<ParsedDmm>> {
    let norm = normalize_path(path);
    let stamp = file_stamp(&norm);
    {
        let mut guard = DMM_PARSE_CACHE.lock().unwrap();
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(entry) = map.get(&norm) {
            if entry.stamp == stamp && stamp.is_some() {
                return Ok(Arc::clone(&entry.parsed));
            }
        }
    }

    let parsed = Arc::new(parse_dmm_file(&norm)?);
    let mut guard = DMM_PARSE_CACHE.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() > 16 {
        map.clear();
    }
    map.insert(
        norm,
        CachedParsedDmm {
            stamp,
            parsed: Arc::clone(&parsed),
        },
    );
    Ok(parsed)
}

fn cached_standalone_workspace_index(dme_path: &Path) -> Option<Arc<WorkspaceIndex>> {
    let norm = normalize_path(dme_path);
    let stamp = file_stamp(&norm);
    {
        let mut guard = SCENE_INDEX_CACHE.lock().unwrap();
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(entry) = map.get(&norm) {
            if entry.stamp == stamp && stamp.is_some() {
                return Some(Arc::clone(&entry.index));
            }
        }
    }

    let idx = Arc::new(WorkspaceIndex::build(&norm, &[], &HashMap::new()).ok()?);
    let mut guard = SCENE_INDEX_CACHE.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() > 4 {
        map.clear();
    }
    map.insert(
        norm,
        CachedStandaloneIndex {
            stamp,
            index: Arc::clone(&idx),
        },
    );
    Some(idx)
}

/// Inspect a `.dmi` file on disk and return `{ meta, png_base64 }` for the VS Code DMI editor.
pub fn inspect_dmi_full(path: &Path) -> Result<Value> {
    let bytes = fs::read(path)
        .with_context(|| format!("failed to read DMI file '{}'", path.display()))?;
    let display_path = path.display().to_string();
    let meta = inspect_dmi_bytes(&bytes, &display_path)?;
    let png_base64 = base64::encode(&bytes);
    Ok(json!({
        "meta": meta,
        "png_base64": png_base64,
        "size_bytes": bytes.len(),
    }))
}

/// Render a single crisp nearest-neighbor upscaled PNG data URI for a state (or first state).
pub fn render_dmi_state_preview(
    path: &Path,
    state_name: Option<&str>,
    dir_idx: u32,
    frame_idx: u32,
    requested_scale: Option<u32>,
) -> Result<DmiStatePreview> {
    let bytes = fs::read(path)
        .with_context(|| format!("failed to read DMI file '{}'", path.display()))?;
    let display_path = path.display().to_string();
    let meta = inspect_dmi_bytes(&bytes, &display_path)?;
    let bitmap =
        lodepng::decode32(&bytes).map_err(|e| anyhow!("failed to decode DMI PNG: {e}"))?;

    let state = if let Some(wanted) = state_name {
        meta.states
            .iter()
            .find(|s| s.name == wanted)
            .ok_or_else(|| anyhow!("icon_state '{wanted}' not found in '{}'", path.display()))?
    } else {
        meta.states
            .first()
            .ok_or_else(|| anyhow!("DMI '{}' contains no icon states", path.display()))?
    };

    let dirs = state.dirs.max(1);
    let frames = state.frames.max(1);
    let clamped_dir = dir_idx.min(dirs - 1);
    let clamped_frame = frame_idx.min(frames - 1);
    let slot = state.first_slot + clamped_frame * dirs + clamped_dir;

    let cell_w = meta.width.max(1) as usize;
    let cell_h = meta.height.max(1) as usize;
    let cols = meta.cols.max(1) as usize;
    let src_x0 = (slot as usize % cols) * cell_w;
    let src_y0 = (slot as usize / cols) * cell_h;

    let max_dim = cell_w.max(cell_h) as u32;
    let scale = requested_scale
        .unwrap_or_else(|| {
            if max_dim <= 16 {
                4
            } else if max_dim <= 32 {
                2
            } else {
                1
            }
        })
        .clamp(1, 8) as usize;

    let out_w = cell_w * scale;
    let out_h = cell_h * scale;
    let mut out_pixels = vec![RGBA::new(0, 0, 0, 0); out_w * out_h];

    for y in 0..cell_h {
        let sy = src_y0 + y;
        if sy >= bitmap.height {
            continue;
        }
        for x in 0..cell_w {
            let sx = src_x0 + x;
            if sx >= bitmap.width {
                continue;
            }
            let px = bitmap.buffer[sy * bitmap.width + sx];
            for dy in 0..scale {
                let oy = y * scale + dy;
                for dx in 0..scale {
                    let ox = x * scale + dx;
                    out_pixels[oy * out_w + ox] = px;
                }
            }
        }
    }

    let mut enc = Encoder::new();
    enc.set_auto_convert(false);
    let png = enc
        .encode(&out_pixels, out_w, out_h)
        .map_err(|e| anyhow!("failed to encode preview PNG: {e}"))?;
    let data_uri = format!("data:image/png;base64,{}", base64::encode(&png));

    Ok(DmiStatePreview {
        path: display_path,
        state: state.name.clone(),
        width: meta.width,
        height: meta.height,
        dirs: state.dirs,
        frames: state.frames,
        delays: state.delays.clone(),
        rewind: state.rewind,
        movement: state.movement,
        loop_count: state.loop_count,
        data_uri,
        total_states: meta.states.len(),
    })
}

/// Decode base64 PNG sheet and atomically save a valid lossless BYOND `.dmi` to `path`.
pub fn save_dmi_file(
    path: &Path,
    width: u32,
    height: u32,
    states: &[DmiStateDto],
    png_base64: &str,
) -> Result<DmiSaveResult> {
    let norm = normalize_path(path);
    let png_bytes =
        base64::decode_maybe_data_url(png_base64).context("invalid base64 PNG payload")?;
    let bitmap =
        lodepng::decode32(&png_bytes).map_err(|e| anyhow!("failed to decode PNG pixels: {e}"))?;
    let sheet_w = u32::try_from(bitmap.width).context("sheet width overflow")?;
    let sheet_h = u32::try_from(bitmap.height).context("sheet height overflow")?;
    let mut rgba = Vec::with_capacity(bitmap.buffer.len() * 4);
    for px in &bitmap.buffer {
        rgba.extend_from_slice(&[px.r, px.g, px.b, px.a]);
    }

    let dmi_bytes = write_dmi_bytes(width, height, states, &rgba, sheet_w, sheet_h)?;
    atomic_write_file(&norm, &dmi_bytes)?;

    // Invalidate cache entry for this path.
    if let Ok(mut guard) = DMI_META_CACHE.lock() {
        if let Some(map) = guard.as_mut() {
            map.remove(&norm);
        }
    }

    Ok(DmiSaveResult {
        path: norm.display().to_string(),
        bytes_written: dmi_bytes.len(),
        width,
        height,
        sheet_width: sheet_w,
        sheet_height: sheet_h,
        state_count: states.len(),
    })
}

/// Create a brand-new blank BYOND `.dmi` file at `path`.
pub fn create_dmi_file(
    path: &Path,
    width: u32,
    height: u32,
    initial_state: &str,
    dirs: u32,
    frames: u32,
) -> Result<DmiSaveResult> {
    ensure!(
        matches!(dirs, 1 | 4 | 8),
        "invalid dirs {dirs} (must be 1, 4, or 8)"
    );
    ensure!(frames >= 1, "frames must be at least 1");
    ensure!(
        (1..=4096).contains(&width) && (1..=4096).contains(&height),
        "invalid DMI cell dimensions {width}x{height}"
    );
    let total_slots = (dirs as usize)
        .checked_mul(frames as usize)
        .ok_or_else(|| anyhow!("sprite slot overflow"))?;
    let cols = (total_slots as f64).sqrt().ceil().max(1.0) as u32;
    let rows = (total_slots as u32).div_ceil(cols).max(1);
    let sheet_w = cols * width;
    let sheet_h = rows * height;
    let rgba = vec![0u8; (sheet_w as usize) * (sheet_h as usize) * 4];

    let states = vec![DmiStateDto {
        name: initial_state.to_owned(),
        dirs,
        frames,
        delays: vec![1.0; frames as usize],
        rewind: false,
        loop_count: 0,
        movement: false,
        hotspot: None,
        first_slot: 0,
    }];
    let dmi_bytes = write_dmi_bytes(width, height, &states, &rgba, sheet_w, sheet_h)?;
    atomic_write_file(path, &dmi_bytes)?;

    Ok(DmiSaveResult {
        path: path.display().to_string(),
        bytes_written: dmi_bytes.len(),
        width,
        height,
        sheet_width: sheet_w,
        sheet_height: sheet_h,
        state_count: states.len(),
    })
}

pub fn list_dmi_files(workspace_root: &Path, query: Option<&str>, limit: usize) -> Vec<FileEntry> {
    list_files_by_ext(workspace_root, "dmi", query, limit)
}

pub fn list_dmm_files(workspace_root: &Path, query: Option<&str>, limit: usize) -> Vec<FileEntry> {
    list_files_by_ext(workspace_root, "dmm", query, limit)
}

pub fn dmm_summary_file(path: &Path, z_level: i32) -> Result<DmmSummaryResponse> {
    let parsed = cached_parse_dmm(path)?;
    let display = path.display().to_string();
    summarize_parsed_dmm(&parsed, &display, z_level)
}

pub fn dmm_tile_file(path: &Path, x: i32, y: i32, z: i32) -> Result<DmmTileResponse> {
    let parsed = cached_parse_dmm(path)?;
    let display = path.display().to_string();
    inspect_parsed_tile(&parsed, &display, x, y, z)
}

pub fn dmm_search_file(path: &Path, query: &str, limit: usize) -> Result<DmmSearchResponse> {
    let parsed = cached_parse_dmm(path)?;
    let display = path.display().to_string();
    search_parsed_dmm(&parsed, &display, query, limit)
}

/// Build a World-Builder-grade full-icon DMM scene payload for `path` at `z_level`.
///
/// Uses the live `WorkspaceIndex` `ObjectTree` when provided; otherwise automatically
/// discovers the nearest `.dme` upwards from the `.dmm` file and indexes it with caching.
pub fn dmm_scene_file(
    path: &Path,
    z_level: i32,
    live_index: Option<&WorkspaceIndex>,
    fallback_root: Option<&Path>,
) -> Result<DmmSceneResponse> {
    let norm_dmm = normalize_path(path);
    let parsed = cached_parse_dmm(&norm_dmm)?;
    let display = norm_dmm.display().to_string();
    let summary = summarize_parsed_dmm(&parsed, &display, z_level)?;

    // Determine the active ObjectTree & asset root directory.
    let standalone_index: Option<Arc<WorkspaceIndex>> = if live_index.is_some() {
        None
    } else {
        discover_dme_upwards_for_asset(&norm_dmm)
            .and_then(|dme| cached_standalone_workspace_index(&dme))
    };

    let (tree_opt, dme_path_str, asset_root): (Option<&ObjectTree>, Option<String>, PathBuf) =
        if let Some(idx) = live_index {
            (
                Some(&idx.tree),
                Some(idx.dme_path.display().to_string()),
                idx.env_dir.clone(),
            )
        } else if let Some(idx) = standalone_index.as_deref() {
            (
                Some(&idx.tree),
                Some(idx.dme_path.display().to_string()),
                idx.env_dir.clone(),
            )
        } else if let Some(root) = fallback_root {
            (None, None, normalize_path(root))
        } else {
            let parent = norm_dmm
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(normalize_path)
                .unwrap_or_else(|| PathBuf::from("."));
            (None, None, parent)
        };

    // Build dense tile grid for `summary.z_level` and collect referenced keys.
    let width = summary.width as usize;
    let height = summary.height as usize;
    let active_z = summary.z_level;
    let keylen = parsed.keylen.max(1);

    let mut key_to_idx: HashMap<String, i32> = HashMap::new();
    let mut ordered_keys: Vec<String> = Vec::new();
    let mut key_usage_count: Vec<usize> = Vec::new();
    let mut grid = vec![-1i32; width * height];

    for &((x0, y0, z0), ref rows) in &parsed.blocks {
        if z0 != active_z {
            continue;
        }
        let n = rows.len() as i32;
        for (r, row) in rows.iter().enumerate() {
            let cols = row.len() / keylen;
            for c in 0..cols {
                let Some(key) = row.get(c * keylen..(c + 1) * keylen) else {
                    continue;
                };
                let x = x0 + c as i32;
                let y = y0 + (n - 1 - r as i32);
                if x < 1 || x > width as i32 || y < 1 || y > height as i32 {
                    continue;
                }
                let kidx = if let Some(&existing) = key_to_idx.get(key) {
                    key_usage_count[existing as usize] += 1;
                    existing
                } else {
                    let next = ordered_keys.len() as i32;
                    ordered_keys.push(key.to_owned());
                    key_usage_count.push(1);
                    key_to_idx.insert(key.to_owned(), next);
                    next
                };
                let gx = (x - 1) as usize;
                let gy = (y - 1) as usize;
                grid[gy * width + gx] = kidx;
            }
        }
    }

    // Resolve type visual defaults once per unique type path used on this Z-level.
    let mut type_defaults_cache: HashMap<String, Option<TypeVisualDefaults>> = HashMap::new();
    let mut icon_path_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut dmi_freq: HashMap<String, usize> = HashMap::new();
    let mut keys_out: Vec<DmmSceneKey> = Vec::with_capacity(ordered_keys.len());

    let mut total_types = 0usize;
    let mut resolved_types = 0usize;

    for (key_idx, key_str) in ordered_keys.iter().enumerate() {
        let usage = key_usage_count[key_idx];
        let Some(raw_prefabs) = parsed.dict.get(key_str) else {
            keys_out.push(DmmSceneKey {
                key: key_str.clone(),
                prefabs: Vec::new(),
            });
            continue;
        };

        let mut resolved_prefabs = Vec::with_capacity(raw_prefabs.len());
        for prefab in raw_prefabs {
            let defaults = type_defaults_cache
                .entry(prefab.path.clone())
                .or_insert_with(|| {
                    total_types += 1;
                    let res = tree_opt.and_then(|tree| {
                        extract_type_visual_defaults(
                            tree,
                            &prefab.path,
                            &asset_root,
                            &mut icon_path_cache,
                        )
                    });
                    if res.is_some() {
                        resolved_types += 1;
                    }
                    res
                })
                .clone();

            let mut vis = build_scene_prefab(
                prefab,
                defaults.as_ref(),
                &asset_root,
                &mut icon_path_cache,
            );
            if let Some(icon) = &vis.icon {
                *dmi_freq.entry(icon.clone()).or_insert(0) += usage;
            }
            // Keep pixel offsets sane even if extreme values appear in malformed maps.
            vis.pixel_x = vis.pixel_x.clamp(-2048, 2048);
            vis.pixel_y = vis.pixel_y.clamp(-2048, 2048);
            vis.pixel_w = vis.pixel_w.clamp(-2048, 2048);
            vis.pixel_z = vis.pixel_z.clamp(-2048, 2048);
            resolved_prefabs.push(vis);
        }

        keys_out.push(DmmSceneKey {
            key: key_str.clone(),
            prefabs: resolved_prefabs,
        });
    }

    // Sort needed DMI paths by usage frequency descending so floors/walls appear first!
    let mut dmi_ranked: Vec<(String, usize)> = dmi_freq.into_iter().collect();
    dmi_ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let dmi_paths: Vec<String> = dmi_ranked.into_iter().map(|(p, _)| p).collect();

    // Detect tile_size from world.icon_size if set, else 32.
    let tile_size = tree_opt
        .and_then(|tree| tree.find("/world"))
        .and_then(|world| world.get_value("icon_size"))
        .and_then(extract_i32)
        .filter(|&s| (8..=128).contains(&s))
        .unwrap_or(32) as u32;

    Ok(DmmSceneResponse {
        path: summary.path,
        z_level: summary.z_level,
        width: summary.width,
        height: summary.height,
        z_levels: summary.z_levels,
        total_keys: summary.total_keys,
        areas: summary.areas,
        unique_areas: summary.unique_areas,
        turfs: summary.turfs,
        objs: summary.objs,
        mobs: summary.mobs,
        tile_size,
        minimap_width: summary.minimap_width,
        minimap_height: summary.minimap_height,
        scale: summary.scale,
        minimap_png_base64: summary.minimap_png_base64,
        suggested_center: summary.suggested_center,
        legend: summary.legend,
        dme_path: dme_path_str,
        asset_root: asset_root.display().to_string(),
        resolved_types,
        total_types,
        keys: keys_out,
        grid,
        dmi_paths,
    })
}

/// Load a batch of `.dmi` / `.png` sprite sheets relative to `asset_root` with caching.
pub fn load_dmi_bundles_batch(
    asset_root: &Path,
    paths: &[String],
) -> Result<DmiBundleBatchResponse> {
    let root = normalize_path(asset_root);
    ensure!(
        paths.len() <= MAX_BUNDLE_BATCH,
        "too many bundle paths ({}, max {MAX_BUNDLE_BATCH})",
        paths.len()
    );
    let mut path_cache: HashMap<String, Option<String>> = HashMap::new();
    let bundles = paths
        .iter()
        .map(|raw| {
            let trimmed = raw.trim();
            let resolved_rel = resolve_relative_asset(&root, trimmed, &mut path_cache)
                .unwrap_or_else(|| trimmed.replace('\\', "/"));
            match load_dmi_bundle(&root, &resolved_rel) {
                Ok(b) => DmiBundleBatchItem {
                    path: trimmed.to_owned(),
                    ok: true,
                    meta: Some(b.meta),
                    png_base64: Some(b.png_base64),
                    error: None,
                },
                Err(err) => DmiBundleBatchItem {
                    path: trimmed.to_owned(),
                    ok: false,
                    meta: None,
                    png_base64: None,
                    error: Some(err.to_string()),
                },
            }
        })
        .collect();
    Ok(DmiBundleBatchResponse { bundles })
}

/// Resolve a batch of GAGS-tinted sprites relative to `asset_root`.
pub fn resolve_gags_sprites_batch(
    asset_root: &Path,
    items: &[SpriteResolveItemRequest],
) -> Result<SpriteResolveResponse> {
    let root = normalize_path(asset_root);
    ensure!(
        items.len() <= MAX_SPRITE_RESOLVE_BATCH,
        "too many sprite resolve items ({}, max {MAX_SPRITE_RESOLVE_BATCH})",
        items.len()
    );
    let mut catalog: Option<Vec<dmrun_atelier::GagsListEntry>> = None;
    let mut path_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut out = Vec::with_capacity(items.len());

    for item in items {
        let Some(cfg_spec) = item
            .gags_config
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            out.push(SpriteResolveItemResult {
                ok: false,
                width: None,
                height: None,
                png_base64: None,
                error: Some("missing gags_config".to_owned()),
            });
            continue;
        };

        let config_path = resolve_gags_config_spec(&root, cfg_spec, &mut catalog, &mut path_cache);
        let Some(config_rel) = config_path else {
            out.push(SpriteResolveItemResult {
                ok: false,
                width: None,
                height: None,
                png_base64: None,
                error: Some(format!("GAGS config not found: {cfg_spec}")),
            });
            continue;
        };

        let icon_path = item
            .icon
            .as_deref()
            .and_then(|s| resolve_relative_asset(&root, s, &mut path_cache));
        let colors = item
            .gags_colors
            .as_deref()
            .map(parse_gags_colors)
            .unwrap_or_default();
        let req = GagsRenderRequest {
            config_path: config_rel,
            icon_state: item
                .state
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            icon_path,
            colors,
            dir: item.dir,
            frame: item.frame,
        };
        match render_gags_preview(&root, &req) {
            Ok(res) => out.push(SpriteResolveItemResult {
                ok: true,
                width: Some(res.width),
                height: Some(res.height),
                png_base64: Some(res.png_base64),
                error: None,
            }),
            Err(err) => out.push(SpriteResolveItemResult {
                ok: false,
                width: None,
                height: None,
                png_base64: None,
                error: Some(err.to_string()),
            }),
        }
    }

    Ok(SpriteResolveResponse { items: out })
}

// ---------------------------------------------------------------------------
// Type visual extraction & DMM var override merging
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct TypeVisualDefaults {
    name: Option<String>,
    icon: Option<String>,
    icon_state: Option<String>,
    base_icon_state: Option<String>,
    dir: u8,
    color: Option<String>,
    alpha: u8,
    layer: Option<f32>,
    plane: i32,
    pixel_x: i32,
    pixel_y: i32,
    pixel_w: i32,
    pixel_z: i32,
    invisibility: i32,
    gags_config: Option<String>,
    gags_colors: Option<String>,
}

fn extract_type_visual_defaults(
    tree: &ObjectTree,
    type_path: &str,
    asset_root: &Path,
    icon_path_cache: &mut HashMap<String, Option<String>>,
) -> Option<TypeVisualDefaults> {
    let ty = tree.find(type_path)?;
    let name = ty
        .get_value("name")
        .and_then(extract_string)
        .filter(|s| !s.is_empty());
    let icon = ty
        .get_value("icon")
        .and_then(extract_resource_or_string)
        .and_then(|raw| resolve_relative_asset(asset_root, &raw, icon_path_cache));
    let icon_state = ty.get_value("icon_state").and_then(extract_string);
    let base_icon_state = ty
        .get_value("base_icon_state")
        .and_then(extract_string)
        .filter(|s| !s.is_empty());
    let dir = ty.get_value("dir").and_then(extract_dir).unwrap_or(2);
    let color = ty
        .get_value("color")
        .and_then(extract_string)
        .filter(|s| !s.is_empty());
    let alpha = ty
        .get_value("alpha")
        .and_then(extract_u8_clamped)
        .unwrap_or(255);
    let layer = ty.get_value("layer").and_then(extract_finite_f32);
    let plane = ty.get_value("plane").and_then(extract_i32).unwrap_or(0);
    let pixel_x = ty.get_value("pixel_x").and_then(extract_i32).unwrap_or(0);
    let pixel_y = ty.get_value("pixel_y").and_then(extract_i32).unwrap_or(0);
    let pixel_w = ty.get_value("pixel_w").and_then(extract_i32).unwrap_or(0);
    let pixel_z = ty.get_value("pixel_z").and_then(extract_i32).unwrap_or(0);
    let invisibility = ty
        .get_value("invisibility")
        .and_then(extract_i32)
        .unwrap_or(0);
    let gags_config = ty
        .get_value("greyscale_config")
        .and_then(extract_gags_config_from_var)
        .filter(|s| !s.is_empty());
    let gags_colors = ty
        .get_value("greyscale_colors")
        .and_then(extract_string)
        .filter(|s| !s.is_empty());

    Some(TypeVisualDefaults {
        name,
        icon,
        icon_state,
        base_icon_state,
        dir,
        color,
        alpha,
        layer,
        plane,
        pixel_x,
        pixel_y,
        pixel_w,
        pixel_z,
        invisibility,
        gags_config,
        gags_colors,
    })
}

fn build_scene_prefab(
    prefab: &dmrun_atelier::DmmPrefabDto,
    defaults: Option<&TypeVisualDefaults>,
    asset_root: &Path,
    icon_path_cache: &mut HashMap<String, Option<String>>,
) -> DmmScenePrefab {
    let mut name = defaults.and_then(|d| d.name.clone());
    let mut icon = defaults.and_then(|d| d.icon.clone());
    let mut icon_state = defaults.and_then(|d| d.icon_state.clone());
    let mut base_icon_state = defaults.and_then(|d| d.base_icon_state.clone());
    let mut dir = defaults.map(|d| d.dir).unwrap_or(2);
    let mut color = defaults.and_then(|d| d.color.clone());
    let mut alpha = defaults.map(|d| d.alpha).unwrap_or(255);
    let mut layer = defaults
        .and_then(|d| d.layer)
        .unwrap_or_else(|| default_layer_for_prefab(&prefab.path, &prefab.kind));
    let mut plane = defaults.map(|d| d.plane).unwrap_or(0);
    let mut pixel_x = defaults.map(|d| d.pixel_x).unwrap_or(0);
    let mut pixel_y = defaults.map(|d| d.pixel_y).unwrap_or(0);
    let mut pixel_w = defaults.map(|d| d.pixel_w).unwrap_or(0);
    let mut pixel_z = defaults.map(|d| d.pixel_z).unwrap_or(0);
    let mut invisibility = defaults.map(|d| d.invisibility).unwrap_or(0);
    let mut gags_config = defaults.and_then(|d| d.gags_config.clone());
    let mut gags_colors = defaults.and_then(|d| d.gags_colors.clone());

    for var in &prefab.vars {
        let v = var.value.trim();
        match var.key.as_str() {
            "name" => {
                if let Some(s) = unquote_dmm_str(v) {
                    name = Some(s);
                }
            }
            "icon" => {
                if v == "null" {
                    icon = None;
                } else if let Some(s) = unquote_dmm_str(v) {
                    if let Some(resolved) = resolve_relative_asset(asset_root, &s, icon_path_cache) {
                        icon = Some(resolved);
                    }
                }
            }
            "icon_state" => {
                if v == "null" {
                    icon_state = None;
                } else if let Some(s) = unquote_dmm_str(v) {
                    icon_state = Some(s);
                }
            }
            "base_icon_state" => {
                if let Some(s) = unquote_dmm_str(v) {
                    base_icon_state = Some(s);
                }
            }
            "dir" => {
                if let Some(d) = parse_dmm_dir(v) {
                    dir = d;
                }
            }
            "color" => {
                if v == "null" {
                    color = None;
                } else if let Some(s) = unquote_dmm_str(v) {
                    color = Some(s);
                }
            }
            "alpha" => {
                if let Some(f) = parse_dmm_num(v) {
                    alpha = f.round().clamp(0.0, 255.0) as u8;
                }
            }
            "layer" => {
                if let Some(f) = parse_dmm_num(v) {
                    layer = f;
                }
            }
            "plane" => {
                if let Some(f) = parse_dmm_num(v) {
                    plane = f.round() as i32;
                }
            }
            "pixel_x" => {
                if let Some(f) = parse_dmm_num(v) {
                    pixel_x = f.round() as i32;
                }
            }
            "pixel_y" => {
                if let Some(f) = parse_dmm_num(v) {
                    pixel_y = f.round() as i32;
                }
            }
            "pixel_w" => {
                if let Some(f) = parse_dmm_num(v) {
                    pixel_w = f.round() as i32;
                }
            }
            "pixel_z" => {
                if let Some(f) = parse_dmm_num(v) {
                    pixel_z = f.round() as i32;
                }
            }
            "invisibility" => {
                if let Some(f) = parse_dmm_num(v) {
                    invisibility = f.round() as i32;
                }
            }
            "greyscale_config" => {
                if v == "null" {
                    gags_config = None;
                } else if let Some(s) = unquote_dmm_str(v) {
                    gags_config = Some(s);
                } else if v.starts_with('/') {
                    gags_config = Some(v.to_owned());
                }
            }
            "greyscale_colors" => {
                if v == "null" {
                    gags_colors = None;
                } else if let Some(s) = unquote_dmm_str(v) {
                    gags_colors = Some(s);
                }
            }
            _ => {}
        }
    }

    DmmScenePrefab {
        path: prefab.path.clone(),
        kind: prefab.kind.clone(),
        name,
        icon,
        icon_state,
        base_icon_state,
        dir,
        color,
        alpha,
        layer,
        plane,
        pixel_x,
        pixel_y,
        pixel_w,
        pixel_z,
        invisibility,
        gags_config,
        gags_colors,
        vars: prefab.vars.clone(),
    }
}

fn default_layer_for_prefab(path: &str, kind: &str) -> f32 {
    if kind == "area" || path.starts_with("/area") {
        return 1.0;
    }
    if kind == "turf" || path.starts_with("/turf") {
        return 2.0;
    }
    if kind == "mob" || path.starts_with("/mob") {
        return 4.0;
    }
    let lower = path.to_ascii_lowercase();
    if lower.contains("/effect/decal") || lower.contains("/effect/turf_decal") {
        return 2.04;
    }
    if lower.contains("/disposalpipe") || lower.contains("/disposal_pipe") {
        return 2.35;
    }
    if lower.contains("/atmospherics/pipe") || lower.contains("/atmospherics/components") {
        return 2.4;
    }
    if lower.contains("/cable") || lower.contains("/wire") {
        return 2.44;
    }
    if lower.contains("/effect/mapping_helpers")
        || lower.contains("/effect/spawner")
        || lower.contains("/effect/abstract")
        || lower.contains("/effect/landmark")
    {
        return 10.0;
    }
    3.0
}

fn discover_dme_upwards_for_asset(file: &Path) -> Option<PathBuf> {
    let mut dir = file.parent();
    for _ in 0..8 {
        let Some(d) = dir else { break };
        if let Some(found) = discover_dme(d) {
            return Some(found);
        }
        dir = d.parent();
    }
    None
}

fn resolve_relative_asset(
    asset_root: &Path,
    raw: &str,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_matches(|c| c == '\'' || c == '"')
        .replace('\\', "/");
    let cleaned = cleaned.trim_start_matches("./").trim_start_matches('/');
    if cleaned.is_empty() || cleaned.contains("..") || cleaned.contains('\0') {
        return None;
    }
    if let Some(hit) = cache.get(cleaned) {
        return hit.clone();
    }

    let direct = asset_root.join(cleaned);
    let resolved = if direct.is_file() {
        Some(cleaned.to_owned())
    } else {
        // Case-insensitive component walk fallback for legacy Windows-authored DM codebases on Linux.
        resolve_case_insensitive_rel(asset_root, cleaned)
    };
    cache.insert(cleaned.to_owned(), resolved.clone());
    resolved
}

fn resolve_case_insensitive_rel(root: &Path, rel: &str) -> Option<String> {
    let mut cur = root.to_path_buf();
    let mut parts_out = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        let exact = cur.join(seg);
        if exact.exists() {
            cur = exact;
            parts_out.push(seg.to_owned());
            continue;
        }
        let want = seg.to_ascii_lowercase();
        let rd = fs::read_dir(&cur).ok()?;
        let mut matched = None;
        for entry in rd.flatten() {
            let name = entry.file_name();
            if let Some(s) = name.to_str() {
                if s.to_ascii_lowercase() == want {
                    matched = Some((entry.path(), s.to_owned()));
                    break;
                }
            }
        }
        let (next_path, next_name) = matched?;
        cur = next_path;
        parts_out.push(next_name);
    }
    if cur.is_file() {
        Some(parts_out.join("/"))
    } else {
        None
    }
}

fn resolve_gags_config_spec(
    asset_root: &Path,
    spec: &str,
    catalog: &mut Option<Vec<dmrun_atelier::GagsListEntry>>,
    path_cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    if spec.to_ascii_lowercase().ends_with(".json") {
        if let Some(rel) = resolve_relative_asset(asset_root, spec, path_cache) {
            return Some(rel);
        }
    }
    let list = catalog.get_or_insert_with(|| list_gags_configs(asset_root));
    let tail = spec.rsplit('/').next().unwrap_or(spec).to_ascii_lowercase();
    let stem = tail.trim_end_matches(".json");
    let mut by_name: BTreeMap<String, String> = BTreeMap::new();
    for entry in list.iter() {
        let lower_name = entry.name.to_ascii_lowercase();
        let lower_stem = lower_name.trim_end_matches(".json");
        if lower_stem == stem || lower_name == tail || entry.path.eq_ignore_ascii_case(spec) {
            return Some(entry.path.clone());
        }
        by_name.insert(lower_stem.to_owned(), entry.path.clone());
    }
    by_name.get(stem).cloned()
}

fn parse_gags_colors(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let s = raw.trim();
    if s.starts_with('#') {
        for part in s.split('#') {
            let trimmed = part.trim();
            if trimmed.len() == 6 || trimmed.len() == 3 || trimmed.len() == 8 {
                if trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
                    out.push(format!("#{trimmed}"));
                }
            }
        }
    }
    out
}

fn extract_resource_or_string(val: &VarValue) -> Option<String> {
    if let Some(c) = val.constant.as_ref() {
        return match c {
            Constant::Resource(r) => Some(r.as_str().to_owned()),
            Constant::String(s) => Some(unescape_dm_string(s)),
            _ => None,
        };
    }
    let term = unwrap_term(val.expression.as_ref()?)?;
    match term {
        Term::Resource(r) => Some(r.as_str().to_owned()),
        Term::String(s) => Some(unescape_dm_string(s)),
        _ => None,
    }
}

fn extract_gags_config_from_var(val: &VarValue) -> Option<String> {
    if let Some(c) = val.constant.as_ref() {
        return match c {
            Constant::Resource(r) => Some(r.as_str().to_owned()),
            Constant::String(s) => Some(unescape_dm_string(s)),
            Constant::Prefab(pop) if !pop.path.is_empty() => Some(format!("/{}", pop.path.join("/"))),
            _ => None,
        };
    }
    let term = unwrap_term(val.expression.as_ref()?)?;
    match term {
        Term::Resource(r) => Some(r.as_str().to_owned()),
        Term::String(s) => Some(unescape_dm_string(s)),
        Term::Prefab(prefab) if !prefab.path.is_empty() => {
            let segs: Vec<&str> = prefab.path.iter().map(|(_, s)| s.as_str()).collect();
            Some(format!("/{}", segs.join("/")))
        }
        _ => None,
    }
}

fn extract_string(val: &VarValue) -> Option<String> {
    if let Some(c) = val.constant.as_ref() {
        return match c {
            Constant::String(s) => Some(unescape_dm_string(s)),
            _ => None,
        };
    }
    let term = unwrap_term(val.expression.as_ref()?)?;
    match term {
        Term::String(s) => Some(unescape_dm_string(s)),
        _ => None,
    }
}

fn extract_finite_f32(val: &VarValue) -> Option<f32> {
    if let Some(c) = val.constant.as_ref() {
        return match c {
            Constant::Float(f) if f.is_finite() => Some(if *f == 0.0 { 0.0 } else { *f }),
            _ => None,
        };
    }
    extract_expr_f32(val.expression.as_ref()?)
}

fn extract_expr_f32(expr: &Expression) -> Option<f32> {
    match expr {
        Expression::Base { term, follow } => {
            let mut val = match &term.elem {
                Term::Int(n) => *n as f32,
                Term::Float(f) if f.is_finite() => *f,
                Term::Expr(inner) => extract_expr_f32(inner)?,
                _ => return None,
            };
            for f in follow.iter() {
                match &f.elem {
                    Follow::Unary(UnaryOp::Neg) => val = -val,
                    _ => return None,
                }
            }
            val.is_finite().then_some(if val == 0.0 { 0.0 } else { val })
        }
        _ => None,
    }
}

fn extract_i32(val: &VarValue) -> Option<i32> {
    let f = extract_finite_f32(val)?;
    Some(
        f64::from(f)
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32,
    )
}

fn extract_u8_clamped(val: &VarValue) -> Option<u8> {
    let f = extract_finite_f32(val)?;
    Some(f.round().clamp(0.0, 255.0) as u8)
}

fn extract_dir(val: &VarValue) -> Option<u8> {
    let n = extract_i32(val)?;
    match n {
        1 | 2 | 4 | 5 | 6 | 8 | 9 | 10 => Some(n as u8),
        _ => None,
    }
}

fn unwrap_term(expr: &Expression) -> Option<&Term> {
    let mut term = expr.as_term()?;
    for _ in 0..32 {
        match term {
            Term::Expr(inner) => term = inner.as_term()?,
            other => return Some(other),
        }
    }
    None
}

fn unescape_dm_string(lit: &StringLiteral) -> String {
    if lit.is_raw() {
        return lit.as_str().to_owned();
    }
    let raw = lit.as_str();
    if !raw.contains('\\') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other) => out.push(other),
            None => break,
        }
    }
    out
}

fn unquote_dmm_str(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        let inner = &s[1..s.len() - 1];
        return Some(
            inner
                .replace("\\\"", "\"")
                .replace("\\'", "'")
                .replace("\\\\", "\\"),
        );
    }
    None
}

fn parse_dmm_num(raw: &str) -> Option<f32> {
    let s = raw.trim();
    s.parse::<f32>().ok().filter(|f| f.is_finite())
}

fn parse_dmm_dir(raw: &str) -> Option<u8> {
    let s = raw.trim();
    match s.to_ascii_uppercase().as_str() {
        "NORTH" => Some(1),
        "SOUTH" => Some(2),
        "EAST" => Some(4),
        "WEST" => Some(8),
        "NORTHEAST" => Some(5),
        "SOUTHEAST" => Some(6),
        "NORTHWEST" => Some(9),
        "SOUTHWEST" => Some(10),
        _ => match s.parse::<i32>().ok()? {
            1 | 2 | 4 | 5 | 6 | 8 | 9 | 10 => Some(s.parse::<u8>().ok()?),
            _ => None,
        },
    }
}

fn atomic_write_file(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("icon.dmi");
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    fs::write(&tmp, bytes)
        .with_context(|| format!("failed to write temporary file '{}'", tmp.display()))?;

    if let Err(first_err) = fs::rename(&tmp, target) {
        #[cfg(windows)]
        {
            if target.exists() {
                let _ = fs::remove_file(target);
                if fs::rename(&tmp, target).is_ok() {
                    return Ok(());
                }
            }
        }
        let _ = fs::remove_file(&tmp);
        return Err(first_err).with_context(|| format!("failed to replace '{}'", target.display()));
    }
    Ok(())
}
