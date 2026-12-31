//! Select one operator-provisioned native identity or ephemeral guest/named
//! credentials for a browser session. Only a digest of the browser ticket is
//! stored in profile configuration. Native credentials and Hub secrets never
//! cross the WebSocket and are never logged.
use anyhow::{bail, Context};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Clone)]
pub struct HubCred {
    pub key_id: u32,
    pub key_secret: Option<u32>,
    pub password_hash: String,
}

impl std::fmt::Debug for HubCred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubCred")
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
            .finish()
    }
}

pub enum AuthMode {
    Single(PathBuf),
    Profiles(PathBuf),
    Guest,
    Named,
}

pub enum Credentials {
    Single(Arc<Record>),
    Profiles(HashMap<[u8; 32], Arc<Record>>),
    Guest,
    Named,
}

pub struct Record {
    bytes: Vec<u8>,
    hub_cred: Option<HubCred>,
    active: AtomicBool,
}

pub enum Lease {
    Provisioned(Arc<Record>),
    Ephemeral {
        bytes: Vec<u8>,
        hub_cred: Option<HubCred>,
        ckey: Option<String>,
        is_guest: bool,
        is_member: Option<bool>,
    },
}

pub(crate) fn hub_certificate_failed() -> serde_json::Value {
    serde_json::json!({"t": "denied", "reason": "hub_certificate_failed"})
}

impl Lease {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Provisioned(record) => &record.bytes,
            Self::Ephemeral { bytes, .. } => bytes,
        }
    }

    pub fn hub_cred(&self) -> Option<&HubCred> {
        match self {
            Self::Provisioned(record) => record.hub_cred.as_ref(),
            Self::Ephemeral { hub_cred, .. } => hub_cred.as_ref(),
        }
    }

    pub fn is_guest(&self) -> bool {
        match self {
            Self::Provisioned(record) => dmrun_protocol::byond_auth::parse_auth_packet(&record.bytes, "")
                .map(|p| p.is_guest)
                .unwrap_or(false),
            Self::Ephemeral { is_guest, .. } => *is_guest,
        }
    }

    pub fn ckey(&self) -> Option<String> {
        match self {
            Self::Provisioned(record) => dmrun_protocol::byond_auth::parse_auth_packet(&record.bytes, "")
                .ok()
                .filter(|p| !p.is_guest && !p.ckey.is_empty())
                .map(|p| p.ckey),
            Self::Ephemeral { ckey, .. } => ckey.clone(),
        }
    }

    pub fn is_member(&self) -> Option<bool> {
        match self {
            Self::Provisioned(_) => None,
            Self::Ephemeral { is_member, .. } => *is_member,
        }
    }

    /// Build an ephemeral authenticated BYOND account lease purely in memory.
    pub fn byond_account(
        key: &str,
        key_id: u32,
        password_hash: String,
        is_member: Option<bool>,
    ) -> anyhow::Result<Self> {
        Self::byond_account_with_secret(key, key_id, None, password_hash, is_member)
    }

    /// Build an ephemeral authenticated BYOND account lease carrying the
    /// `BEGIN KEY` Hub session secret (`KeyBlob+0x18`) for stock `0x0042` / `0x001c`.
    pub fn byond_account_with_secret(
        key: &str,
        key_id: u32,
        key_secret: Option<u32>,
        password_hash: String,
        is_member: Option<bool>,
    ) -> anyhow::Result<Self> {
        let clean = key.trim();
        let ckey = dmrun_core::keys::ckey(clean);
        if ckey.is_empty() {
            bail!("BYOND account key produced an empty ckey");
        }
        let hwid: [u8; 16] = rand::random();
        let bytes = dmrun_protocol::byond_auth::encode_named_auth(clean, key_id, hwid, "")?;
        let hub_cred = (!password_hash.is_empty() || key_secret.is_some()).then_some(HubCred {
            key_id,
            key_secret,
            password_hash,
        });
        Ok(Self::Ephemeral {
            bytes,
            hub_cred,
            ckey: Some(ckey),
            is_guest: false,
            is_member,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Self::Provisioned(record) = self {
            record.active.store(false, Ordering::Release);
        }
    }
}

fn env_hub_cred() -> Option<HubCred> {
    let key_id = dmrun_core::settings::env_var("DMRUN_BYOND_KEY_ID").ok()?.trim().parse::<u32>().ok()?;
    let key_secret = dmrun_core::settings::env_var("DMRUN_BYOND_KEY_SECRET")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&v| v != 0);
    let password_hash = dmrun_core::settings::env_var("DMRUN_BYOND_PWD_HASH").unwrap_or_default();
    if password_hash.is_empty() && key_secret.is_none() {
        return None;
    }
    Some(HubCred {
        key_id,
        key_secret,
        password_hash,
    })
}

