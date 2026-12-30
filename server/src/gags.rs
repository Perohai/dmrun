//! Shared iconforge cache access for spritesheets and greyscale icons.

use iconforge::core::{gags, image_cache};
use crate::fast::{HashMap, HashSet};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock, TryLockError, Weak};

static ICONFORGE: RwLock<()> = RwLock::new(());
static CONFIGS: LazyLock<Mutex<Configs>> = LazyLock::new(|| Mutex::new(Configs::new(
    crate::settings::env_var("DMRUN_ICONFORGE_CACHE_MB").ok().and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(32).saturating_mul(1024 * 1024)
)));

fn clear_images() {
    image_cache::icon_cache_clear();
    image_cache::image_cache_clear();
}

// IconForge uses its private transformed-image map as scratch between the
// parallel transform and assembly phases. Release it after the last sheet
// finishes, including on unwind. The job result lives in the VM's channel.
struct FinishSheet;
impl Drop for FinishSheet {
    fn drop(&mut self) { let _ = cleanup(); }
}

pub(crate) fn with_cache<T>(run: impl FnOnce() -> T) -> T {
    let _finish = FinishSheet;
    let _guard = ICONFORGE.read().unwrap_or_else(|e| e.into_inner());
    run()
}

pub(crate) fn cleanup() -> &'static str {
    let _guard = match ICONFORGE.try_write() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => return "Skipped, cache in use",
    };
    clear_images();
    "Ok"
}

