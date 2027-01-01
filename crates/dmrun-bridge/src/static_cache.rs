//! On-disk cache for static resources announced by one DreamDaemon endpoint.
//! Sessions import only the resource IDs in their own startup table.
//!
//! Layout (`v2`):
//! - Each cached entry stores raw resource bytes (no prepended header), so
//!   restoring into a session directory and storing newly installed files can
//!   use zero-copy `std::fs::hard_link` with atomic `copy` fallback on `EXDEV`.
//! - `ICON (3)` -> `03-{id:08x}`
//! - `SOUND (2)` -> `02-{id:08x}.{ext}`
//! - Browser media -> `{kind:02x}-{id:08x}`
//! - `index.v2` caches `(kind, id, ext_idx, size, mtime, ino)` with a CRC32
//!   trailer so warm hits verify metadata and skip re-reading / re-CRCing files.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use super::resources::{
    is_preloaded_kind, ICON, MAX_BROWSER_MEDIA, MAX_ICON, MAX_SOUND, SOUND, SOUND_EXTENSIONS,
};
use dmrun_protocol::byond_resources::update_content_id;

const MAX_BYTES: u64 = 1 << 30;
const INDEX_FILE: &str = "index.v2";
const HTTP_PRELOAD_MARKER_FILE: &str = "http_preloads.txt";
const MAX_HTTP_PRELOAD_MARKERS: usize = 16;
const INDEX_MAGIC: &[u8; 8] = b"DMSC\x02\0\0\0";
const INDEX_RECORD_LEN: usize = 34;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IndexEntry {
    ext_idx: u8,
    size: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    ino: u64,
}

impl IndexEntry {
    fn from_meta(ext_idx: u8, meta: &fs::Metadata) -> Self {
        let (mtime_secs, mtime_nanos) = meta
            .modified()
            .ok()
            .map(|t| match t.duration_since(UNIX_EPOCH) {
                Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
                Err(e) => (-(e.duration().as_secs() as i64), e.duration().subsec_nanos()),
            })
            .unwrap_or((0, 0));
        #[cfg(unix)]
        let ino = {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        };
        #[cfg(not(unix))]
        let ino = 0;
        Self {
            ext_idx,
            size: meta.len(),
            mtime_secs,
            mtime_nanos,
            ino,
        }
    }

    fn matches(&self, meta: &fs::Metadata) -> bool {
        let observed = Self::from_meta(self.ext_idx, meta);
        self.size == observed.size
            && self.mtime_secs == observed.mtime_secs
            && self.mtime_nanos == observed.mtime_nanos
            && self.ino == observed.ino
    }
}

#[derive(Default)]
struct IndexFlushState {
    dirty: usize,
    last_flush: Option<Instant>,
}

const LIVE_INDEX_FLUSH_BATCH: usize = 16;
const LIVE_INDEX_FLUSH_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct StaticCache {
    dir: PathBuf,
    index: Arc<Mutex<HashMap<(u8, u32), IndexEntry>>>,
    last_live_prune: Arc<Mutex<Option<Instant>>>,
    index_flush: Arc<Mutex<IndexFlushState>>,
}

