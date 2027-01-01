//! Unified cross-platform server resource cache path resolution, validation,
//! writability probing, safe clearing scope, disk usage sizing, and OS folder opening.
//!
//! Covers all 4 persistent server resource caches atomically:
//! - Sprite & font disk cache (`dmrun-assets`)
//! - Audio disk cache (`dmrun-audio`)
//! - WebView UI proxy asset disk cache (`dmrun-client/asset_cache` or `<root>/dmrun-ui-cache`)
//! - Embedded BYOND loopback bridge static cache (`<bridge_os_cache>/dmrun/bridge` or `<root>/dmrun-bridge`)

use crate::ui::i18n::UiLocale;
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static WRITE_PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Maximum directory recursion depth when measuring cache disk usage.
const MAX_CACHE_SIZE_SCAN_DEPTH: usize = 5;

/// Strip Windows extended-length verbatim path prefixes (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share\...` -> `\\server\share\...`) when the cleaned path is safe
/// for standard Win32 APIs and `explorer.exe` (<= 248 chars, no reserved device names
/// or trailing dots/spaces).
pub fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path;
    };
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        if rest.is_empty() {
            return path;
        }
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || (bytes[2] != b'\\' && bytes[2] != b'/')
        {
            return path;
        }
        rest.to_owned()
    } else {
        return path;
    };
    if stripped.len() > 248 {
        return path;
    }
    let tail: Vec<&str> = if let Some(unc) = stripped.strip_prefix(r"\\") {
        let mut parts = unc.split(['\\', '/']);
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        if server.is_empty() || share.is_empty() {
            return path;
        }
        parts.collect()
    } else {
        stripped[3..].split(['\\', '/']).collect()
    };
    for seg in tail {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." || seg.ends_with(' ') || seg.ends_with('.') {
            return path;
        }
        let stem = seg.split('.').next().unwrap_or(seg).to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        ) {
            return path;
        }
    }
    PathBuf::from(stripped)
}