struct Recipe {
    json: String,
    references: Vec<String>,
    // A loaded config must survive replacement or deletion of its input.
    source: Arc<Vec<u8>>,
    source_digest: [u8; 32],
    fingerprint: [u8; 32],
    cost: usize,
    accessed: Option<u64>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct GagsSnapshot {
    pub sources: Vec<Vec<u8>>,
    pub recipes: Vec<GagsRecipeSnapshot>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct GagsRecipeSnapshot {
    pub name: String,
    pub json: String,
    pub source_idx: u32,
    pub cost: u64,
}

impl GagsSnapshot {
    pub(crate) fn is_empty(&self) -> bool {
        self.recipes.is_empty()
    }
}

struct Configs {
    recipes: HashMap<String, Recipe>,
    sources: HashMap<[u8; 32], Weak<Vec<u8>>>,
    recent: BTreeMap<u64, String>,
    clock: u64,
    bytes: usize,
    limit: usize,
}

fn references(node: &serde_json::Value, out: &mut Vec<String>) {
    match node {
        serde_json::Value::Array(nodes) => {
            for node in nodes { references(node, out); }
        }
        serde_json::Value::Object(fields) if fields.get("type").and_then(|s| s.as_str()) == Some("reference") => {
            if let Some(name) = fields.get("reference_type").and_then(|s| s.as_str()) {
                if !out.iter().any(|s| s == name) { out.push(name.to_owned()); }
            }
        }
        _ => {}
    }
}

fn parse_references(json: &str) -> Vec<String> {
    let mut refs = Vec::new();
    if let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(json) {
        for state in fields.values() { references(state, &mut refs); }
    }
    refs
}

fn recipe_fingerprint(source_digest: [u8; 32], json: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(source_digest);
    hash.update(json.as_bytes());
    hash.finalize().into()
}

fn empty_dmi_bytes() -> Result<&'static [u8], String> {
    static EMPTY: OnceLock<Result<Vec<u8>, String>> = OnceLock::new();
    EMPTY
        .get_or_init(|| {
            let empty = crate::icons::Icon { w: 1, h: 1, states: Vec::new() };
            crate::icons::encode_dmi(&empty)
        })
        .as_deref()
        .map_err(Clone::clone)
}

fn stage_in(stage_dir: Option<&Path>, bytes: &[u8]) -> Result<tempfile::NamedTempFile, String> {
    let mut f = match stage_dir {
        Some(dir) => {
            let abs = std::path::absolute(dir).map_err(|e| e.to_string())?;
            std::fs::create_dir_all(&abs).map_err(|e| e.to_string())?;
            tempfile::NamedTempFile::new_in(&abs).map_err(|e| e.to_string())?
        }
        None => tempfile::NamedTempFile::new().map_err(|e| e.to_string())?,
    };
    f.write_all(bytes).map_err(|e| e.to_string())?;
    Ok(f)
}

fn publish_output(output: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let staging = tempfile::tempdir_in(parent).map_err(|e| e.to_string())?;
    let staged = staging.path().join("output.dmi");
    std::fs::write(&staged, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(staged, output).map_err(|e| e.to_string())?;
    Ok(())
}

impl Configs {
    fn new(limit: usize) -> Self {
        Self { recipes: HashMap::default(), sources: HashMap::default(), recent: BTreeMap::new(),
            clock: 0, bytes: 0, limit }
    }

    fn touch(&mut self, name: &str) {
        let r = self.recipes.get_mut(name).unwrap();
        self.clock += 1;
        if let Some(old) = r.accessed.replace(self.clock) { self.recent.remove(&old); }
        else { self.bytes += r.cost; }
        self.recent.insert(self.clock, name.to_owned());
    }

    fn load(&mut self, name: &str, json: &str, icon: &str, stage_dir: Option<&Path>) -> Result<String, String> {
        let path = image_cache::ICON_ROOT.join(icon);
        // Let the upstream parser produce its normal errors (including JSON
        // validation before path lookup). Publish the recipe only on success.
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                image_cache::icon_cache_clear();
                // Preserve upstream JSON validation and its path diagnostics.
                return Err(gags::load_gags_config(name, json, icon).err()
                    .map_or_else(|| error.to_string(), |e| e.to_string()));
            }
        };
        // Decode the exact bytes retained by the recipe, even if the original
        // file is replaced concurrently. Keep the public error's original path.
        let snapshot = stage_in(stage_dir, &bytes)?;
        let staged = snapshot.path().to_string_lossy();
        let ok = gags::load_gags_config(name, json, &staged)
            .map_err(|e| e.to_string().replace(staged.as_ref(), icon))?;
        let decoded = image_cache::filepath_to_dmi(&staged)?;
        let cost = decoded.states.iter().flat_map(|s| &s.images).map(|im| im.as_raw().capacity()).sum();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let fingerprint = recipe_fingerprint(digest, json);
        let source = self.sources.get(&digest).and_then(Weak::upgrade).unwrap_or_else(|| {
            let source = Arc::new(bytes);
            self.sources.insert(digest, Arc::downgrade(&source));
            source
        });
        let refs = parse_references(json);
        if let Some(old) = self.recipes.remove(name) {
            if let Some(stamp) = old.accessed {
                self.recent.remove(&stamp);
                self.bytes -= old.cost;
            }
        }
        self.recipes.insert(name.to_owned(), Recipe {
            json: json.to_owned(),
            references: refs,
            source,
            source_digest: digest,
            fingerprint,
            cost,
            accessed: None,
        });
        self.touch(name);
        Ok(ok)
    }

    // Reference layers resolve names at render time. A child reloaded since
    // its parent's registration must select a different persistent output.
    fn render_key(&self, root: &str, colors: &str) -> Option<String> {
        static SCHEMA: LazyLock<[u8; 32]> = LazyLock::new(|| {
            let mut h = Sha256::new();
            h.update(include_bytes!("gags.rs"));
            h.update(include_bytes!("../../Cargo.lock"));
            h.finalize().into()
        });
        let mut inputs = BTreeMap::new();
        let mut todo = vec![root];
        while let Some(name) = todo.pop() {
            if inputs.contains_key(name) { continue; }
            let recipe = self.recipes.get(name)?;
            inputs.insert(name, recipe.fingerprint);
            todo.extend(recipe.references.iter().map(String::as_str));
        }
        let mut h = Sha256::new();
        h.update(*SCHEMA);
        for text in [root, colors] {
            h.update((text.len() as u64).to_le_bytes());
            h.update(text.as_bytes());
        }
        for (name, digest) in inputs {
            h.update((name.len() as u64).to_le_bytes());
            h.update(name.as_bytes());
            h.update(digest);
        }
        Some(format!("{:x}", h.finalize()))
    }