impl Record {
    fn load(path: &Path, hub_cred: Option<HubCred>) -> anyhow::Result<Arc<Self>> {
        let bytes = std::fs::read(path).context("read provisioned native credential")?;
        if bytes.is_empty() || bytes.len() > u16::MAX as usize {
            bail!("native credential has an invalid length");
        }
        Ok(Arc::new(Self {
            bytes,
            hub_cred,
            active: AtomicBool::new(false),
        }))
    }

    pub fn claim(self: &Arc<Self>) -> Result<Lease, &'static str> {
        self.active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .map(|_| Lease::Provisioned(self.clone()))
            .map_err(|_| "bridge_busy")
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    ticket_sha256: String,
    auth_file: PathBuf,
    #[serde(default)]
    key_id: Option<u32>,
    #[serde(default)]
    key_secret: Option<u32>,
    #[serde(default)]
    password_hash: Option<String>,
}

impl Credentials {
    pub fn load(mode: &AuthMode) -> anyhow::Result<Self> {
        let path = match mode {
            AuthMode::Single(path) => return Ok(Self::Single(Record::load(path, env_hub_cred())?)),
            AuthMode::Profiles(path) => path,
            AuthMode::Guest => return Ok(Self::Guest),
            AuthMode::Named => return Ok(Self::Named),
        };
        let rows: Vec<Profile> = serde_json::from_reader(std::fs::File::open(path)?)
            .context("parse bridge profile manifest")?;
        let base = path.parent().unwrap_or(Path::new("."));
        let mut records = HashMap::new();
        let mut identities = HashSet::new();
        for row in rows {
            let hub_cred = match (row.key_id, row.key_secret, row.password_hash) {
                (Some(key_id), key_secret, Some(password_hash)) if !password_hash.is_empty() => {
                    Some(HubCred { key_id, key_secret, password_hash })
                }
                (Some(key_id), Some(key_secret), None) if key_secret != 0 => {
                    Some(HubCred { key_id, key_secret: Some(key_secret), password_hash: String::new() })
                }
                (None, None, None) => None,
                _ => bail!("profile Hub credential requires key_id with non-empty password_hash or key_secret"),
            };
            let mut digest = [0u8; 32];
            let hex = row.ticket_sha256.as_bytes();
            if hex.len() != digest.len() * 2 || !hex.iter().all(u8::is_ascii_hexdigit) {
                bail!("invalid bridge ticket digest");
            }
            for (i, pair) in hex.chunks_exact(2).enumerate() {
                digest[i] = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
            }
            let record = Record::load(&base.join(row.auth_file), hub_cred)?;
            if !identities.insert(Sha256::digest(&record.bytes))
                || records.insert(digest, record).is_some()
            {
                bail!("duplicate native identity or ticket in profile manifest");
            }
        }
        if records.is_empty() {
            bail!("empty bridge profile manifest");
        }
        Ok(Self::Profiles(records))
    }

    pub fn claim_guest() -> Lease {
        let hwid: [u8; 16] = rand::random();
        Lease::Ephemeral {
            bytes: dmrun_protocol::byond_auth::encode_guest_auth(hwid),
            hub_cred: None,
            ckey: None,
            is_guest: true,
            is_member: Some(false),
        }
    }

    pub fn claim_named(key: &str, cid: &str) -> Lease {
        Self::claim_named_with_member(key, cid, None)
    }

