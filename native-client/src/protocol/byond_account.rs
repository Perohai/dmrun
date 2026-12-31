//! Private local BYOND account credential store for DMRun Desktop Client.
//!
//! Security invariants:
//! - NEVER stores plaintext BYOND passwords on disk — only the `PwordCrypt` Level 2
//!   hash returned by `dmrun_protocol::byond_auth::login_byond_account_default`.
//! - Persists strictly via `dmrun_core::persistence::replace_private` (`0600` on Unix).
//! - NEVER exposes `password_hash` in `Debug`, launcher UI snapshots, URLs, or CLI args.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Private BYOND account record stored locally in `byond_account.json` (`0600`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredByondAccount {
    pub key: String,
    pub ckey: String,
    #[serde(default)]
    pub key_id: Option<u32>,
    /// Account 32-bit Hub session secret (`KeyBlob+0x18`) from `BEGIN KEY`.
    /// Never serialized to launcher UI state or logged.
    #[serde(default)]
    pub key_secret: Option<u32>,
    /// `PwordCrypt` Level 2 hash returned by BYOND Hub login (`0x0088`).
    /// Never serialized to launcher UI state or logged.
    pub password_hash: String,
    #[serde(default)]
    pub is_member: bool,
    #[serde(default)]
    pub checked_at_ms: u64,
}

impl fmt::Debug for StoredByondAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredByondAccount")
            .field("key", &self.key)
            .field("ckey", &self.ckey)
            .field("key_id", &self.key_id)
            .field(
                "key_secret",
                if self.key_secret.is_some() {
                    &"<redacted>"
                } else {
                    &"None"
                },
            )
            .field("password_hash", &"<redacted>")
            .field("is_member", &self.is_member)
            .field("checked_at_ms", &self.checked_at_ms)
            .finish()
    }
}

impl StoredByondAccount {
    /// Produce a secret-free status summary safe to push to the launcher UI.
    pub fn public_status(&self) -> ByondAccountPublicStatus {
        ByondAccountPublicStatus {
            logged_in: true,
            key: Some(self.key.clone()),
            ckey: Some(self.ckey.clone()),
            is_member: self.is_member,
            checked_at_ms: self.checked_at_ms,
        }
    }

    /// Build a stdin-pipe transfer record for spawning a dedicated `--game-window`.
    pub fn to_stdin_payload(&self) -> ByondAccountStdin {
        ByondAccountStdin {
            key: self.key.clone(),
            ckey: self.ckey.clone(),
            key_id: self.key_id,
            key_secret: self.key_secret,
            password_hash: self.password_hash.clone(),
            is_member: self.is_member,
            checked_at_ms: self.checked_at_ms,
        }
    }
}

/// Secret-free BYOND account status pushed in `launcher_state` (`byond_account`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByondAccountPublicStatus {
    pub logged_in: bool,
    pub key: Option<String>,
    pub ckey: Option<String>,
    pub is_member: bool,
    pub checked_at_ms: u64,
}

impl ByondAccountPublicStatus {
    pub fn guest() -> Self {
        Self::default()
    }
}

/// Ephemeral BYOND credential handoff payload sent strictly via `--session-stdin` pipe
/// between the Launcher process and a spawned `--game-window` process.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByondAccountStdin {
    pub key: String,
    #[serde(default)]
    pub ckey: String,
    #[serde(default)]
    pub key_id: Option<u32>,
    #[serde(default)]
    pub key_secret: Option<u32>,
    pub password_hash: String,
    #[serde(default)]
    pub is_member: bool,
    #[serde(default)]
    pub checked_at_ms: u64,
}

impl fmt::Debug for ByondAccountStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ByondAccountStdin")
            .field("key", &self.key)
            .field("ckey", &self.ckey)
            .field("key_id", &self.key_id)
            .field(
                "key_secret",
                if self.key_secret.is_some() {
                    &"<redacted>"
                } else {
                    &"None"
                },
            )
            .field("password_hash", &"<redacted>")
            .field("is_member", &self.is_member)
            .field("checked_at_ms", &self.checked_at_ms)
            .finish()
    }
}

/// Maximum age before a cached BYOND member check is considered stale and re-checked
/// live by the embedded loopback bridge when connecting to a public BYOND server.
pub const BYOND_MEMBER_CACHE_TTL_MS: u64 = 30 * 60 * 1000;