    fn activate(&mut self, name: &str, stage_dir: Option<&Path>) -> Result<(), String> {
        let mut todo = vec![name.to_owned()];
        let mut seen = HashSet::default();
        let mut visits = Vec::new();
        while let Some(name) = todo.pop() {
            if !seen.insert(name.clone()) { continue; }
            // Unknown reference errors belong to upstream's per-state renderer.
            let Some(recipe) = self.recipes.get(&name) else { continue };
            todo.extend(recipe.references.iter().cloned());
            visits.push(name);
        }

        let parked: Vec<_> = visits.iter().filter(|n| self.recipes[*n].accessed.is_none()).collect();
        // The source bytes were snapshotted at registration. Decode independent
        // DMI descriptions and pixels concurrently when restoring a hierarchy.
        // Only the owner publishes configs; preserve visitation and LRU order.
        let mut staged = if parked.len() > 1 {
            use rayon::prelude::*;
            parked.par_iter().map(|name| {
                let f = stage_in(stage_dir, &self.recipes[*name].source)?;
                image_cache::filepath_to_dmi(&f.path().to_string_lossy())?;
                Ok(f)
            }).collect::<Vec<Result<_, String>>>().into_iter()
        } else { Vec::new().into_iter() };
        for name in visits {
            let recipe = &self.recipes[&name];
            if recipe.accessed.is_none() {
                let file = staged.next().unwrap_or_else(|| stage_in(stage_dir, &recipe.source))?;
                gags::load_gags_config(&name, &recipe.json, &file.path().to_string_lossy()).map_err(|e| e.to_string())?;
            }
            self.touch(&name);
        }
        Ok(())
    }

    fn trim(&mut self, stage_dir: Option<&Path>) -> Result<(), String> {
        if self.bytes <= self.limit { return Ok(()); }
        // The dependency has no remove-config API. Replace the private Arc
        // with one shared, empty DMI staged lazily from cached PNG bytes so
        // external deletion of /tmp or .stage can never brick GAGS.
        let empty_file = stage_in(stage_dir, empty_dmi_bytes()?)?;
        let empty = empty_file.path().to_string_lossy();
        while self.bytes > self.limit {
            let Some((&stamp, name)) = self.recent.first_key_value() else { break; };
            gags::load_gags_config(name, "{}", &empty).map_err(|e| e.to_string())?;
            let r = self.recipes.get_mut(name).unwrap();
            r.accessed = None;
            self.bytes -= r.cost;
            self.recent.remove(&stamp);
        }
        self.sources.retain(|_, s| s.strong_count() != 0);
        Ok(())
    }
}