    pub fn claim_named_with_member(key: &str, cid: &str, is_member: Option<bool>) -> Lease {
        let clean = dmrun_core::keys::clean_key(key);
        if clean.is_empty() {
            return Self::claim_guest();
        }
        let ckey = dmrun_core::keys::ckey(&clean);
        let hwid: [u8; 16] = if cid.is_empty() {
            rand::random()
        } else {
            let digest = Sha256::digest(cid.as_bytes());
            digest[..16].try_into().unwrap()
        };
        match dmrun_protocol::byond_auth::encode_named_auth(&clean, 0, hwid, "") {
            Ok(bytes) => Lease::Ephemeral {
                bytes,
                hub_cred: None,
                ckey: (!ckey.is_empty()).then_some(ckey),
                is_guest: false,
                is_member,
            },
            Err(_) => Self::claim_guest(),
        }
    }

    pub fn claim_ticket(&self, ticket: &str) -> Result<Lease, &'static str> {
        let Self::Profiles(records) = self else {
            return Err("bridge_ticket");
        };
        if !(32..=256).contains(&ticket.len()) {
            return Err("bridge_ticket");
        }
        let digest: [u8; 32] = Sha256::digest(ticket.as_bytes()).into();
        records.get(&digest).ok_or("bridge_ticket")?.claim()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn independent_tickets_select_and_lease_only_their_own_credential() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("profiles.json");
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        for (path, credential) in [("first", "alpha"), ("second", "beta")] {
            std::fs::write(dir.path().join(path), credential).unwrap();
        }
        let row = |ticket: &str, file: &str| json!({"ticket_sha256":format!("{:x}",Sha256::digest(ticket.as_bytes())),"auth_file":file});
        let save = |rows: serde_json::Value| std::fs::write(&cfg, rows.to_string()).unwrap();
        save(json!([row(&a, "first"), row(&b, "second")]));
        let profiles = Credentials::load(&AuthMode::Profiles(cfg.clone())).unwrap();
        let lease_a = profiles.claim_ticket(&a).unwrap();
        let lease_b = profiles.claim_ticket(&b).unwrap();
        assert_eq!(lease_a.bytes(), b"alpha");
        assert_eq!(lease_b.bytes(), b"beta");
        assert!(matches!(profiles.claim_ticket(&a), Err("bridge_busy")));
        assert!(matches!(
            profiles.claim_ticket(&"c".repeat(64)),
            Err("bridge_ticket")
        ));
        drop(lease_a);
        assert!(profiles.claim_ticket(&a).is_ok());
        save(json!([row(&a, "first"), row(&b, "first")]));
        assert!(Credentials::load(&AuthMode::Profiles(cfg.clone())).is_err());
        save(json!([row(&a, "first"), row(&a, "second")]));
        assert!(Credentials::load(&AuthMode::Profiles(cfg)).is_err());
    }

    #[test]
    fn certificate_denial_is_public_and_the_ticket_can_be_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("profiles.json");
        std::fs::write(dir.path().join("test-auth"), b"fixture").unwrap();
        let ticket = "profile-ticket".repeat(4);
        std::fs::write(&config, json!([{
            "ticket_sha256": format!("{:x}", Sha256::digest(ticket.as_bytes())),
            "auth_file": "test-auth",
            "key_id": 41,
            "password_hash": "fixture-hash",
        }]).to_string()).unwrap();
        let profiles = Credentials::load(&AuthMode::Profiles(config)).unwrap();
        let lease = profiles.claim_ticket(&ticket).unwrap();
        assert_eq!(lease.hub_cred().unwrap().key_id, 41);
        assert_eq!(hub_certificate_failed(), json!({"t":"denied", "reason":"hub_certificate_failed"}));
        drop(lease);
        assert_eq!(profiles.claim_ticket(&ticket).unwrap().bytes(), b"fixture");
    }

    #[test]
    fn guest_and_named_modes_produce_valid_auth_packets() {
        let guest = Credentials::claim_guest();
        assert_eq!(guest.bytes().len(), 47);
        let parsed = dmrun_protocol::byond_auth::parse_auth_packet(guest.bytes(), "").unwrap();
        assert!(parsed.is_guest);

        let named = Credentials::claim_named("AliceTest", "cid-1");
        let parsed = dmrun_protocol::byond_auth::parse_auth_packet(named.bytes(), "").unwrap();
        assert!(!parsed.is_guest);
        assert_eq!(parsed.key, "AliceTest");
        assert_eq!(parsed.ckey, "alicetest");
    }
}