impl StaticCache {
    pub fn default_root() -> Option<PathBuf> {
        let os_cache = std::env::var_os(if cfg!(windows) {
            "LOCALAPPDATA"
        } else {
            "XDG_CACHE_HOME"
        })
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".cache")))?;
        Some(os_cache.join("dmrun").join("bridge"))
    }

    fn resolve_root(
        env_override: Option<std::ffi::OsString>,
        root_override: Option<&Path>,
    ) -> Option<PathBuf> {
        env_override
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                root_override
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
            })
            .or_else(Self::default_root)
    }

    pub fn for_upstream(upstream: &str) -> io::Result<Option<Self>> {
        Self::for_upstream_in(None, upstream)
    }

    pub fn for_upstream_in(
        root_override: Option<&Path>,
        upstream: &str,
    ) -> io::Result<Option<Self>> {
        let root = Self::resolve_root(
            dmrun_core::settings::env_var_os("DMRUN_BRIDGE_CACHE_DIR"),
            root_override,
        );
        let Some(root) = root else { return Ok(None) };
        let address = upstream
            .trim()
            .trim_start_matches("byond://")
            .to_ascii_lowercase();
        let namespace = format!("{:x}", Sha256::digest(address));
        Self::open(root.join("v2").join(namespace)).map(Some)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn open(dir: PathBuf) -> io::Result<Self> {
        create_private_dir(&dir)?;
        let index = load_index(&dir.join(INDEX_FILE));
        Ok(Self {
            dir,
            index: Arc::new(Mutex::new(index)),
            last_live_prune: Arc::default(),
            index_flush: Arc::default(),
        })
    }

    /// Create a temporary session root on the same filesystem as this cache
    /// (`<cache_root>/sessions/bridge-*`) so `hard_link` never hits `EXDEV`.
    pub fn sessions_tempdir(&self) -> io::Result<tempfile::TempDir> {
        let root = self
            .dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(&self.dir);
        let sessions = root.join("sessions");
        create_private_dir(&sessions)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("bridge-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        builder.tempdir_in(sessions)
    }

    fn path_with_ext(&self, (kind, id): (u8, u32), ext_idx: u8) -> Option<PathBuf> {
        if kind == SOUND {
            let ext = SOUND_EXTENSIONS.get(ext_idx as usize)?;
            Some(self.dir.join(format!("{kind:02x}-{id:08x}.{ext}")))
        } else {
            Some(self.dir.join(format!("{kind:02x}-{id:08x}")))
        }
    }

    fn dest_name((kind, id): (u8, u32), ext_idx: u8) -> Option<(usize, String)> {
        match kind {
            ICON => Some((MAX_ICON, format!("{id:08x}.dmi"))),
            SOUND => {
                let ext = SOUND_EXTENSIONS.get(ext_idx as usize)?;
                Some((MAX_SOUND, format!("{id:08x}.{ext}")))
            }
            _ => Some((MAX_BROWSER_MEDIA, format!("{kind:02x}-{id:08x}.bin"))),
        }
    }

    fn find_unindexed_sound(&self, id: u32) -> Option<(u8, PathBuf)> {
        for (idx, ext) in SOUND_EXTENSIONS.iter().enumerate() {
            let path = self.dir.join(format!("{SOUND:02x}-{id:08x}.{ext}"));
            if path.is_file() {
                return Some((idx as u8, path));
            }
        }
        None
    }

    /// Restore to a private session directory using zero-copy `hard_link`
    /// (falling back to atomic `copy` on `EXDEV`). Trusts the verified index
    /// when file size, mtime, and inode match, and falls back to full content
    /// verification on any mismatch or missing index entry.
    pub(super) fn restore(
        &self,
        key: (u8, u32),
        dir: &Path,
        bytes: &mut Vec<u8>,
    ) -> io::Result<Option<String>> {
        let indexed = self.index.lock().unwrap().get(&key).copied();
        let (ext_idx, cache_path) = if let Some(entry) = indexed {
            let Some(path) = self.path_with_ext(key, entry.ext_idx) else {
                return Ok(None);
            };
            (entry.ext_idx, path)
        } else if key.0 == SOUND {
            let Some((ext_idx, path)) = self.find_unindexed_sound(key.1) else {
                return Ok(None);
            };
            (ext_idx, path)
        } else {
            let Some(path) = self.path_with_ext(key, 0) else {
                return Ok(None);
            };
            (0, path)
        };
        let Some((limit, name)) = Self::dest_name(key, ext_idx) else {
            return Ok(None);
        };

        let meta = match fs::metadata(&cache_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if indexed.is_some() {
                    self.index.lock().unwrap().remove(&key);
                }
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > limit as u64 {
            if indexed.is_some() {
                self.index.lock().unwrap().remove(&key);
            }
            return Ok(None);
        }

        // Fast path: metadata matches the verified index entry — skip reading
        // and re-CRCing, and hard-link directly into the session directory.
        if indexed.is_some_and(|entry| entry.matches(&meta)) {
            fs::create_dir_all(dir)?;
            match link_or_copy(&cache_path, &dir.join(&name)) {
                Ok(()) => return Ok(Some(name)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.index.lock().unwrap().remove(&key);
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }

        // Slow path: unindexed entry or external modification — verify content ID.
        let file = match File::open(&cache_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let open_meta = file.metadata()?;
        bytes.clear();
        file.take(limit as u64 + 1).read_to_end(bytes)?;
        if bytes.is_empty() || bytes.len() > limit || update_content_id(u32::MAX, bytes) != key.1 {
            if indexed.is_some() {
                self.index.lock().unwrap().remove(&key);
            }
            return Ok(None);
        }
        self.index
            .lock()
            .unwrap()
            .insert(key, IndexEntry::from_meta(ext_idx, &open_meta));
        fs::create_dir_all(dir)?;
        let dest = dir.join(&name);
        if fs::hard_link(&cache_path, &dest).is_err() {
            let mut staged = NamedTempFile::new_in(dir)?;
            staged.write_all(bytes)?;
            staged.persist(dest)?;
        }
        Ok(Some(name))
    }

    /// Store a file whose content ID (`update_content_id(u32::MAX, bytes) == key.1`)
    /// and format have already been validated by the caller. Uses zero-copy
    /// `hard_link` (fallback to atomic copy on `EXDEV`) without re-reading the file.
    pub(super) fn store_verified(&self, key: (u8, u32), source: &Path) -> io::Result<bool> {
        let Some((ext_idx, limit)) = Self::ext_and_limit(key, source) else {
            return Ok(false);
        };
        let meta = fs::metadata(source)?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > limit as u64 {
            return Ok(false);
        }
        let Some(dest) = self.path_with_ext(key, ext_idx) else {
            return Ok(false);
        };
        link_or_copy_into_cache(source, &self.dir, &dest)?;
        if let Ok(dest_meta) = fs::metadata(&dest) {
            self.index
                .lock()
                .unwrap()
                .insert(key, IndexEntry::from_meta(ext_idx, &dest_meta));
        }
        Ok(true)
    }

    /// Publish after reading and verifying the content ID of `source`.
    /// Still uses zero-copy `hard_link` into the cache when on the same filesystem.
    #[cfg(test)]
    pub(super) fn store(
        &self,
        key: (u8, u32),
        source: &Path,
        bytes: &mut Vec<u8>,
    ) -> io::Result<bool> {
        let Some((ext_idx, limit)) = Self::ext_and_limit(key, source) else {
            return Ok(false);
        };
        bytes.clear();
        File::open(source)?
            .take(limit as u64 + 1)
            .read_to_end(bytes)?;
        if bytes.is_empty() || bytes.len() > limit || update_content_id(u32::MAX, bytes) != key.1 {
            return Ok(false);
        }
        let Some(dest) = self.path_with_ext(key, ext_idx) else {
            return Ok(false);
        };
        if link_into_cache_atomic(source, &self.dir, &dest).is_err() {
            let mut staged = NamedTempFile::new_in(&self.dir)?;
            staged.write_all(bytes)?;
            staged.persist(&dest)?;
        }
        if let Ok(dest_meta) = fs::metadata(&dest) {
            self.index
                .lock()
                .unwrap()
                .insert(key, IndexEntry::from_meta(ext_idx, &dest_meta));
        }
        let _ = self.flush_index();
        Ok(true)
    }

    fn ext_and_limit(key: (u8, u32), source: &Path) -> Option<(u8, usize)> {
        let ext = source
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        let ext_idx = if key.0 == SOUND {
            SOUND_EXTENSIONS.iter().position(|&item| item == ext)? as u8
        } else {
            0
        };
        let limit = match key.0 {
            ICON => MAX_ICON,
            SOUND => MAX_SOUND,
            _ => MAX_BROWSER_MEDIA,
        };
        Some((ext_idx, limit))
    }

    /// Debounce index rewrites for bursty live resource stores.
    pub(super) fn flush_index_debounced(&self) -> io::Result<()> {
        let should_flush = {
            let mut state = self.index_flush.lock().unwrap();
            state.dirty += 1;
            state.dirty >= LIVE_INDEX_FLUSH_BATCH
                || state
                    .last_flush
                    .is_none_or(|t| t.elapsed() >= LIVE_INDEX_FLUSH_INTERVAL)
        };
        if should_flush {
            self.flush_index()?;
        }
        Ok(())
    }

    pub(super) fn flush_if_dirty(&self) {
        let dirty = self.index_flush.lock().unwrap().dirty > 0;
        if dirty {
            let _ = self.flush_index();
        }
    }

    /// Atomically persist the verified metadata index so subsequent sessions
    /// can restore via fast metadata + `hard_link` without re-hashing.
    pub(super) fn flush_index(&self) -> io::Result<()> {
        let entries: Vec<((u8, u32), IndexEntry)> = {
            let guard = self.index.lock().unwrap();
            guard.iter().map(|(&k, &v)| (k, v)).collect()
        };
        let mut buf = Vec::with_capacity(INDEX_MAGIC.len() + entries.len() * INDEX_RECORD_LEN + 4);
        buf.extend_from_slice(INDEX_MAGIC);
        for ((kind, id), entry) in entries {
            buf.push(kind);
            buf.extend_from_slice(&id.to_le_bytes());
            buf.push(entry.ext_idx);
            buf.extend_from_slice(&entry.size.to_le_bytes());
            buf.extend_from_slice(&entry.mtime_secs.to_le_bytes());
            buf.extend_from_slice(&entry.mtime_nanos.to_le_bytes());
            buf.extend_from_slice(&entry.ino.to_le_bytes());
        }
        let crc = update_content_id(u32::MAX, &buf);
        buf.extend_from_slice(&crc.to_le_bytes());
        let mut staged = NamedTempFile::new_in(&self.dir)?;
        staged.write_all(&buf)?;
        staged.persist(self.dir.join(INDEX_FILE))?;
        let mut state = self.index_flush.lock().unwrap();
        state.dirty = 0;
        state.last_flush = Some(Instant::now());
        Ok(())
    }

    /// Keep the latest downloads per endpoint. Session copies/hard-links are
    /// unaffected by pruning, including when a second gateway uses the same dir.
    pub(super) fn prune(&self) -> io::Result<()> {
        let mut entries = Vec::new();
        let mut size = 0;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(key) = parse_cache_filename(name.to_str()) else {
                continue;
            };
            if !entry.file_type()?.is_file() {
                continue;
            }
            let meta = entry.metadata()?;
            size += meta.len();
            entries.push((meta.modified()?, meta.len(), key, entry.path()));
        }
        if size <= MAX_BYTES {
            return Ok(());
        }
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.3.cmp(&b.3)));
        let mut evicted = Vec::new();
        for (_, bytes, key, path) in entries {
            match fs::remove_file(path) {
                Ok(()) => evicted.push(key),
                Err(error) if error.kind() == io::ErrorKind::NotFound => evicted.push(key),
                Err(error) => return Err(error),
            }
            size -= bytes;
            if size <= MAX_BYTES {
                break;
            }
        }
        if !evicted.is_empty() {
            let mut index = self.index.lock().unwrap();
            for key in evicted {
                index.remove(&key);
            }
            drop(index);
            let _ = fs::remove_file(self.dir.join(HTTP_PRELOAD_MARKER_FILE));
            let _ = self.flush_index();
        }
        Ok(())
    }

    pub(super) fn prune_live(&self) {
        let mut last = self.last_live_prune.lock().unwrap();
        if last.is_none_or(|at| at.elapsed() >= Duration::from_secs(30)) {
            *last = Some(Instant::now());
            drop(last);
            let cache = self.clone();
            let _ = std::thread::Builder::new()
                .name("dmrun-cache-prune".into())
                .spawn(move || {
                    let _ = cache.prune();
                });
        }
    }

    pub(super) fn has_imported_http_preload(&self, url: &str) -> bool {
        let Ok(content) = fs::read_to_string(self.dir.join(HTTP_PRELOAD_MARKER_FILE)) else {
            return false;
        };
        content.lines().any(|line| line.trim() == url)
    }

    pub(super) fn record_imported_http_preload(&self, url: &str) {
        if url.is_empty() || url.contains(['\r', '\n']) {
            return;
        }
        let path = self.dir.join(HTTP_PRELOAD_MARKER_FILE);
        let mut urls: Vec<String> = fs::read_to_string(&path)
            .ok()
            .map(|s| {
                s.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && *l != url)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        urls.push(url.to_owned());
        if urls.len() > MAX_HTTP_PRELOAD_MARKERS {
            let drop_count = urls.len() - MAX_HTTP_PRELOAD_MARKERS;
            urls.drain(..drop_count);
        }
        let payload = urls.join("\n") + "\n";
        if let Ok(mut staged) = NamedTempFile::new_in(&self.dir) {
            if staged.write_all(payload.as_bytes()).is_ok() {
                let _ = staged.persist(path);
            }
        }
    }
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut dirs = fs::DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dirs.mode(0o700);
    }
    dirs.create(dir)
}

fn parse_cache_filename(name: Option<&str>) -> Option<(u8, u32)> {
    let (kind_hex, rest) = name?.split_once('-')?;
    if kind_hex.len() != 2 {
        return None;
    }
    let kind = u8::from_str_radix(kind_hex, 16).ok()?;
    if kind != 0 && !is_preloaded_kind(kind) {
        return None;
    }
    let id_hex = if kind == SOUND {
        let (id, ext) = rest.split_once('.')?;
        if !SOUND_EXTENSIONS.contains(&ext) {
            return None;
        }
        id
    } else {
        rest
    };
    if id_hex.len() != 8 || !id_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let id = u32::from_str_radix(id_hex, 16).ok()?;
    Some((kind, id))
}

fn load_index(path: &Path) -> HashMap<(u8, u32), IndexEntry> {
    let Ok(data) = fs::read(path) else {
        return HashMap::new();
    };
    if data.len() < INDEX_MAGIC.len() + 4 || !data.starts_with(INDEX_MAGIC) {
        return HashMap::new();
    }
    let payload = &data[..data.len() - 4];
    let stored_crc = u32::from_le_bytes(data[data.len() - 4..].try_into().unwrap());
    if update_content_id(u32::MAX, payload) != stored_crc {
        return HashMap::new();
    }
    let records = &payload[INDEX_MAGIC.len()..];
    if records.len() % INDEX_RECORD_LEN != 0 {
        return HashMap::new();
    }
    let mut map = HashMap::with_capacity(records.len() / INDEX_RECORD_LEN);
    for rec in records.chunks_exact(INDEX_RECORD_LEN) {
        let kind = rec[0];
        let id = u32::from_le_bytes(rec[1..5].try_into().unwrap());
        let ext_idx = rec[5];
        let size = u64::from_le_bytes(rec[6..14].try_into().unwrap());
        let mtime_secs = i64::from_le_bytes(rec[14..22].try_into().unwrap());
        let mtime_nanos = u32::from_le_bytes(rec[22..26].try_into().unwrap());
        let ino = u64::from_le_bytes(rec[26..34].try_into().unwrap());
        map.insert(
            (kind, id),
            IndexEntry {
                ext_idx,
                size,
                mtime_secs,
                mtime_nanos,
                ino,
            },
        );
    }
    map
}

fn link_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Err(err),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(dst);
            match fs::hard_link(src, dst) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Err(e),
                Err(_) => atomic_copy(src, dst),
            }
        }
        Err(_) => atomic_copy(src, dst),
    }
}