// No other job may use a parked config or race the upstream cache clears.
// Restore the idle budget on successful calls, errors and upstream panics.
fn with_configs(stage_dir: Option<&Path>, run: impl FnOnce(&mut Configs) -> Result<String, String>) -> String {
    let _exclusive = ICONFORGE.write().unwrap_or_else(|e| e.into_inner());
    let mut configs = CONFIGS.lock().unwrap_or_else(|e| e.into_inner());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut configs)));
    let trim = configs.trim(stage_dir);
    clear_images();
    static REPORT: LazyLock<bool> = LazyLock::new(|| crate::settings::env_var_os("DMRUN_ICONFORGE_CACHE_STATS").is_some());
    if *REPORT {
        eprintln!("[iconforge-cache] configs={} resident_configs={} pixel_bytes={} limit={}",
            configs.recipes.len(), configs.recent.len(), configs.bytes, configs.limit);
    }
    match result {
        Ok(result) => trim.and(result).unwrap_or_else(|e| e),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[derive(Clone, Default)]
pub struct Gags {
    pub(crate) cache_dir: Option<Arc<Path>>,
    registered: Arc<Mutex<HashSet<String>>>,
}

impl Gags {
    fn stage_dir(&self) -> Option<PathBuf> {
        self.cache_dir.as_deref().map(|dir| dir.join(".stage"))
    }

    fn with_configs(
        &self,
        run: impl FnOnce(&mut Configs, Option<&Path>) -> Result<String, String>,
    ) -> String {
        let stage_dir = self.stage_dir();
        with_configs(stage_dir.as_deref(), |configs| run(configs, stage_dir.as_deref()))
    }

    pub fn load_config(&self, config: &str, json: &str, icon: &str) -> String {
        let mut loaded = false;
        let result = self.with_configs(|configs, stage_dir| {
            let ok = configs.load(config, json, icon, stage_dir)?;
            loaded = true;
            Ok(ok)
        });
        if loaded {
            self.registered.lock().unwrap_or_else(|e| e.into_inner()).insert(config.to_owned());
        }
        result
    }

    pub fn render_to_dmi(&self, config: &str, colors: &str, output: &str) -> String {
        let output_path = Path::new(output);
        // Check the persistent disk render cache BEFORE locking iconforge or staging temp files.
        if let Some(dir) = self.cache_dir.as_deref() {
            let cached_path = {
                let configs = CONFIGS.lock().unwrap_or_else(|e| e.into_inner());
                configs.render_key(config, colors).map(|key| dir.join(key))
            };
            if let Some(bytes) = cached_path.as_deref().and_then(read_render) {
                return publish_output(output_path, &bytes)
                    .map(|()| "OK".to_owned())
                    .unwrap_or_else(|e| e);
            }
        }
        self.with_configs(|configs, stage_dir| {
            let cache = self.cache_dir.as_ref().and_then(|dir|
                configs.render_key(config, colors).map(|key| dir.join(key)));
            self.render(configs, config, colors, output_path, cache.as_deref(), stage_dir)
        })
    }

    fn render(
        &self,
        configs: &mut Configs,
        config: &str,
        colors: &str,
        output: &Path,
        cache: Option<&Path>,
        stage_dir: Option<&Path>,
    ) -> Result<String, String> {
        // Generate on the same filesystem and publish atomically, so a reader or
        // a second job targeting the same output never sees a partial DMI.
        if let Some(bytes) = cache.and_then(read_render) {
            publish_output(output, &bytes)?;
            return Ok("OK".into());
        }
        let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let staging = tempfile::tempdir_in(parent).map_err(|e| e.to_string())?;
        let staged = staging.path().join("output.dmi");
        configs.activate(config, stage_dir)?;
        let result = gags::gags(config, colors, &staged.to_string_lossy()).map_err(|e| e.to_string())?;
        if let Some(path) = cache { let _ = save_render(path, &staged); }
        std::fs::rename(staged, output).map_err(|e| e.to_string())?;
        Ok(result)
    }

    /// Capture all GAGS recipes registered on this VM with deduplicated source DMI bytes.
    pub(crate) fn capture_snapshot(&self) -> GagsSnapshot {
        let initial: Vec<String> = {
            let reg = self.registered.lock().unwrap_or_else(|e| e.into_inner());
            if reg.is_empty() {
                return GagsSnapshot { sources: Vec::new(), recipes: Vec::new() };
            }
            reg.iter().cloned().collect()
        };
        let configs = CONFIGS.lock().unwrap_or_else(|e| e.into_inner());
        let mut names = std::collections::BTreeSet::new();
        let mut todo = initial;
        while let Some(name) = todo.pop() {
            if !configs.recipes.contains_key(&name) || !names.insert(name.clone()) {
                continue;
            }
            todo.extend(configs.recipes[&name].references.iter().cloned());
        }
        let mut source_indices: HashMap<[u8; 32], u32> = HashMap::default();
        let mut sources = Vec::new();
        let mut recipes = Vec::with_capacity(names.len());
        for name in names {
            let recipe = &configs.recipes[&name];
            let source_idx = match source_indices.get(&recipe.source_digest).copied() {
                Some(idx) => idx,
                None => {
                    let idx = sources.len() as u32;
                    source_indices.insert(recipe.source_digest, idx);
                    sources.push(recipe.source.as_ref().clone());
                    idx
                }
            };
            recipes.push(GagsRecipeSnapshot {
                name,
                json: recipe.json.clone(),
                source_idx,
                cost: recipe.cost as u64,
            });
        }
        GagsSnapshot { sources, recipes }
    }

    /// Restore captured GAGS recipes parked (`accessed = None`) so memory stays minimal
    /// and `activate()` decodes and loads them into iconforge on demand.
    pub(crate) fn restore_snapshot(&self, snapshot: &GagsSnapshot) -> Result<(), String> {
        if snapshot.recipes.is_empty() {
            return Ok(());
        }
        for recipe in &snapshot.recipes {
            if (recipe.source_idx as usize) >= snapshot.sources.len() {
                return Err(format!(
                    "GAGS snapshot recipe '{}' references out-of-bounds source index {} (sources={})",
                    recipe.name,
                    recipe.source_idx,
                    snapshot.sources.len()
                ));
            }
        }
        let prepared_sources: Vec<([u8; 32], Vec<u8>)> = snapshot
            .sources
            .iter()
            .map(|bytes| (Sha256::digest(bytes).into(), bytes.clone()))
            .collect();

        let _exclusive = ICONFORGE.write().unwrap_or_else(|e| e.into_inner());
        let mut configs = CONFIGS.lock().unwrap_or_else(|e| e.into_inner());
        let arcs: Vec<([u8; 32], Arc<Vec<u8>>)> = prepared_sources
            .into_iter()
            .map(|(digest, bytes)| {
                let arc = configs.sources.get(&digest).and_then(Weak::upgrade).unwrap_or_else(|| {
                    let arc = Arc::new(bytes);
                    configs.sources.insert(digest, Arc::downgrade(&arc));
                    arc
                });
                (digest, arc)
            })
            .collect();

        let mut reg = self.registered.lock().unwrap_or_else(|e| e.into_inner());
        for recipe in &snapshot.recipes {
            let (source_digest, ref source) = arcs[recipe.source_idx as usize];
            if let Some(old) = configs.recipes.remove(&recipe.name) {
                if let Some(stamp) = old.accessed {
                    configs.recent.remove(&stamp);
                    configs.bytes -= old.cost;
                }
            }
            let fingerprint = recipe_fingerprint(source_digest, &recipe.json);
            let references = parse_references(&recipe.json);
            configs.recipes.insert(
                recipe.name.clone(),
                Recipe {
                    json: recipe.json.clone(),
                    references,
                    source: Arc::clone(source),
                    source_digest,
                    fingerprint,
                    cost: usize::try_from(recipe.cost).unwrap_or(usize::MAX),
                    accessed: None,
                },
            );
            reg.insert(recipe.name.clone());
        }
        configs.sources.retain(|_, s| s.strong_count() != 0);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn evict_and_forget_for_test(&self, name: &str) {
        let stage_dir = self.stage_dir();
        let _exclusive = ICONFORGE.write().unwrap_or_else(|e| e.into_inner());
        let mut configs = CONFIGS.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(empty_bytes) = empty_dmi_bytes() {
            if let Ok(empty_file) = stage_in(stage_dir.as_deref(), empty_bytes) {
                let _ = gags::load_gags_config(name, "{}", &empty_file.path().to_string_lossy());
            }
        }
        if let Some(old) = configs.recipes.remove(name) {
            if let Some(stamp) = old.accessed {
                configs.recent.remove(&stamp);
                configs.bytes -= old.cost;
            }
        }
        configs.sources.retain(|_, s| s.strong_count() != 0);
        clear_images();
        self.registered.lock().unwrap_or_else(|e| e.into_inner()).remove(name);
    }

    #[cfg(test)]
    pub(crate) fn recipe_resident_for_test(name: &str) -> Option<bool> {
        let configs = CONFIGS.lock().unwrap_or_else(|e| e.into_inner());
        configs.recipes.get(name).map(|r| r.accessed.is_some())
    }
}

// Keep the checksum in the same atomic record as the pixels. Never link a
// cache inode to the public output: DM code is allowed to modify that file.
fn read_render(path: &Path) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut expected = [0; 32];
    file.read_exact(&mut expected).ok()?;
    let mut bytes = Vec::new();
    file.take(dm::dmi::MAX_PNG_BYTES as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= dm::dmi::MAX_PNG_BYTES && Sha256::digest(&bytes)[..] == expected).then_some(bytes)
}

fn save_render(path: &Path, staged: &Path) -> std::io::Result<()> {
    let bytes = dm::dmi::read_png(staged)?;
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&Sha256::digest(&bytes))?;
    file.write_all(&bytes)?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
pub(crate) const TEST_CONFIG: &str = r#"{"painted":[{"type":"icon_state","icon_state":"white","blend_mode":"overlay","color_ids":[1]}]}"#;

#[cfg(test)]
pub(crate) fn write_test_icon(path: &Path) {
    use crate::icons::{write_dmi, Icon, Sprite};
    let mut sprite = Sprite::empty(2, 2);
    sprite.map_pixels(|_| lodepng::RGBA::new(255, 255, 255, 255));
    write_dmi(path, &Icon { w: 2, h: 2, states: vec![("white".into(), sprite)] }).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iconforge_cleanup_skips_active_cache_users() {
        with_cache(|| assert_eq!(cleanup(), "Skipped, cache in use"));
    }

    #[test]
    fn gags_applies_runtime_multiply_tint() {
        use crate::icons::{self, Blend};
        let root = tempfile::tempdir().unwrap();
        let config = root.path().to_str().unwrap();
        let source = root.path().join("base.dmi");
        write_test_icon(&source);
        let gags = Gags::default();
        assert_eq!(gags.load_config(config, TEST_CONFIG, source.to_str().unwrap()), "OK");
        let output = root.path().join("nested/output.dmi");
        let output = output.to_str().unwrap();
        assert_eq!(gags.render_to_dmi(config, "#6080a0", output), "OK");
        let base = icons::load(source.to_str().unwrap()).unwrap();
        let rendered = icons::load(output).unwrap();
        let tint = icons::parse_color("#6080a0").unwrap();
        let mode = Blend::from_name("multiply").unwrap();
        let expected = icons::blend_color(base.state("white").unwrap().at(0, 0)[0], tint, mode);
        assert_eq!(rendered.state("painted").unwrap().at(0, 0)[0], expected);
    }

    #[test]
    fn evicted_reference_uses_the_loaded_pixels_after_source_deletion() {
        let gags = Gags::default();
        let root = tempfile::tempdir().unwrap();
        let icon = root.path().join("base.dmi");
        write_test_icon(&icon);
        let base = root.path().join("child").to_string_lossy().into_owned();
        let parent = root.path().join("parent").to_string_lossy().into_owned();
        let json = serde_json::json!({"ref": [{"type":"reference","reference_type":base,
            "icon_state":"painted","blend_mode":"overlay"}]}).to_string();
        let before = root.path().join("before.dmi");
        let after = root.path().join("after.dmi");
        assert_eq!(gags.load_config(&base, TEST_CONFIG, icon.to_str().unwrap()), "OK");
        assert_eq!(gags.load_config(&parent, &json, icon.to_str().unwrap()), "OK");
        assert_eq!(gags.render_to_dmi(&parent, "#6080a0", before.to_str().unwrap()), "OK");
        std::fs::remove_file(icon).unwrap();
        assert_eq!(gags.with_configs(|configs, stage_dir| {
            let limit = configs.limit;
            configs.limit = 0;
            let result = configs.trim(stage_dir);
            configs.limit = limit;
            result?;
            assert_eq!(configs.bytes, 0);
            Ok(String::new())
        }), "");
        assert_eq!(gags.render_to_dmi(&parent, "#6080a0", after.to_str().unwrap()), "OK");
        assert_eq!(std::fs::read(before).unwrap(), std::fs::read(after).unwrap());
    }

    #[test]
    fn disk_render_tracks_child_recipe_and_repairs_damaged_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let gags = Gags { cache_dir: Some(cache.clone().into()), ..Default::default() };
        let src = dir.path().join("base.dmi");
        write_test_icon(&src);
        let src = src.to_str().unwrap();
        let child = format!("{}/child", dir.path().display());
        let parent = format!("{}/parent", dir.path().display());
        let json = serde_json::json!({"ref": [{"type":"reference","reference_type":child,
            "icon_state":"painted","blend_mode":"overlay"}]}).to_string();
        assert_eq!(gags.load_config(&child, TEST_CONFIG, src), "OK");
        assert_eq!(gags.load_config(&parent, &json, src), "OK");
        let output = dir.path().join("result.dmi");
        let render = || {
            assert_eq!(gags.render_to_dmi(&parent, "#6080a0", output.to_str().unwrap()), "OK");
            std::fs::read(&output).unwrap()
        };
        let render_files = || {
            cache
                .read_dir()
                .unwrap()
                .map(|e| e.unwrap())
                .filter(|e| e.file_type().unwrap().is_file())
                .map(|e| e.path())
                .collect::<Vec<_>>()
        };
        let cold = render();
        let record = render_files().into_iter().next().unwrap();
        std::fs::write(&output, b"changed by game").unwrap();
        assert_eq!(render(), cold);
        std::fs::write(&record, b"incomplete").unwrap();
        assert_eq!(render(), cold);
        assert_eq!(read_render(&record).unwrap(), cold);
        let changed = TEST_CONFIG.replace("[1]", r##"["#ff0000"]"##);
        assert_eq!(gags.load_config(&child, &changed, src), "OK");
        assert_ne!(render(), cold);
        assert_eq!(render_files().len(), 2);
    }

    #[test]
    fn gags_recovers_after_staging_dir_deletion_and_trim() {
        use crate::icons::{self, Blend};
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let gags = Gags { cache_dir: Some(cache.clone().into()), ..Default::default() };
        let src = dir.path().join("base.dmi");
        write_test_icon(&src);
        let config = format!("{}/resilient", dir.path().display());

        // 1. Load config and render once.
        assert_eq!(gags.load_config(&config, TEST_CONFIG, src.to_str().unwrap()), "OK");
        let first_out = dir.path().join("first.dmi");
        assert_eq!(gags.render_to_dmi(&config, "#6080a0", first_out.to_str().unwrap()), "OK");

        // 2. Delete every file in the staging dir (and remove the staging dir itself).
        //    A persistent disk cache hit must succeed BEFORE touching iconforge or `.stage`.
        let stage_dir = cache.join(".stage");
        if stage_dir.exists() {
            for entry in std::fs::read_dir(&stage_dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    std::fs::remove_dir_all(&path).unwrap();
                } else {
                    std::fs::remove_file(&path).unwrap();
                }
            }
            std::fs::remove_dir_all(&stage_dir).unwrap();
        }
        let hit_out = dir.path().join("hit.dmi");
        assert_eq!(
            with_cache(|| gags.render_to_dmi(&config, "#6080a0", hit_out.to_str().unwrap())),
            "OK"
        );
        assert_eq!(std::fs::read(&hit_out).unwrap(), std::fs::read(&first_out).unwrap());
        assert!(!stage_dir.exists(), "disk cache hit must not recreate .stage");

        // 3. Force `trim()` with `limit = 0` so eviction must stage a fresh empty DMI.
        assert_eq!(gags.with_configs(|configs, stage_dir| {
            let limit = configs.limit;
            configs.limit = 0;
            let result = configs.trim(stage_dir);
            configs.limit = limit;
            result?;
            assert_eq!(configs.bytes, 0);
            Ok(String::new())
        }), "");

        // Delete the staging dir AGAIN right before rendering an uncached color!
        if stage_dir.exists() {
            std::fs::remove_dir_all(&stage_dir).unwrap();
        }

        // 3. Render a brand-new uncached color -> must recreate .stage on demand,
        //    reactivate the evicted config, and produce valid multiply-tinted DMI output!
        let second_out = dir.path().join("second.dmi");
        assert_eq!(gags.render_to_dmi(&config, "#20c040", second_out.to_str().unwrap()), "OK");
        let base = icons::load(src.to_str().unwrap()).unwrap();
        let rendered = icons::load(second_out.to_str().unwrap()).unwrap();
        let tint = icons::parse_color("#20c040").unwrap();
        let expected = icons::blend_color(
            base.state("white").unwrap().at(0, 0)[0],
            tint,
            Blend::from_name("multiply").unwrap(),
        );
        assert_eq!(rendered.state("painted").unwrap().at(0, 0)[0], expected);
    }

    #[test]
    fn gags_reports_stock_missing_config_error_and_leaves_no_output() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().to_str().unwrap();
        let path = root.path().join("generated.dmi");
        let output = path.to_str().unwrap();
        assert_eq!(Gags::default().render_to_dmi(config, "#123456", output), format!(
            "IconForge error: Provided config_path {config} has not been loaded by iconforge_load_gags_config!"
        ));
        assert!(!path.exists());
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }
}