impl ByondAccountStdin {
    /// Convert into `dmrun_bridge::loopback::LoopbackAuth` for the embedded bridge.
    ///
    /// When `checked_at_ms` is older than [`BYOND_MEMBER_CACHE_TTL_MS`], passes
    /// `is_member: None` so the bridge refreshes live BYOND membership status.
    pub fn to_loopback_auth(&self) -> dmrun_bridge::loopback::LoopbackAuth {
        let now = now_unix_ms();
        let fresh = self.checked_at_ms > 0
            && now >= self.checked_at_ms
            && now.saturating_sub(self.checked_at_ms) < BYOND_MEMBER_CACHE_TTL_MS;
        dmrun_bridge::loopback::LoopbackAuth::ByondAccount {
            key: self.key.clone(),
            key_id: self.key_id.unwrap_or(0),
            key_secret: self.key_secret,
            password_hash: self.password_hash.clone(),
            is_member: fresh.then_some(self.is_member),
        }
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Platform-standard private BYOND account path (`<data_local_dir>/dmrun-client/byond_account.json`).
pub fn default_byond_account_path() -> Option<PathBuf> {
    dirs::data_local_dir()
        .or_else(dirs::config_dir)
        .map(|dir| dir.join("dmrun-client").join("byond_account.json"))
}

/// Platform-standard BYOND ad cooldown persistence path (`<cache_dir>/dmrun-client/byond-ad-cooldown`).
pub fn default_byond_ad_cooldown_path() -> PathBuf {
    dirs::cache_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("dmrun-client")
        .join("byond-ad-cooldown")
}

/// Load a locally saved BYOND account from `path`, returning `None` if absent or invalid.
pub fn load_byond_account(path: &Path) -> Option<StoredByondAccount> {
    let raw = std::fs::read_to_string(path).ok()?;
    let acct: StoredByondAccount = serde_json::from_str(&raw).ok()?;
    if acct.key.trim().is_empty() || acct.password_hash.trim().is_empty() {
        return None;
    }
    Some(acct)
}

/// Load the default local BYOND account if present.
pub fn load_default_byond_account() -> Option<StoredByondAccount> {
    let path = default_byond_account_path()?;
    load_byond_account(&path)
}

/// Atomically persist `acct` to `path` with owner-only `0600` permissions.
pub fn save_byond_account(path: &Path, acct: &StoredByondAccount) -> Result<(), String> {
    if acct.key.trim().is_empty() || acct.password_hash.trim().is_empty() {
        return Err("BYOND account key and password hash must not be empty".to_string());
    }
    let bytes = serde_json::to_vec_pretty(acct)
        .map_err(|e| format!("Failed to serialize BYOND account: {e}"))?;
    dmrun_core::persistence::replace_private(path, &bytes)
        .map_err(|e| format!("Failed to save BYOND account privately: {e}"))
}

/// Save `acct` to the default local private path.
pub fn save_default_byond_account(acct: &StoredByondAccount) -> Result<(), String> {
    let path = default_byond_account_path()
        .ok_or_else(|| "Unable to determine app data directory".to_string())?;
    save_byond_account(&path, acct)
}

/// Delete the local BYOND account file if present.
pub fn delete_byond_account(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed to delete BYOND account file: {e}")),
    }
}

/// Delete the default local BYOND account file if present.
pub fn delete_default_byond_account() -> Result<(), String> {
    let Some(path) = default_byond_account_path() else {
        return Ok(());
    };
    delete_byond_account(&path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_byond_account_round_trip_redacts_debug_and_enforces_0600() {
        let dir = std::env::temp_dir().join(format!(
            "dmrun-byond-acct-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let path = dir.join("nested").join("byond_account.json");
        let acct = StoredByondAccount {
            key: "SpaceMarine".to_string(),
            ckey: "spacemarine".to_string(),
            key_id: Some(424242),
            key_secret: Some(0x1357_9bdf),
            password_hash: "0123456789abcdef0123456789abcdef".to_string(),
            is_member: true,
            checked_at_ms: now_unix_ms(),
        };

        // Debug output and public status must NEVER contain the password hash or key_secret.
        let dbg = format!("{acct:?}");
        assert!(dbg.contains("<redacted>"));
        assert!(!dbg.contains(&acct.password_hash));
        assert!(!dbg.contains("324508639")); // 0x13579bdf

        let stdin_dbg = format!("{:?}", acct.to_stdin_payload());
        assert!(stdin_dbg.contains("<redacted>"));
        assert!(!stdin_dbg.contains(&acct.password_hash));
        assert!(!stdin_dbg.contains("324508639"));

        let public_json = serde_json::to_string(&acct.public_status()).unwrap();
        assert!(!public_json.contains(&acct.password_hash));
        assert!(!public_json.contains("key_secret"));
        assert!(public_json.contains("\"logged_in\":true"));
        assert!(public_json.contains("\"is_member\":true"));

        save_byond_account(&path, &acct).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "byond_account.json must have 0600 permissions");
        }

        let loaded = load_byond_account(&path).expect("saved account must load");
        assert_eq!(loaded, acct);

        delete_byond_account(&path).unwrap();
        assert!(load_byond_account(&path).is_none());
        // Deleting a second time is idempotent.
        delete_byond_account(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