fn link_into_cache_atomic(src: &Path, cache_dir: &Path, dst: &Path) -> io::Result<()> {
    match fs::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            // Atomically swap a new hard link over the old directory entry so
            // existing readers/sessions keep their old inode untouched.
            let tmp = cache_dir.join(format!(".link-{}", uuid::Uuid::new_v4()));
            fs::hard_link(src, &tmp)?;
            if let Err(err) = fs::rename(&tmp, dst) {
                let _ = fs::remove_file(&tmp);
                return Err(err);
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn link_or_copy_into_cache(src: &Path, cache_dir: &Path, dst: &Path) -> io::Result<()> {
    match link_into_cache_atomic(src, cache_dir, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Err(err),
        Err(_) => atomic_copy(src, dst),
    }
}

fn atomic_copy(src: &Path, dst: &Path) -> io::Result<()> {
    let dir = dst.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "destination path has no parent")
    })?;
    let mut reader = File::open(src)?;
    let mut staged = NamedTempFile::new_in(dir)?;
    io::copy(&mut reader, &mut staged)?;
    staged.persist(dst).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_link_store_and_restore_share_inode_and_skip_rehashing() -> io::Result<()> {
        let base = tempfile::tempdir()?;
        let cache_dir = base.path().join("cache");
        let src_dir = base.path().join("src");
        let restore_dir = base.path().join("restore");
        fs::create_dir_all(&src_dir)?;

        let icon_bytes = include_bytes!("../../../tests/native/equipment.dmi");
        let icon_id = update_content_id(u32::MAX, icon_bytes);
        let src_icon = src_dir.join(format!("{icon_id:08x}.dmi"));
        fs::write(&src_icon, icon_bytes)?;

        let sound_bytes = b"OggS hardlink test audio";
        let sound_id = update_content_id(u32::MAX, sound_bytes);
        let src_sound = src_dir.join(format!("{sound_id:08x}.ogg"));
        fs::write(&src_sound, sound_bytes)?;

        let cache = StaticCache::open(cache_dir.clone())?;
        assert!(cache.store_verified((ICON, icon_id), &src_icon)?);
        assert!(cache.store_verified((SOUND, sound_id), &src_sound)?);
        cache.flush_index()?;

        // Reopen from disk to ensure `index.v2` drives the fast path.
        let warm = StaticCache::open(cache_dir.clone())?;
        let mut scratch = Vec::new();
        let restored_icon = warm.restore((ICON, icon_id), &restore_dir, &mut scratch)?.unwrap();
        let restored_sound = warm.restore((SOUND, sound_id), &restore_dir, &mut scratch)?.unwrap();
        assert_eq!(restored_icon, format!("{icon_id:08x}.dmi"));
        assert_eq!(restored_sound, format!("{sound_id:08x}.ogg"));
        // Fast path must not read file contents into `scratch`.
        assert!(scratch.is_empty());

        let cached_icon = cache_dir.join(format!("03-{icon_id:08x}"));
        let restored_icon_path = restore_dir.join(&restored_icon);
        assert_eq!(fs::read(&restored_icon_path)?, icon_bytes);
        assert_eq!(fs::read(restore_dir.join(&restored_sound))?, sound_bytes);

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::metadata(&src_icon)?.ino(),
                fs::metadata(&cached_icon)?.ino(),
                "store_verified should hard-link on the same filesystem"
            );
            assert_eq!(
                fs::metadata(&cached_icon)?.ino(),
                fs::metadata(&restored_icon_path)?.ino(),
                "restore should hard-link on the same filesystem"
            );
        }

        // Corrupting a cached file on disk invalidates the index metadata check and triggers a miss.
        // Replace with a distinct corrupted file so `src_icon` remains intact.
        let _ = fs::remove_file(&cached_icon);
        fs::write(&cached_icon, b"corrupt")?;
        let after_corrupt = StaticCache::open(cache_dir.clone())?;
        assert_eq!(after_corrupt.restore((ICON, icon_id), &restore_dir, &mut scratch)?, None);

        // `store` verifies content ID, rejects mismatched IDs, and re-populates via hard-link.
        assert!(!after_corrupt.store((ICON, icon_id ^ 1), &src_icon, &mut scratch)?);
        assert!(after_corrupt.store((ICON, icon_id), &src_icon, &mut scratch)?);
        let reloaded = StaticCache::open(cache_dir)?;
        scratch.clear();
        assert_eq!(
            reloaded.restore((ICON, icon_id), &restore_dir, &mut scratch)?.as_deref(),
            Some(format!("{icon_id:08x}.dmi").as_str())
        );
        assert!(scratch.is_empty());
        Ok(())
    }

    #[test]
    fn parse_cache_filename_handles_icons_sounds_and_ignores_index() {
        assert_eq!(parse_cache_filename(Some("03-1234abcd")), Some((ICON, 0x1234_abcd)));
        assert_eq!(parse_cache_filename(Some("02-deadbeef.ogg")), Some((SOUND, 0xdead_beef)));
        assert_eq!(parse_cache_filename(Some("06-00000001")), Some((6, 1)));
        assert_eq!(parse_cache_filename(Some("index.v2")), None);
        assert_eq!(parse_cache_filename(Some("02-deadbeef.exe")), None);
        assert_eq!(parse_cache_filename(Some("02-deadbeef")), None);
    }

    #[test]
    fn root_resolution_precedence_and_for_upstream_in_namespace_layout() -> io::Result<()> {
        let base = tempfile::tempdir()?;
        let env_dir = base.path().join("env-bridge");
        let override_dir = base.path().join("override-bridge");

        // Precedence: env > root_override > default_root()
        assert_eq!(
            StaticCache::resolve_root(
                Some(env_dir.as_os_str().to_owned()),
                Some(override_dir.as_path()),
            ),
            Some(env_dir.clone())
        );
        assert_eq!(
            StaticCache::resolve_root(
                Some(std::ffi::OsString::new()),
                Some(override_dir.as_path()),
            ),
            Some(override_dir.clone())
        );
        assert_eq!(
            StaticCache::resolve_root(None, Some(Path::new(""))),
            StaticCache::default_root()
        );
        assert_eq!(
            StaticCache::resolve_root(None, None),
            StaticCache::default_root()
        );

        // When DMRUN_BRIDGE_CACHE_DIR is unset, for_upstream_in places v2/<sha256> and sessions/ under override_dir.
        if dmrun_core::settings::env_var_os("DMRUN_BRIDGE_CACHE_DIR")
            .filter(|p| !p.is_empty())
            .is_none()
        {
            let cache = StaticCache::for_upstream_in(
                Some(override_dir.as_path()),
                "byond://Station.Example:1337",
            )?
            .expect("static cache opens under override dir");
            let expected_ns = format!("{:x}", Sha256::digest("station.example:1337"));
            assert_eq!(cache.dir(), override_dir.join("v2").join(&expected_ns));
            assert!(cache.dir().is_dir());

            let session_tmp = cache.sessions_tempdir()?;
            assert!(
                session_tmp.path().starts_with(override_dir.join("sessions")),
                "sessions_tempdir must sit under <root>/sessions, got {}",
                session_tmp.path().display()
            );
        }
        Ok(())
    }
}