/// Canonicalize `path` when possible and remove any Windows `\\?\` verbatim prefix.
pub fn canonicalize_clean(path: &Path) -> PathBuf {
    strip_windows_verbatim_prefix(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// Open a local directory in the operating system's native file manager
/// (`explorer` on Windows with verbatim prefix stripped, `open` on macOS, `xdg-open` on Linux).
pub fn open_directory_in_os(dir: &Path) -> Result<(), String> {
    let clean_dir = strip_windows_verbatim_prefix(dir.to_path_buf());
    if !clean_dir.exists() {
        fs::create_dir_all(&clean_dir)
            .map_err(|e| format!("Failed to create directory '{}': {e}", clean_dir.display()))?;
    }
    if !clean_dir.is_dir() {
        return Err(format!("Path '{}' is not a directory", clean_dir.display()));
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&clean_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("xdg-open failed: {e}"))
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&clean_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("open failed: {e}"))
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(&clean_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("explorer failed: {e}"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Err(format!(
            "Unsupported OS for opening directory '{}'",
            clean_dir.display()
        ))
    }
}

/// Validation / preparation failure for a user- or environment-supplied cache root directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheDirError {
    InvalidCharacters,
    NotAbsolute,
    NotADirectory(PathBuf),
    CreateFailed { path: PathBuf, reason: String },
    NotWritable { path: PathBuf, reason: String },
}

impl fmt::Display for CacheDirError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCharacters => {
                write!(f, "Cache directory path contains invalid control characters.")
            }
            Self::NotAbsolute => {
                write!(f, "Cache directory path must be an absolute path.")
            }
            Self::NotADirectory(p) => {
                write!(f, "Path '{}' exists and is not a directory.", p.display())
            }
            Self::CreateFailed { path, reason } => {
                write!(
                    f,
                    "Failed to create cache directory '{}': {reason}",
                    path.display()
                )
            }
            Self::NotWritable { path, reason } => {
                write!(
                    f,
                    "Cache directory '{}' is not writable: {reason}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for CacheDirError {}

impl CacheDirError {
    /// Format this error for user-facing toasts and Settings banners in the active UI locale.
    pub fn localized(&self, locale: UiLocale) -> String {
        match self {
            Self::InvalidCharacters => locale
                .tr(
                    "缓存路径包含无效的控制字符。",
                    "Cache directory path contains invalid control characters.",
                )
                .to_string(),
            Self::NotAbsolute => locale
                .tr(
                    "请输入绝对路径作为缓存目录。",
                    "Cache directory path must be an absolute path.",
                )
                .to_string(),
            Self::NotADirectory(p) => format!(
                "{} ({})",
                locale.tr(
                    "指定路径已存在且不是文件夹。",
                    "The specified path exists and is not a directory.",
                ),
                p.display()
            ),
            Self::CreateFailed { path, reason } => format!(
                "{} '{}' ({reason})",
                locale.tr("无法创建缓存目录：", "Failed to create cache directory:"),
                path.display()
            ),
            Self::NotWritable { path, reason } => format!(
                "{} '{}' ({reason})",
                locale.tr("缓存目录不可写：", "Cache directory is not writable:"),
                path.display()
            ),
        }
    }
}

/// Validate, normalize, create, and write-probe a candidate cache root directory.
///
/// - Trims surrounding whitespace and matching outer quotes (`"..."` / `'...'`).
/// - Returns `Ok(None)` when empty (signaling "use OS default cache directories").
/// - Rejects NUL and control characters.
/// - Expands a leading `~/` or `~\` (or bare `~`) to `dirs::home_dir()`.
/// - Requires an absolute path.
/// - Rejects an existing non-directory file (`CacheDirError::NotADirectory`).
/// - Creates missing directories with `fs::create_dir_all`.
/// - Performs a real atomic writability probe (`.dmrun-cache-write-probe.<pid>.<seq>.tmp`
///   with `create_new(true)`, immediately deleted afterwards).
/// - Returns the cleaned canonicalized path without any Windows `\\?\` prefix.
pub fn validate_and_prepare_cache_dir(raw: &str) -> Result<Option<PathBuf>, CacheDirError> {
    let mut s = raw.trim();
    while s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() {
        return Ok(None);
    }
    if s.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(CacheDirError::InvalidCharacters);
    }

    let expanded = if s == "~" {
        dirs::home_dir().ok_or(CacheDirError::NotAbsolute)?
    } else if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        let home = dirs::home_dir().ok_or(CacheDirError::NotAbsolute)?;
        if rest.is_empty() {
            home
        } else {
            home.join(rest)
        }
    } else {
        PathBuf::from(s)
    };

    if !expanded.is_absolute() {
        return Err(CacheDirError::NotAbsolute);
    }

    if let Ok(meta) = fs::metadata(&expanded) {
        if !meta.is_dir() {
            return Err(CacheDirError::NotADirectory(expanded));
        }
    } else if let Ok(sym_meta) = fs::symlink_metadata(&expanded) {
        if !sym_meta.file_type().is_dir() {
            return Err(CacheDirError::NotADirectory(expanded));
        }
    }

    if let Err(err) = fs::create_dir_all(&expanded) {
        if expanded.is_file() {
            return Err(CacheDirError::NotADirectory(expanded));
        }
        return Err(CacheDirError::CreateFailed {
            path: expanded,
            reason: err.to_string(),
        });
    }
    if !expanded.is_dir() {
        return Err(CacheDirError::NotADirectory(expanded));
    }

    let seq = WRITE_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe_path = expanded.join(format!(
        ".dmrun-cache-write-probe.{}.{seq}.tmp",
        std::process::id()
    ));
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe_path);
        }
        Err(err) => {
            return Err(CacheDirError::NotWritable {
                path: expanded,
                reason: err.to_string(),
            });
        }
    }

    Ok(Some(canonicalize_clean(&expanded)))
}

fn default_os_cache_base() -> PathBuf {
    dirs::cache_dir()
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir)
}

fn default_ui_os_cache_base() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir)
}

fn default_bridge_os_cache_dir(os_cache_fallback: &Path) -> PathBuf {
    dmrun_bridge::static_cache::StaticCache::default_root()
        .unwrap_or_else(|| os_cache_fallback.join("dmrun").join("bridge"))
}

fn sanitize_disk_cache_base_url(base_url: &str) -> String {
    if let Ok(mut u) = url::Url::parse(base_url.trim()) {
        let _ = u.set_username("");
        let _ = u.set_password(None);
        u.set_query(None);
        u.set_fragment(None);
        return u.to_string();
    }
    base_url
        .split(['?', '#'])
        .next()
        .unwrap_or(base_url)
        .trim()
        .to_ascii_lowercase()
}

fn disk_cache_server_dir_key(base_url: &str) -> String {
    let clean = sanitize_disk_cache_base_url(base_url);
    let digest = ring::digest::digest(&ring::digest::SHA256, clean.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest.as_ref()[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Fully resolved cache directory layout across all 4 server resource caches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedServerCachePaths {
    /// Raw configured directory string from `AppConfig.cache_dir` (preserved even on fallback).
    pub configured_dir: String,
    /// Default OS display directory (`<os_cache>/dmrun-assets`).
    pub default_dir: PathBuf,
    /// Sprite & font disk cache (`<os_cache>/dmrun-assets` or `<root>/dmrun-assets`).
    pub assets_dir: PathBuf,
    /// Audio disk cache (`<os_cache>/dmrun-audio` or `<root>/dmrun-audio`).
    pub audio_dir: PathBuf,
    /// WebView UI proxy asset disk cache (`<os_cache>/dmrun-client/asset_cache` or `<root>/dmrun-ui-cache`).
    pub ui_dir: PathBuf,
    /// Embedded BYOND loopback bridge cache root (`DMRUN_BRIDGE_CACHE_DIR` > `<root>/dmrun-bridge` > `<bridge_os_cache>/dmrun/bridge`).
    pub bridge_dir: PathBuf,
    /// Directory opened when the user clicks "Open Folder" (`<root>` when custom, `assets_dir` when default).
    pub open_dir: PathBuf,
    /// True when a custom root directory (from `DMRUN_CACHE_DIR` or `config.cache_dir`) is active.
    pub is_custom: bool,
    /// True when `DMRUN_CACHE_DIR` environment variable is set (non-empty).
    pub env_override: bool,
    /// True when `DMRUN_DISK_CACHE=0|false|off|no` disabled persistent sprite/audio disk caching.
    pub disk_cache_disabled: bool,
    /// Non-empty when a custom/env path failed validation at resolution time and all 4 caches
    /// atomically fell back to OS defaults without mutating `config.json`.
    pub fallback_reason: Option<String>,
    /// Structured error corresponding to `fallback_reason` for localized UI messages.
    pub fallback_error: Option<CacheDirError>,
    /// Explicit custom root `<root>` when `is_custom == true`.
    custom_root: Option<PathBuf>,
    /// True when `DMRUN_BRIDGE_CACHE_DIR` environment override was active.
    bridge_env_override: bool,
}

impl ResolvedServerCachePaths {
    /// Resolve all 4 server cache paths honoring `DMRUN_CACHE_DIR`, `DMRUN_BRIDGE_CACHE_DIR`,
    /// `DMRUN_DISK_CACHE`, and `config.cache_dir`.
    pub fn resolve(configured_dir: &str) -> Self {
        let env_cache_dir = std::env::var("DMRUN_CACHE_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let env_bridge_cache_dir = std::env::var("DMRUN_BRIDGE_CACHE_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let disk_cache_disabled = crate::scene::assets::is_disk_cache_disabled_by_env();
        Self::resolve_with_env(
            configured_dir,
            env_cache_dir.as_deref(),
            env_bridge_cache_dir.as_deref(),
            disk_cache_disabled,
        )
    }

    pub(crate) fn resolve_with_env(
        configured_dir: &str,
        env_cache_dir: Option<&str>,
        env_bridge_cache_dir: Option<&str>,
        disk_cache_disabled: bool,
    ) -> Self {
        let os_cache = default_os_cache_base();
        let ui_os_cache = default_ui_os_cache_base();
        let default_assets = os_cache.join("dmrun-assets");
        let default_audio = os_cache.join("dmrun-audio");
        let default_ui = ui_os_cache.join("dmrun-client").join("asset_cache");
        let bridge_env_path = env_bridge_cache_dir
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let bridge_env_override = bridge_env_path.is_some();
        let default_bridge = bridge_env_path
            .clone()
            .unwrap_or_else(|| default_bridge_os_cache_dir(&os_cache));

        let env_trimmed = env_cache_dir.map(str::trim).filter(|s| !s.is_empty());
        let env_override = env_trimmed.is_some();
        let candidate_raw = env_trimmed.unwrap_or(configured_dir);

        let fallback_default = |err: Option<CacheDirError>| Self {
            configured_dir: configured_dir.to_string(),
            default_dir: default_assets.clone(),
            assets_dir: default_assets.clone(),
            audio_dir: default_audio.clone(),
            ui_dir: default_ui.clone(),
            bridge_dir: default_bridge.clone(),
            open_dir: default_assets.clone(),
            is_custom: false,
            env_override,
            disk_cache_disabled,
            fallback_reason: err.as_ref().map(ToString::to_string),
            fallback_error: err,
            custom_root: None,
            bridge_env_override,
        };

        match validate_and_prepare_cache_dir(candidate_raw) {
            Ok(Some(root)) => {
                let assets_dir = root.join("dmrun-assets");
                let audio_dir = root.join("dmrun-audio");
                let ui_dir = root.join("dmrun-ui-cache");
                let bridge_dir = bridge_env_path.unwrap_or_else(|| root.join("dmrun-bridge"));
                Self {
                    configured_dir: configured_dir.to_string(),
                    default_dir: default_assets,
                    assets_dir,
                    audio_dir,
                    ui_dir,
                    bridge_dir,
                    open_dir: root.clone(),
                    is_custom: true,
                    env_override,
                    disk_cache_disabled,
                    fallback_reason: None,
                    fallback_error: None,
                    custom_root: Some(root),
                    bridge_env_override,
                }
            }
            Ok(None) => fallback_default(None),
            Err(err) => {
                tracing::warn!(
                    "Server cache directory '{}' is unavailable ({err}); falling back atomically to default OS cache directories",
                    candidate_raw
                );
                fallback_default(Some(err))
            }
        }
    }

    /// Directories safe to delete when the user triggers "Clear Resource Cache".
    ///
    /// Guarantees:
    /// - ONLY includes the 4 dedicated `dmrun-*` cache subdirectories (and `<bridge_dir>/v2`).
    /// - NEVER includes the user's parent root directory (e.g. `D:\Games` or `D:\DMRunCache`).
    /// - NEVER includes `<bridge_dir>/sessions` (active live BYOND session tempdirs).
    pub fn clearable_root_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::with_capacity(4);
        for candidate in [
            self.assets_dir.clone(),
            self.audio_dir.clone(),
            self.ui_dir.clone(),
            self.bridge_dir.join("v2"),
        ] {
            if !dirs.contains(&candidate) {
                dirs.push(candidate);
            }
        }
        dirs
    }

    /// Per-server cache subdirectories for `ReloadAssets` full-server invalidation.
    pub fn server_subdirs(&self, base_url: &str) -> Vec<PathBuf> {
        let key = disk_cache_server_dir_key(base_url);
        vec![self.assets_dir.join(&key), self.audio_dir.join(&key)]
    }

    /// Directories scanned to report total server cache disk usage in Settings.
    pub fn measurable_dirs(&self) -> Vec<PathBuf> {
        self.clearable_root_dirs()
    }

    /// Disk cache directory passed to `AssetManager` (`None` when `DMRUN_DISK_CACHE` disables it).
    pub fn assets_disk_dir(&self) -> Option<PathBuf> {
        (!self.disk_cache_disabled).then(|| self.assets_dir.clone())
    }

    /// Disk cache directory passed to `AudioHost` (`None` when `DMRUN_DISK_CACHE` disables it).
    pub fn audio_disk_dir(&self) -> Option<PathBuf> {
        (!self.disk_cache_disabled).then(|| self.audio_dir.clone())
    }

    /// Root directory override passed to `LoopbackConfig.static_cache_dir`.
    /// Returns `None` when using defaults (or when `DMRUN_BRIDGE_CACHE_DIR` env override applies).
    pub fn bridge_root_override(&self) -> Option<PathBuf> {
        if self.bridge_env_override {
            return None;
        }
        self.custom_root.as_ref().map(|r| r.join("dmrun-bridge"))
    }
}

/// Recursively compute total disk bytes used across `dirs`.
///
/// Safety bounds:
/// - Skips symlinks via `entry.file_type()` (never follows symlink cycles or external targets).
/// - Caps recursion depth at `<= 5`.
/// - Skips staged async-delete directories (`*.deleting.*`).
/// - Deduplicates overlapping roots.
pub fn compute_cache_size_bytes(dirs: &[PathBuf]) -> u64 {
    fn scan(dir: &Path, depth: usize, total: &mut u64) {
        if depth > MAX_CACHE_SIZE_SCAN_DEPTH {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().contains(".deleting.") {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                if depth < MAX_CACHE_SIZE_SCAN_DEPTH {
                    scan(&path, depth + 1, total);
                }
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    *total = total.saturating_add(meta.len());
                }
            }
        }
    }

    let mut seen = HashSet::new();
    let mut total = 0u64;
    for root in dirs {
        if !root.exists() {
            continue;
        }
        if root
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.contains(".deleting."))
        {
            continue;
        }
        let key = canonicalize_clean(root);
        if !seen.insert(key) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(root) {
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                scan(root, 0, &mut total);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let seq = WRITE_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "dmrun-cache-paths-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn strip_windows_verbatim_prefix_handles_standard_unc_long_and_reserved() {
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\D:\DMRunCache")),
            PathBuf::from(r"D:\DMRunCache")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\UNC\nas\share\cache")),
            PathBuf::from(r"\\nas\share\cache")
        );
        let too_long = format!(r"\\?\C:\{}", "a".repeat(260));
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(&too_long)),
            PathBuf::from(&too_long)
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\C:\CON\cache")),
            PathBuf::from(r"\\?\C:\CON\cache")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from("/tmp/dmrun-cache")),
            PathBuf::from("/tmp/dmrun-cache")
        );
    }

    #[test]
    fn validate_and_prepare_cache_dir_validates_creates_probes_and_rejects_bad_inputs() {
        // Empty / whitespace / quoted empty -> Ok(None)
        assert_eq!(validate_and_prepare_cache_dir("").unwrap(), None);
        assert_eq!(validate_and_prepare_cache_dir("   ").unwrap(), None);
        assert_eq!(validate_and_prepare_cache_dir(" \"\" ").unwrap(), None);
        assert_eq!(validate_and_prepare_cache_dir("''").unwrap(), None);

        // Control chars / NUL rejected
        assert_eq!(
            validate_and_prepare_cache_dir("/tmp/bad\0path"),
            Err(CacheDirError::InvalidCharacters)
        );
        assert_eq!(
            validate_and_prepare_cache_dir("/tmp/bad\npath"),
            Err(CacheDirError::InvalidCharacters)
        );

        // Relative path rejected
        assert_eq!(
            validate_and_prepare_cache_dir("relative/cache/dir"),
            Err(CacheDirError::NotAbsolute)
        );

        // Existing regular file rejected with NotADirectory
        let base = unique_tmp_dir("validate");
        fs::create_dir_all(&base).unwrap();
        let file_path = base.join("not-a-dir.txt");
        fs::write(&file_path, b"hello").unwrap();
        assert!(matches!(
            validate_and_prepare_cache_dir(&file_path.display().to_string()),
            Err(CacheDirError::NotADirectory(_))
        ));

        // Valid quoted non-existent nested path is created, write-probed cleanly (no leftover probe), and canonicalized
        let nested = base.join("nested").join("cache root");
        let quoted = format!("  \"{}\"  ", nested.display());
        let prepared = validate_and_prepare_cache_dir(&quoted)
            .expect("valid custom dir succeeds")
            .expect("returns Some(PathBuf)");
        assert_eq!(prepared, canonicalize_clean(&nested));
        assert!(prepared.is_dir());
        let leftover_probes: Vec<_> = fs::read_dir(&prepared)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".dmrun-cache-write-probe.")
            })
            .collect();
        assert!(leftover_probes.is_empty(), "write probe file must be removed");

        // Read-only directory fails write probe (skip when running as root on Unix)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let is_root = fs::metadata("/proc/self")
                .map(|m| {
                    use std::os::unix::fs::MetadataExt;
                    m.uid() == 0
                })
                .unwrap_or(false);
            if !is_root {
                let ro = base.join("readonly");
                fs::create_dir_all(&ro).unwrap();
                fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
                let res = validate_and_prepare_cache_dir(&ro.display().to_string());
                // Restore permissions before cleanup
                let _ = fs::set_permissions(&ro, fs::Permissions::from_mode(0o755));
                assert!(
                    matches!(res, Err(CacheDirError::NotWritable { .. })),
                    "expected NotWritable on 0o555 dir, got {res:?}"
                );
            }
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_custom_env_fallback_and_clearable_safety() {
        let base = unique_tmp_dir("resolve");
        fs::create_dir_all(&base).unwrap();
        let custom = base.join("my-custom-cache");
        let env_root = base.join("env-cache");
        let bridge_env = base.join("bridge-env-override");
        let user_file = custom.join("keep-my-notes.txt");

        // 1. Default layout when empty
        let def = ResolvedServerCachePaths::resolve_with_env("", None, None, false);
        assert!(!def.is_custom);
        assert!(!def.env_override);
        assert!(!def.disk_cache_disabled);
        assert!(def.fallback_reason.is_none());
        assert!(def.assets_dir.ends_with("dmrun-assets"));
        assert!(def.audio_dir.ends_with("dmrun-audio"));
        assert!(def.ui_dir.ends_with(Path::new("dmrun-client").join("asset_cache")));
        assert_eq!(def.open_dir, def.assets_dir);
        assert_eq!(def.bridge_root_override(), None);

        // 2. Custom layout creates namespaced subdirs and NEVER puts parent root or sessions in clearable_root_dirs
        let resolved = ResolvedServerCachePaths::resolve_with_env(
            &custom.display().to_string(),
            None,
            None,
            false,
        );
        let canon_custom = canonicalize_clean(&custom);
        assert!(resolved.is_custom);
        assert!(!resolved.env_override);
        assert!(resolved.fallback_reason.is_none());
        assert_eq!(resolved.open_dir, canon_custom);
        assert_eq!(resolved.assets_dir, canon_custom.join("dmrun-assets"));
        assert_eq!(resolved.audio_dir, canon_custom.join("dmrun-audio"));
        assert_eq!(resolved.ui_dir, canon_custom.join("dmrun-ui-cache"));
        assert_eq!(resolved.bridge_dir, canon_custom.join("dmrun-bridge"));
        assert_eq!(
            resolved.bridge_root_override(),
            Some(canon_custom.join("dmrun-bridge"))
        );

        let clearable = resolved.clearable_root_dirs();
        assert_eq!(clearable.len(), 4);
        assert!(clearable.contains(&canon_custom.join("dmrun-assets")));
        assert!(clearable.contains(&canon_custom.join("dmrun-audio")));
        assert!(clearable.contains(&canon_custom.join("dmrun-ui-cache")));
        assert!(clearable.contains(&canon_custom.join("dmrun-bridge").join("v2")));
        assert!(!clearable.contains(&canon_custom));
        assert!(!clearable.contains(&canon_custom.join("dmrun-bridge")));
        assert!(!clearable.contains(&canon_custom.join("dmrun-bridge").join("sessions")));

        // Verify clearing only touches clearable_root_dirs and preserves sibling user files & sessions/
        fs::write(&user_file, b"important").unwrap();
        let sessions_file = canon_custom
            .join("dmrun-bridge")
            .join("sessions")
            .join("bridge-active")
            .join("live.dmi");
        fs::create_dir_all(sessions_file.parent().unwrap()).unwrap();
        fs::write(&sessions_file, b"active-session").unwrap();
        let v2_file = canon_custom
            .join("dmrun-bridge")
            .join("v2")
            .join("ns")
            .join("03-00000001");
        fs::create_dir_all(v2_file.parent().unwrap()).unwrap();
        fs::write(&v2_file, b"cached-icon").unwrap();
        for dir in clearable {
            let _ = fs::remove_dir_all(&dir);
        }
        assert!(user_file.is_file(), "user file in custom root must NEVER be deleted");
        assert!(
            sessions_file.is_file(),
            "active bridge sessions dir must NEVER be deleted"
        );
        assert!(!v2_file.exists(), "bridge v2 static cache must be cleared");

        // 3. Env override precedence (DMRUN_CACHE_DIR > config.cache_dir, DMRUN_BRIDGE_CACHE_DIR > custom bridge)
        let with_env = ResolvedServerCachePaths::resolve_with_env(
            &custom.display().to_string(),
            Some(&env_root.display().to_string()),
            Some(&bridge_env.display().to_string()),
            false,
        );
        let canon_env = canonicalize_clean(&env_root);
        assert!(with_env.is_custom);
        assert!(with_env.env_override);
        assert_eq!(with_env.open_dir, canon_env);
        assert_eq!(with_env.assets_dir, canon_env.join("dmrun-assets"));
        assert_eq!(with_env.bridge_dir, bridge_env);
        assert_eq!(with_env.bridge_root_override(), None);

        // 4. Atomic fallback when configured path is a regular file (all 4 caches fall back together)
        let bad_file = base.join("blocker-file");
        fs::write(&bad_file, b"x").unwrap();
        let fallen_back = ResolvedServerCachePaths::resolve_with_env(
            &bad_file.display().to_string(),
            None,
            None,
            false,
        );
        assert!(!fallen_back.is_custom);
        assert!(fallen_back.fallback_reason.is_some());
        assert!(matches!(
            fallen_back.fallback_error,
            Some(CacheDirError::NotADirectory(_))
        ));
        assert_eq!(fallen_back.configured_dir, bad_file.display().to_string());
        assert_eq!(fallen_back.assets_dir, def.assets_dir);
        assert_eq!(fallen_back.audio_dir, def.audio_dir);
        assert_eq!(fallen_back.ui_dir, def.ui_dir);
        assert_eq!(fallen_back.bridge_dir, def.bridge_dir);
        assert_eq!(fallen_back.open_dir, def.assets_dir);

        // 5. DMRUN_DISK_CACHE disabled disables assets_disk_dir & audio_disk_dir
        let disabled = ResolvedServerCachePaths::resolve_with_env(
            &custom.display().to_string(),
            None,
            None,
            true,
        );
        assert!(disabled.disk_cache_disabled);
        assert_eq!(disabled.assets_disk_dir(), None);
        assert_eq!(disabled.audio_disk_dir(), None);

        // 6. server_subdirs targets custom assets & audio subdirs
        let subdirs = resolved.server_subdirs("https://station.example/play/?token=secret");
        assert_eq!(subdirs.len(), 2);
        assert!(subdirs[0].starts_with(&resolved.assets_dir));
        assert!(subdirs[1].starts_with(&resolved.audio_dir));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn compute_cache_size_bytes_skips_symlinks_deleting_dirs_and_caps_depth() {
        let base = unique_tmp_dir("size");
        let root = base.join("dmrun-assets");
        fs::create_dir_all(root.join("srv1")).unwrap();
        fs::write(root.join("srv1").join("a.bin"), vec![1u8; 100]).unwrap();

        // Staged async-delete sibling / child must be skipped
        let deleting = root.join("srv2.deleting.123.1");
        fs::create_dir_all(&deleting).unwrap();
        fs::write(deleting.join("stale.bin"), vec![2u8; 999]).unwrap();

        // Depth > 5 must be skipped (depth 0=root, 1=d1, 2=d2, 3=d3, 4=d4, 5=d5, 6=d6)
        let deep_ok = root.join("d1").join("d2").join("d3").join("d4").join("d5");
        fs::create_dir_all(&deep_ok).unwrap();
        fs::write(deep_ok.join("ok.bin"), vec![3u8; 50]).unwrap();
        let too_deep = deep_ok.join("d6");
        fs::create_dir_all(&too_deep).unwrap();
        fs::write(too_deep.join("skip.bin"), vec![4u8; 777]).unwrap();

        // Symlinked outside file/dir must be skipped
        #[cfg(unix)]
        {
            let outside = base.join("outside.bin");
            fs::write(&outside, vec![5u8; 500]).unwrap();
            let _ = std::os::unix::fs::symlink(&outside, root.join("link.bin"));
            let outside_dir = base.join("outside-dir");
            fs::create_dir_all(&outside_dir).unwrap();
            fs::write(outside_dir.join("big.bin"), vec![6u8; 888]).unwrap();
            let _ = std::os::unix::fs::symlink(&outside_dir, root.join("link-dir"));
        }

        // Duplicate root entries must not double-count
        let total = compute_cache_size_bytes(&[root.clone(), root.clone()]);
        assert_eq!(total, 150);

        let _ = fs::remove_dir_all(&base);
    }
}
