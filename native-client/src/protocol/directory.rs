use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

/// Maximum JSON response size accepted from a server directory mirror (2 MiB).
pub const MAX_DIRECTORY_BYTES: usize = 2 * 1024 * 1024;
/// Maximum JSON size accepted for remote `launcher-presets.json` refresh (64 KiB).
pub const MAX_PRESETS_BYTES: usize = 64 * 1024;
/// Maximum custom server hero banner image size (4 MiB).
pub const MAX_BANNER_BYTES: usize = 4 * 1024 * 1024;
/// Short per-mirror timeout so fallback across Mainland China & global mirrors feels instant.
pub const DIRECTORY_MIRROR_TIMEOUT: Duration = Duration::from_secs(4);
/// Banner download timeout.
pub const BANNER_FETCH_TIMEOUT: Duration = Duration::from_secs(6);

fn default_online() -> bool {
    true
}

fn default_auth_mode() -> String {
    "legacy".to_string()
}

fn deserialize_opt_string_or_int<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val: Option<Value> = Option::deserialize(deserializer)?;
    Ok(match val {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(other) => Some(other.to_string()),
    })
}

/// Server listing entry matching D1's `/api/v1/servers` and static `/servers.json` schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryServerEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub address: String,
    #[serde(default, alias = "webUrl")]
    pub web_url: Option<String>,
    #[serde(default)]
    pub tagline: Option<String>,
    #[serde(default)]
    pub banner_url: Option<String>,
    #[serde(default, alias = "bannerUrls", skip_serializing_if = "Vec::is_empty")]
    pub banner_urls: Vec<String>,
    #[serde(default)]
    pub codebase: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub players: u64,
    #[serde(default)]
    pub max_players: u64,
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    #[serde(default)]
    pub pubkey_auth: bool,
    #[serde(default)]
    pub sso_label: Option<String>,
    #[serde(default = "default_online")]
    pub online: bool,
    #[serde(default)]
    pub last_seen_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, alias = "statusText", skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guests: Option<u64>,
    #[serde(default, alias = "worldId", skip_serializing_if = "Option::is_none")]
    pub world_id: Option<String>,
    #[serde(default, alias = "hubPath", skip_serializing_if = "Option::is_none")]
    pub hub_path: Option<String>,
}

/// Convenience alias matching Hub directory terminology.
pub type DirectoryServer = DirectoryServerEntry;

impl DirectoryServerEntry {
    /// Resolve browser-playable URL: explicit `web_url` when valid `http(s)://`,
    /// otherwise `address` when `address` starts with `http://` or `https://`.
    /// Returns `None` for `byond://`-only servers without an explicit `web_url`.
    pub fn resolved_web_url(&self) -> Option<&str> {
        if let Some(url) = self
            .web_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let lower = url.to_ascii_lowercase();
            if lower.starts_with("http://") || lower.starts_with("https://") {
                return Some(url);
            }
        }
        let addr = self.address.trim();
        let lower = addr.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            Some(addr)
        } else {
            None
        }
    }

    /// Collect deduplicated non-empty banner URLs with `banner_url` first (capped at 12).
    pub fn resolved_banner_urls(&self) -> Vec<String> {
        let mut out = Vec::new();
        for raw in self.banner_url.iter().chain(&self.banner_urls) {
            let trimmed = raw.trim();
            if trimmed.is_empty() || out.len() >= 12 {
                continue;
            }
            if !out.iter().any(|u| u == trimmed) {
                out.push(trimmed.to_owned());
            }
        }
        out
    }
}

impl Default for DirectoryServerEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            address: String::new(),
            web_url: None,
            tagline: None,
            banner_url: None,
            banner_urls: Vec::new(),
            codebase: None,
            language: None,
            tags: Vec::new(),
            players: 0,
            max_players: 0,
            auth_mode: default_auth_mode(),
            pubkey_auth: false,
            sso_label: None,
            online: true,
            last_seen_ms: 0,
            source: None,
            description: None,
            status_text: None,
            guests: None,
            world_id: None,
            hub_path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirectoryMirrorEntry {
    pub url: String,
    #[serde(default)]
    pub operator: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub last_verified_ms: u64,
}

/// Top-level payload returned by `/api/v1/servers` or `/servers.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryResponse {
    #[serde(default)]
    pub mirrors: Vec<DirectoryMirrorEntry>,
    #[serde(
        default,
        alias = "version",
        deserialize_with = "deserialize_opt_string_or_int"
    )]
    pub schema_version: Option<String>,
    #[serde(default, alias = "generated_at_ms")]
    pub generated_at: Option<u64>,
    #[serde(default)]
    pub hub_name: Option<String>,
    #[serde(default)]
    pub pubkey_hex: Option<String>,
    #[serde(default)]
    pub adult_filtered: bool,
    #[serde(default)]
    pub servers: Vec<DirectoryServerEntry>,
}

/// Validate a remote `http://` or `https://` URL (rejecting `file://`, credentials,
/// control characters, whitespace, or missing host).
pub fn validate_http_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL cannot be empty".to_string());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("URL contains invalid control or whitespace characters".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(format!(
            "Unsupported URL scheme (must be http:// or https://): {trimmed}"
        ));
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("Invalid URL '{trimmed}': {e}"))?;
    if !parsed.has_host() {
        return Err(format!("URL is missing host: {trimmed}"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not embed credentials".to_string());
    }
    Ok(parsed.to_string())
}

/// Normalize a user-supplied directory mirror URL.
///
/// If the user enters a bare hub origin (`https://hub.dmrun.org` or `https://hub.dmrun.org/`),
/// appends `/api/v1/servers`. Explicit paths (`/servers.json`, `/hub/api/v1/servers`, etc.)
/// are preserved verbatim.
pub fn normalize_directory_mirror_url(raw: &str) -> Result<String, String> {
    let validated = validate_http_url(raw)?;
    let mut url = url::Url::parse(&validated).map_err(|e| format!("Invalid mirror URL: {e}"))?;
    if url.path().is_empty() || url.path() == "/" {
        url.set_path("/api/v1/servers");
    }
    Ok(url.to_string())
}

/// Parse a directory document, including legacy mirror-only discovery metadata.
pub fn parse_directory_json(text: &str) -> Result<DirectoryResponse, String> {
    parse_directory_document(text, false)
}

fn parse_directory_document(text: &str, require_servers: bool) -> Result<DirectoryResponse, String> {
    let raw: Value =
        serde_json::from_str(text).map_err(|e| format!("Invalid directory JSON: {e}"))?;
    let mut directory = if raw.is_array() {
        let servers: Vec<DirectoryServerEntry> =
            serde_json::from_value(raw).map_err(|e| format!("Invalid server list JSON: {e}"))?;
        DirectoryResponse {
            servers,
            ..Default::default()
        }
    } else if raw.is_object() && (!require_servers || raw.get("servers").is_some_and(Value::is_array)) {
        serde_json::from_value(raw).map_err(|e| format!("Invalid directory response JSON: {e}"))?
    } else {
        return Err("Directory JSON must contain a server array".to_string());
    };
    if require_servers && !directory.servers.is_empty() {
        directory.servers.retain(|s| usable_station_address(&s.address));
        if directory.servers.is_empty() {
            return Err("Directory has no usable addresses".to_string());
        }
    }
    Ok(directory)
}

// Accept legacy bare hosts as well as the launcher's supported schemes.
// Parse only for validation. Keep the original scheme, port and mount path.
fn usable_station_address(raw: &str) -> bool {
    let address = raw.trim();
    let endpoint = match address.split_once("://") {
        Some((scheme, rest)) => {
            if !matches!(scheme.to_ascii_lowercase().as_str(),
                "http" | "https" | "ws" | "wss" | "byond" | "dmrun" | "dmruns") {
                return false;
            }
            if scheme.eq_ignore_ascii_case("byond")
                && rest.len() >= 12
                && rest[..12].eq_ignore_ascii_case("byond.world.")
            {
                return dmrun_protocol::byond_auth::is_byond_world_ref(address);
            }
            rest
        }
        None => address,
    };
    if endpoint.is_empty() || endpoint.starts_with('/') || endpoint.contains('\\')
        || endpoint.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    url::Url::parse(&format!("https://{endpoint}")).is_ok_and(|url| {
        url.has_host() && url.username().is_empty() && url.password().is_none() && url.port() != Some(0)
    })
}

/// Aggregated result from querying multiple federated Hubs/mirrors in parallel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FederatedDirectoryResult {
    /// Normalized URLs of all Hubs/mirrors that responded successfully (in input priority order).
    pub responding_hubs: Vec<String>,
    /// Primary responding Hub URL (first healthy Hub in input order) for compact UI badges.
    pub primary_hub: String,
    /// Non-fatal per-Hub errors for any Hubs that failed or timed out.
    pub errors: Vec<String>,
    /// Merged and deduplicated directory response across all responding Hubs.
    pub directory: DirectoryResponse,
}

fn build_directory_agent(url: &str, timeout: Duration) -> ureq::Agent {
    let is_loopback = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|h| h == "localhost" || h == "127.0.0.1" || h == "::1" || h == "[::1]");
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout_write(timeout)
        .timeout(timeout)
        .user_agent("DMRun-NativeClient/0.1");
    if is_loopback {
        builder = builder.try_proxy_from_env(false);
    }
    builder.build()
}

/// Canonicalize a server address for federated deduplication (lowercased scheme/host,
/// default ports omitted, trailing slash stripped).
pub fn canonical_server_address(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        parsed.set_fragment(None);
        let scheme = parsed.scheme().to_ascii_lowercase();
        if let Some(host) = parsed.host_str() {
            let host_lower = host.to_ascii_lowercase();
            let port_suffix = match (scheme.as_str(), parsed.port()) {
                ("http", Some(80)) | ("https", Some(443)) | (_, None) => String::new(),
                (_, Some(p)) => format!(":{p}"),
            };
            let path = parsed.path().trim_end_matches('/');
            let query = parsed
                .query()
                .map(|q| format!("?{q}"))
                .unwrap_or_default();
            return format!("{scheme}://{host_lower}{port_suffix}{path}{query}");
        }
    }
    trimmed.trim_end_matches('/').to_ascii_lowercase()
}

fn canonical_server_key(entry: &DirectoryServerEntry) -> (String, String) {
    (
        entry.id.trim().to_ascii_lowercase(),
        canonical_server_address(&entry.address),
    )
}

fn server_metadata_score(entry: &DirectoryServerEntry) -> u8 {
    let mut score = 0u8;
    if entry.web_url.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        score += 1;
    }
    if entry.banner_url.as_deref().is_some_and(|s| !s.trim().is_empty())
        || !entry.banner_urls.is_empty()
    {
        score += 1;
    }
    if entry.tagline.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        score += 1;
    }
    if entry.codebase.as_deref().is_some_and(|s| !s.trim().is_empty() && s != "unknown") {
        score += 1;
    }
    if entry.language.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        score += 1;
    }
    if entry.sso_label.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        score += 1;
    }
    if !entry.tags.is_empty() {
        score += 1;
    }
    if entry.pubkey_auth {
        score += 1;
    }
    score
}

fn server_merge_rank(entry: &DirectoryServerEntry) -> (u64, bool, u64, u64, u8) {
    (
        entry.last_seen_ms,
        entry.online,
        entry.players,
        entry.max_players,
        server_metadata_score(entry),
    )
}

fn merge_server_entries(
    existing: DirectoryServerEntry,
    candidate: DirectoryServerEntry,
) -> DirectoryServerEntry {
    let (mut winner, other) = if server_merge_rank(&candidate) > server_merge_rank(&existing) {
        (candidate, existing)
    } else {
        (existing, candidate)
    };

    if winner.id.trim().is_empty() && !other.id.trim().is_empty() {
        winner.id = other.id;
    }
    if winner.name.trim().is_empty() && !other.name.trim().is_empty() {
        winner.name = other.name;
    }
    if winner.web_url.as_deref().map(str::trim).unwrap_or("").is_empty() {
        winner.web_url = other.web_url;
    }
    if winner.tagline.as_deref().map(str::trim).unwrap_or("").is_empty() {
        winner.tagline = other.tagline;
    }
    if winner.banner_url.as_deref().map(str::trim).unwrap_or("").is_empty() {
        winner.banner_url = other.banner_url;
    }
    if winner.banner_urls.is_empty() && !other.banner_urls.is_empty() {
        winner.banner_urls = other.banner_urls;
    }
    if winner.banner_url.as_deref().map(str::trim).unwrap_or("").is_empty() {
        winner.banner_url = winner.banner_urls.first().cloned();
    }
    if winner.codebase.as_deref().map(str::trim).unwrap_or("").is_empty()
        || winner.codebase.as_deref() == Some("unknown")
    {
        if other.codebase.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            winner.codebase = other.codebase;
        }
    }
    if winner.language.as_deref().map(str::trim).unwrap_or("").is_empty() {
        winner.language = other.language;
    }
    if winner.tags.is_empty() && !other.tags.is_empty() {
        winner.tags = other.tags;
    }
    if winner.max_players == 0 && other.max_players > 0 {
        winner.max_players = other.max_players;
    }
    if winner.sso_label.as_deref().map(str::trim).unwrap_or("").is_empty() {
        winner.sso_label = other.sso_label;
    }
    if !winner.pubkey_auth && other.pubkey_auth {
        winner.pubkey_auth = true;
    }
    winner
}

/// Merge and deduplicate responses from multiple federated Hubs/mirrors.
///
/// Servers are deduplicated by canonical `(id, address)`, preferring the entry with the
/// freshest `last_seen_ms` and highest online metadata while backfilling missing optional
/// fields (such as `web_url` or `banner_url`) from secondary sources.
pub fn merge_federated_directories(responses: &[(String, DirectoryResponse)]) -> DirectoryResponse {
    let mut merged = DirectoryResponse::default();
    let mut servers_by_key: HashMap<(String, String), DirectoryServerEntry> = HashMap::new();
    let mut mirrors_by_url: HashMap<String, DirectoryMirrorEntry> = HashMap::new();
    let mut mirror_order: Vec<String> = Vec::new();

    for (_, resp) in responses {
        if merged.schema_version.is_none() {
            merged.schema_version = resp.schema_version.clone();
        }
        if let Some(ts) = resp.generated_at {
            merged.generated_at = Some(merged.generated_at.map_or(ts, |prev| prev.max(ts)));
        }
        if merged.hub_name.is_none() {
            merged.hub_name = resp.hub_name.clone();
        }
        if merged.pubkey_hex.is_none() {
            merged.pubkey_hex = resp.pubkey_hex.clone();
        }

        for server in &resp.servers {
            let key = canonical_server_key(server);
            match servers_by_key.remove(&key) {
                Some(existing) => {
                    servers_by_key.insert(key, merge_server_entries(existing, server.clone()));
                }
                None => {
                    servers_by_key.insert(key, server.clone());
                }
            }
        }

        for mirror in &resp.mirrors {
            let key = mirror.url.trim().trim_end_matches('/').to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            match mirrors_by_url.get_mut(&key) {
                Some(existing) => {
                    if mirror.last_verified_ms > existing.last_verified_ms {
                        *existing = mirror.clone();
                    }
                }
                None => {
                    mirror_order.push(key.clone());
                    mirrors_by_url.insert(key, mirror.clone());
                }
            }
        }
    }

    let mut servers: Vec<DirectoryServerEntry> = servers_by_key.into_values().collect();
    servers.sort_by(|a, b| {
        (
            !a.online,
            Reverse(a.players),
            Reverse(a.last_seen_ms),
            a.name.to_ascii_lowercase(),
            a.id.to_ascii_lowercase(),
        )
            .cmp(&(
                !b.online,
                Reverse(b.players),
                Reverse(b.last_seen_ms),
                b.name.to_ascii_lowercase(),
                b.id.to_ascii_lowercase(),
            ))
    });

    merged.servers = servers;
    merged.mirrors = mirror_order
        .into_iter()
        .filter_map(|k| mirrors_by_url.remove(&k))
        .collect();
    merged
}

/// Query all configured federated Hubs/mirrors in parallel (bounded 4-second timeout each),
/// merging and deduplicating servers by canonical `(id, address)` while preferring freshest
/// `last_seen_ms` and highest online metadata.
///
/// Gracefully succeeds as long as ANY Hub responds, eliminating single-Hub SPOF while
/// preserving regional mirror speed.
pub fn fetch_directory_federated(hubs: &[String]) -> Result<FederatedDirectoryResult, String> {
    if hubs.is_empty() {
        return Err("No directory hubs configured".to_string());
    }

    let mut normalized_hubs: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for raw in hubs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match normalize_directory_mirror_url(trimmed) {
            Ok(url) => {
                if !normalized_hubs.iter().any(|u| u.eq_ignore_ascii_case(&url)) {
                    normalized_hubs.push(url);
                }
            }
            Err(e) => errors.push(format!("{trimmed}: {e}")),
        }
    }

    if normalized_hubs.is_empty() {
        return if errors.is_empty() {
            Err("No valid directory hubs configured".to_string())
        } else {
            Err(format!("All federated hubs failed: {}", errors.join(" | ")))
        };
    }

    let outcomes: Vec<(String, Result<DirectoryResponse, String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = normalized_hubs
            .iter()
            .map(|url| {
                scope.spawn(move || {
                    let agent = build_directory_agent(url, DIRECTORY_MIRROR_TIMEOUT);
                    (url.clone(), fetch_directory_single(&agent, url))
                })
            })
            .collect();

        handles
            .into_iter()
            .map(|h| match h.join() {
                Ok(pair) => pair,
                Err(_) => (String::new(), Err("federated fetch thread panicked".to_string())),
            })
            .collect()
    });

    let mut successes: Vec<(String, DirectoryResponse)> = Vec::new();
    for (url, outcome) in outcomes {
        match outcome {
            Ok(dir) => successes.push((url, dir)),
            Err(e) => {
                if url.is_empty() {
                    errors.push(e);
                } else {
                    errors.push(format!("{url}: {e}"));
                }
            }
        }
    }

    if successes.is_empty() {
        return Err(format!(
            "All federated hubs failed: {}",
            errors.join(" | ")
        ));
    }

    let responding_hubs: Vec<String> = successes.iter().map(|(u, _)| u.clone()).collect();
    let primary_hub = responding_hubs[0].clone();
    let directory = merge_federated_directories(&successes);

    Ok(FederatedDirectoryResult {
        responding_hubs,
        primary_hub,
        errors,
        directory,
    })
}

/// Try configured community directory mirrors in order (Mainland China mirror first,
/// then global custom-domain Cloudflare Worker endpoint) with a 4-second timeout per mirror.
///
/// Returns `(responding_mirror_url, parsed_directory)` from the first healthy mirror.
pub fn fetch_directory_with_fallback(
    mirrors: &[String],
) -> Result<(String, DirectoryResponse), String> {
    if mirrors.is_empty() {
        return Err("No directory mirrors configured".to_string());
    }

    let mut errors = Vec::new();
    for raw_mirror in mirrors {
        let trimmed = raw_mirror.trim();
        if trimmed.is_empty() {
            continue;
        }
        let url = match normalize_directory_mirror_url(trimmed) {
            Ok(u) => u,
            Err(e) => {
                errors.push(format!("{trimmed}: {e}"));
                continue;
            }
        };

        let agent = build_directory_agent(&url, DIRECTORY_MIRROR_TIMEOUT);
        match fetch_directory_single(&agent, &url) {
            Ok(dir) => return Ok((url, dir)),
            Err(e) => errors.push(format!("{url}: {e}")),
        }
    }

    if errors.is_empty() {
        Err("No valid directory mirrors configured".to_string())
    } else {
        Err(format!(
            "All directory mirrors failed: {}",
            errors.join(" | ")
        ))
    }
}

fn fetch_directory_single(agent: &ureq::Agent, url: &str) -> Result<DirectoryResponse, String> {
    let resp = agent
        .get(url)
        .set("Accept", "application/json")
        .set("Accept-Encoding", "identity")
        .set("Cache-Control", "no-cache")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("HTTP {code}"),
            ureq::Error::Transport(t) => format!("network error: {t}"),
        })?;

    let header_adult_filtered = resp
        .header("X-DMRun-Adult-Filtered")
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false);

    let mut bytes = Vec::new();
    resp.into_reader()
        .take((MAX_DIRECTORY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read error: {e}"))?;
    if bytes.len() > MAX_DIRECTORY_BYTES {
        return Err(format!(
            "directory payload exceeds {} MiB limit",
            MAX_DIRECTORY_BYTES / (1024 * 1024)
        ));
    }
    // Defense-in-depth: if a reverse proxy cache ever serves raw gzipped JSON without
    // setting `Content-Encoding: gzip`, decompress safely with the same size cap.
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&bytes[..])
            .take((MAX_DIRECTORY_BYTES + 1) as u64)
            .read_to_end(&mut decoded)
            .map_err(|e| format!("gzip decode error: {e}"))?;
        if decoded.len() > MAX_DIRECTORY_BYTES {
            return Err(format!(
                "decompressed directory payload exceeds {} MiB limit",
                MAX_DIRECTORY_BYTES / (1024 * 1024)
            ));
        }
        bytes = decoded;
    }
    let text = String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8: {e}"))?;
    // A metadata-only document cannot satisfy a server list request. Try another mirror.
    let mut parsed = parse_directory_document(&text, true)?;
    if header_adult_filtered {
        parsed.adult_filtered = true;
    }
    Ok(parsed)
}

/// Fetch a community server's custom hero banner image safely.
///
/// Validates `http://`/`https://` URL and enforces a strict 4 MiB download cap.
pub fn fetch_server_banner_bytes(banner_url: &str) -> Result<Vec<u8>, String> {
    let url = validate_http_url(banner_url)?;
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(BANNER_FETCH_TIMEOUT)
        .timeout_read(BANNER_FETCH_TIMEOUT)
        .timeout(BANNER_FETCH_TIMEOUT)
        .user_agent("DMRun-NativeClient/0.1")
        .build();

    let resp = agent
        .get(&url)
        .set("Accept", "image/png,image/jpeg,image/webp,image/*;q=0.8")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("Banner HTTP {code}"),
            ureq::Error::Transport(t) => format!("Banner network error: {t}"),
        })?;

    let mut bytes = Vec::new();
    resp.into_reader()
        .take((MAX_BANNER_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed reading banner image: {e}"))?;
    if bytes.len() > MAX_BANNER_BYTES {
        return Err(format!(
            "Banner image exceeds {} MiB limit",
            MAX_BANNER_BYTES / (1024 * 1024)
        ));
    }
    if bytes.is_empty() {
        return Err("Banner image body was empty".to_string());
    }
    Ok(bytes)
}

/// Extract a concise host label from a mirror URL for compact UI pills.
pub fn mirror_display_host(mirror_url: &str) -> String {
    if let Ok(u) = url::Url::parse(mirror_url) {
        if let Some(host) = u.host_str() {
            return match u.port() {
                Some(p) => format!("{host}:{p}"),
                None => host.to_string(),
            };
        }
    }
    mirror_url.to_string()
}

/// Default BYOND Hub game path queried when falling back directly to `www.byond.com`.
pub const DEFAULT_BYOND_HUB_GAME_PATH: &str = "Exadv1/SpaceStation13";

/// Derive ordered `<origin>/api/v1/byond-hub` candidate URLs from configured directory mirrors.
pub fn derive_byond_hub_endpoint_urls(mirrors: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_origin = |origin: String| {
        let endpoint = format!("{}/api/v1/byond-hub", origin.trim_end_matches('/'));
        if !out.iter().any(|u: &String| u.eq_ignore_ascii_case(&endpoint)) {
            out.push(endpoint);
        }
    };
    for raw in mirrors {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(parsed) = url::Url::parse(trimmed) else {
            continue;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            continue;
        }
        let Some(host) = parsed.host_str() else {
            continue;
        };
        let port_part = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let origin = format!("{}://{host}{port_part}", parsed.scheme());
        push_origin(origin);
        if host.eq_ignore_ascii_case("hub.dmrun.org") {
            push_origin("https://dmrun.org".to_string());
        }
    }
    push_origin("https://dmrun.org".to_string());
    out
}

/// Parse a `GET /api/v1/byond-hub` JSON response into normalized `DirectoryServerEntry` items
/// tagged with `source: Some("byond_hub")`, `auth_mode: "byond"`, and `web_url: None`.
pub fn parse_byond_hub_json(text: &str) -> Result<Vec<DirectoryServerEntry>, String> {
    let raw: Value =
        serde_json::from_str(text).map_err(|e| format!("Invalid BYOND Hub JSON: {e}"))?;
    let list = if let Some(arr) = raw.as_array() {
        arr
    } else if let Some(arr) = raw.get("servers").and_then(Value::as_array) {
        arr
    } else {
        return Err("BYOND Hub JSON missing servers array".to_string());
    };
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let addr_raw = obj
            .get("connect_url")
            .or_else(|| obj.get("address"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if addr_raw.is_empty() || !usable_station_address(addr_raw) {
            continue;
        }
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(addr_raw)
            .to_string();
        let description = obj
            .get("description")
            .or_else(|| obj.get("tagline"))
            .or_else(|| obj.get("status_text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let status_text = obj
            .get("status_text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let world_id = obj
            .get("world_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let hub_path = obj
            .get("hub_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| Some(DEFAULT_BYOND_HUB_GAME_PATH.to_string()));
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                world_id
                    .as_deref()
                    .map(|wid| format!("byond:{wid}"))
                    .unwrap_or_else(|| addr_raw.to_string())
            });
        let players = obj.get("players").and_then(Value::as_u64).unwrap_or(0);
        let guests = obj.get("guests").and_then(Value::as_u64);
        let last_seen_ms = obj.get("last_seen_ms").and_then(Value::as_u64).unwrap_or(0);
        let tags = obj
            .get("tags")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        out.push(DirectoryServerEntry {
            id,
            name,
            address: addr_raw.to_string(),
            web_url: None,
            tagline: description.clone(),
            banner_url: None,
            banner_urls: Vec::new(),
            codebase: None,
            language: None,
            tags,
            players,
            max_players: 0,
            auth_mode: "byond".to_string(),
            pubkey_auth: false,
            sso_label: None,
            online: obj.get("online").and_then(Value::as_bool).unwrap_or(true),
            last_seen_ms,
            source: Some("byond_hub".to_string()),
            description,
            status_text,
            guests,
            world_id,
            hub_path,
        });
    }
    Ok(out)
}

/// Convert direct `dmrun_protocol::byond_directory::ByondHubWorld` entries into
/// launcher `DirectoryServerEntry` listings (`source: "byond_hub"`, `auth_mode: "byond"`, `web_url: None`).
pub fn byond_worlds_to_directory_entries(
    worlds: Vec<dmrun_protocol::byond_directory::ByondHubWorld>,
) -> Vec<DirectoryServerEntry> {
    let mut out = Vec::with_capacity(worlds.len());
    for w in worlds {
        let addr = w.byond_url.trim();
        if addr.is_empty() || !usable_station_address(addr) {
            continue;
        }
        let name = if w.title.trim().is_empty() {
            addr.to_string()
        } else {
            w.title.trim().to_string()
        };
        let status_clean = w.status_text.trim().to_string();
        let desc = if status_clean.is_empty() {
            None
        } else {
            Some(status_clean.chars().take(240).collect())
        };
        let wid = (!w.world_id.trim().is_empty()).then(|| w.world_id.trim().to_string());
        let id = wid
            .as_deref()
            .map(|id| format!("byond:{id}"))
            .unwrap_or_else(|| addr.to_string());
        let hub_path = if w.hub_path.trim().is_empty() {
            Some(DEFAULT_BYOND_HUB_GAME_PATH.to_string())
        } else {
            Some(w.hub_path.trim().to_string())
        };
        out.push(DirectoryServerEntry {
            id,
            name,
            address: addr.to_string(),
            web_url: None,
            tagline: desc.clone(),
            banner_url: None,
            banner_urls: Vec::new(),
            codebase: None,
            language: None,
            tags: Vec::new(),
            players: u64::from(w.total_players),
            max_players: 0,
            auth_mode: "byond".to_string(),
            pubkey_auth: false,
            sso_label: None,
            online: true,
            last_seen_ms: 0,
            source: Some("byond_hub".to_string()),
            description: desc,
            status_text: (!status_clean.is_empty()).then_some(status_clean),
            guests: Some(u64::from(w.guests)),
            world_id: wid,
            hub_path,
        });
    }
    out.sort_by(|a, b| {
        Reverse(a.players)
            .cmp(&Reverse(b.players))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    out
}

/// Result of fetching live BYOND Hub directory entries (via Hub/Mirror or direct fallback).
#[derive(Debug, Clone, Default)]
pub struct ByondHubDirectoryFetch {
    pub servers: Vec<DirectoryServerEntry>,
    pub adult_filtered: bool,
}

fn is_adult_boundary(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t'
            | b'\r'
            | b'\n'
            | b'['
            | b']'
            | b'('
            | b')'
            | b'{'
            | b'}'
            | b'/'
            | b'|'
            | b','
            | b';'
            | b':'
            | b'-'
            | b'_'
            | b'"'
            | b'\''
            | b'`'
            | b'!'
            | b'?'
            | b'.'
            | b'~'
    )
}

fn contains_adult_token(lower: &str, token: &str) -> bool {
    let bytes = lower.as_bytes();
    let tbytes = token.as_bytes();
    let mut start = 0usize;
    while let Some(pos) = lower[start..].find(token) {
        let abs = start + pos;
        let end = abs + tbytes.len();
        let left_ok = abs == 0 || is_adult_boundary(bytes[abs - 1]) || !bytes[abs - 1].is_ascii();
        let right_ok = end == bytes.len() || is_adult_boundary(bytes[end]) || !bytes[end].is_ascii();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Conservative client-side adult/18+ check used when a distributor/mirror policy blocks 18+
/// servers and BYOND Hub listing falls back directly to `byond.com`.
pub fn is_adult_directory_entry(entry: &DirectoryServerEntry) -> bool {
    let mut combined = String::new();
    combined.push_str(&entry.name);
    if let Some(t) = entry.tagline.as_deref() {
        combined.push(' ');
        combined.push_str(t);
    }
    if let Some(d) = entry.description.as_deref() {
        combined.push(' ');
        combined.push_str(d);
    }
    if let Some(s) = entry.status_text.as_deref() {
        combined.push(' ');
        combined.push_str(s);
    }
    for tag in &entry.tags {
        combined.push(' ');
        combined.push_str(tag);
    }
    for zh in ["18禁", "成人向", "成年人专属", "仅限成年人", "限制级"] {
        if combined.contains(zh) {
            return true;
        }
    }
    let lower = combined.to_ascii_lowercase();
    for tok in [
        "18+",
        "+18",
        "r18",
        "r-18",
        "nsfw",
        "erp",
        "merp",
        "m/erp",
        "smut",
        "lewd",
        "yiff",
        "vore",
        "fetish",
        "kink",
        "bdsm",
        "gooning",
        "porn",
        "rape",
        "adults only",
        "adult only",
        "18 only",
        "18 and over",
        "18 plus",
    ] {
        if contains_adult_token(&lower, tok) {
            return true;
        }
    }
    false
}

/// Fetch live BYOND Hub SS13 servers from the configured Hub/Mirror `/api/v1/byond-hub`
/// endpoint (with automatic mirror failover), falling back directly to BYOND's official
/// `live_info` and `?format=text` feeds if all Hub mirrors fail or return empty.
pub fn fetch_byond_hub_directory(mirrors: &[String]) -> Result<Vec<DirectoryServerEntry>, String> {
    fetch_byond_hub_directory_with_policy(mirrors, false).map(|r| r.servers)
}

/// Same as `fetch_byond_hub_directory`, also reporting whether the mirror applied adult filtering
/// and enforcing local filtering on direct `byond.com` fallback when `hide_adult_fallback` is true.
pub fn fetch_byond_hub_directory_with_policy(
    mirrors: &[String],
    hide_adult_fallback: bool,
) -> Result<ByondHubDirectoryFetch, String> {
    let mut errors = Vec::new();
    for url in derive_byond_hub_endpoint_urls(mirrors) {
        let agent = build_directory_agent(&url, DIRECTORY_MIRROR_TIMEOUT);
        match fetch_byond_hub_single(&agent, &url) {
            Ok(mut fetched) if !fetched.servers.is_empty() => {
                if hide_adult_fallback || fetched.adult_filtered {
                    fetched.servers.retain(|s| !is_adult_directory_entry(s));
                }
                return Ok(fetched);
            }
            Ok(_) => errors.push(format!("{url}: empty server list")),
            Err(e) => errors.push(format!("{url}: {e}")),
        }
    }

    let direct_timeout = Duration::from_secs(8);
    match dmrun_protocol::byond_directory::fetch_byond_live_info(
        DEFAULT_BYOND_HUB_GAME_PATH,
        direct_timeout,
    ) {
        Ok(worlds) if !worlds.is_empty() => {
            let mut mapped = byond_worlds_to_directory_entries(worlds);
            if hide_adult_fallback {
                mapped.retain(|s| !is_adult_directory_entry(s));
            }
            if !mapped.is_empty() {
                return Ok(ByondHubDirectoryFetch {
                    servers: mapped,
                    adult_filtered: hide_adult_fallback,
                });
            }
        }
        Ok(_) => errors.push("byond live_info returned empty list".to_string()),
        Err(e) => errors.push(format!("byond live_info: {e}")),
    }

    match dmrun_protocol::byond_directory::fetch_byond_hub_text(
        DEFAULT_BYOND_HUB_GAME_PATH,
        direct_timeout,
    ) {
        Ok(worlds) if !worlds.is_empty() => {
            let mut mapped = byond_worlds_to_directory_entries(worlds);
            if hide_adult_fallback {
                mapped.retain(|s| !is_adult_directory_entry(s));
            }
            if !mapped.is_empty() {
                return Ok(ByondHubDirectoryFetch {
                    servers: mapped,
                    adult_filtered: hide_adult_fallback,
                });
            }
            errors.push("byond text feed had no usable servers".to_string());
        }
        Ok(_) => errors.push("byond text feed returned empty list".to_string()),
        Err(e) => errors.push(format!("byond text feed: {e}")),
    }

    Err(format!(
        "BYOND Hub directory unavailable: {}",
        errors.join(" | ")
    ))
}

fn fetch_byond_hub_single(
    agent: &ureq::Agent,
    url: &str,
) -> Result<ByondHubDirectoryFetch, String> {
    let resp = agent
        .get(url)
        .set("Accept", "application/json")
        .set("Accept-Encoding", "identity")
        .set("Cache-Control", "no-cache")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("HTTP {code}"),
            ureq::Error::Transport(t) => format!("network error: {t}"),
        })?;
    let header_adult_filtered = resp
        .header("X-DMRun-Adult-Filtered")
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false);
    let mut bytes = Vec::new();
    resp.into_reader()
        .take((MAX_DIRECTORY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read error: {e}"))?;
    if bytes.len() > MAX_DIRECTORY_BYTES {
        return Err("BYOND Hub payload exceeds size limit".to_string());
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&bytes[..])
            .take((MAX_DIRECTORY_BYTES + 1) as u64)
            .read_to_end(&mut decoded)
            .map_err(|e| format!("gzip decode error: {e}"))?;
        if decoded.len() > MAX_DIRECTORY_BYTES {
            return Err("decompressed BYOND Hub payload exceeds size limit".to_string());
        }
        bytes = decoded;
    }
    let text = String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8: {e}"))?;
    let json_adult_filtered = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("adult_filtered").and_then(Value::as_bool))
        .unwrap_or(false);
    let servers = parse_byond_hub_json(&text)?;
    Ok(ByondHubDirectoryFetch {
        servers,
        adult_filtered: header_adult_filtered || json_adult_filtered,
    })
}

/// Fetch an updated `launcher-presets.json` from a distributor-declared HTTPS URL.
/// Enforces same-origin redirects and a strict 64 KiB ceiling.
pub fn fetch_remote_launcher_presets(
    url: &str,
) -> Result<crate::config::LauncherPresets, String> {
    let trimmed = url.trim();
    if !crate::config::is_allowed_presets_url(trimmed) {
        return Err("Unsupported presets_url scheme or host".to_string());
    }
    let expected_origin = crate::config::presets_url_origin(trimmed)
        .ok_or_else(|| "Invalid presets_url origin".to_string())?;
    let mut builder = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .redirects(2);
    if trimmed.starts_with("http://127.0.0.1")
        || trimmed.starts_with("http://localhost")
        || trimmed.starts_with("http://[::1]")
    {
        builder = builder.try_proxy_from_env(false);
    }
    let agent = builder.build();
    let resp = agent
        .get(trimmed)
        .set("Accept", "application/json")
        .set("Cache-Control", "no-cache")
        .call()
        .map_err(|e| format!("Failed to fetch launcher presets: {e}"))?;
    let final_origin = crate::config::presets_url_origin(resp.get_url());
    if final_origin.as_deref() != Some(expected_origin.as_str()) {
        return Err("Rejected cross-origin redirect for launcher presets".to_string());
    }
    let mut buf = Vec::new();
    resp.into_reader()
        .take((MAX_PRESETS_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed reading launcher presets body: {e}"))?;
    if buf.len() > MAX_PRESETS_BYTES {
        return Err("Remote launcher presets exceeded 64 KiB limit".to_string());
    }
    let mut parsed: crate::config::LauncherPresets = serde_json::from_slice(&buf)
        .map_err(|e| format!("Invalid remote launcher presets JSON: {e}"))?;
    if parsed.schema_version == 0 {
        return Err("Remote launcher presets missing schema_version".to_string());
    }
    if !parsed.has_distributor_override() {
        return Err("Remote launcher presets declare no distributor override".to_string());
    }
    if parsed.presets_url.as_deref().map(str::trim).unwrap_or("").is_empty() {
        parsed.presets_url = Some(trimmed.to_string());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn directory_distinguishes_empty_lists_from_malformed_mirrors() {
        let cases: Value = serde_json::from_str(include_str!("../../tests/launcher-addresses.json")).unwrap();
        for key in ["valid", "invalid"] {
            for address in cases[key].as_array().unwrap() {
                let body = serde_json::json!([{ "address": address }]).to_string();
                assert_eq!(parse_directory_document(&body, true).is_ok(), key == "valid", "{address}");
                if key == "valid" {
                    assert!(crate::protocol::parse_address(address.as_str().unwrap()).is_ok(), "{address}");
                }
            }
        }
        for bad in [
            r#"{}"#, r#"{"error":"maintenance"}"#, r#"{"servers":null}"#, r#"{"mirrors":[]}"#,
            r#"{"servers":[{"name":"admin list","play_url":"https://example.test/"}]}"#,
        ] {
            assert!(parse_directory_document(bad, true).is_err());
        }
        for empty in ["[]", r#"{"servers":[]}"#] {
            assert!(parse_directory_document(empty, true).unwrap().servers.is_empty());
        }
    }

    #[test]
    fn parses_optional_web_url_and_resolves_browser_play_url() {
        let payload = serde_json::json!({
            "schema_version": 1,
            "generated_at": 1_800_000_000_000u64,
            "hub_name": "DMRun Community Directory",
            "servers": [
                {
                    "id": "http-default",
                    "name": "Orbit Station",
                    "address": "https://station.example.org/play/",
                    "players": 24,
                    "online": true,
                    "last_seen_ms": 1_800_000_000_000u64
                },
                {
                    "id": "explicit-web",
                    "name": "Hybrid Station",
                    "address": "byond://hybrid.example.org:8382",
                    "web_url": "https://play.hybrid.example.org/",
                    "players": 12,
                    "online": true,
                    "last_seen_ms": 1_800_000_000_000u64
                },
                {
                    "id": "byond-only",
                    "name": "Classic BYOND",
                    "address": "byond://classic.example.org:8382",
                    "web_url": null,
                    "players": 8,
                    "online": true,
                    "last_seen_ms": 1_800_000_000_000u64
                },
                {
                    "id": "camel-alias",
                    "name": "Camel Web",
                    "address": "byond://camel.example.org:8382",
                    "webUrl": "https://camel.example.org/play/",
                    "players": 4,
                    "online": true,
                    "last_seen_ms": 1_800_000_000_000u64
                }
            ]
        })
        .to_string();

        let dir = parse_directory_json(&payload).expect("parse directory with web_url");
        assert_eq!(dir.servers.len(), 4);
        assert_eq!(dir.servers[0].web_url, None);
        assert_eq!(
            dir.servers[0].resolved_web_url(),
            Some("https://station.example.org/play/")
        );
        assert_eq!(
            dir.servers[1].web_url.as_deref(),
            Some("https://play.hybrid.example.org/")
        );
        assert_eq!(
            dir.servers[1].resolved_web_url(),
            Some("https://play.hybrid.example.org/")
        );
        assert_eq!(dir.servers[2].web_url, None);
        assert_eq!(dir.servers[2].resolved_web_url(), None);
        assert_eq!(
            dir.servers[3].web_url.as_deref(),
            Some("https://camel.example.org/play/")
        );
    }

    #[test]
    fn merges_and_deduplicates_federated_directories_by_canonical_id_and_address() {
        let hub_a = DirectoryResponse {
            schema_version: Some("1".into()),
            generated_at: Some(1000),
            hub_name: Some("Hub A".into()),
            pubkey_hex: Some("a".repeat(64)),
            adult_filtered: false,
            mirrors: vec![DirectoryMirrorEntry {
                url: "https://mirror.example.org/".into(),
                operator: "CN".into(),
                region: "CN".into(),
                last_verified_ms: 500,
            }],
            servers: vec![
                DirectoryServerEntry {
                    id: "Shared-Station".into(),
                    name: "Shared Station (Stale)".into(),
                    address: "https://PLAY.example.org:443/play/".into(),
                    web_url: None,
                    banner_url: Some("https://cdn.example.org/banner.png".into()),
                    players: 18,
                    max_players: 100,
                    online: true,
                    last_seen_ms: 1000,
                    ..Default::default()
                },
                DirectoryServerEntry {
                    id: "same-id".into(),
                    name: "Community One".into(),
                    address: "https://one.example.org/".into(),
                    players: 10,
                    online: true,
                    last_seen_ms: 1000,
                    ..Default::default()
                },
            ],
        };

        let hub_b = DirectoryResponse {
            schema_version: Some("1".into()),
            generated_at: Some(2500),
            hub_name: Some("Hub B".into()),
            pubkey_hex: Some("b".repeat(64)),
            adult_filtered: false,
            mirrors: vec![
                DirectoryMirrorEntry {
                    url: "https://mirror.example.org".into(),
                    operator: "CN Fresh".into(),
                    region: "CN".into(),
                    last_verified_ms: 900,
                },
                DirectoryMirrorEntry {
                    url: "https://mirror-eu.example.org".into(),
                    operator: "EU".into(),
                    region: "EU".into(),
                    last_verified_ms: 800,
                },
            ],
            servers: vec![
                DirectoryServerEntry {
                    id: "shared-station".into(),
                    name: "Shared Station (Fresh)".into(),
                    address: "https://play.example.org/play".into(),
                    web_url: Some("https://play.example.org/play/".into()),
                    banner_url: None,
                    players: 32,
                    max_players: 0,
                    online: true,
                    last_seen_ms: 2500,
                    ..Default::default()
                },
                // Same id on a DIFFERENT address must NOT collide!
                DirectoryServerEntry {
                    id: "same-id".into(),
                    name: "Community Two".into(),
                    address: "https://two.example.org/".into(),
                    players: 20,
                    online: true,
                    last_seen_ms: 2000,
                    ..Default::default()
                },
            ],
        };

        let merged = merge_federated_directories(&[
            ("https://hub-a.example/api/v1/servers".into(), hub_a),
            ("https://hub-b.example/api/v1/servers".into(), hub_b),
        ]);

        assert_eq!(merged.generated_at, Some(2500));
        assert_eq!(merged.mirrors.len(), 2);
        assert_eq!(merged.mirrors[0].operator, "CN Fresh");
        assert_eq!(merged.servers.len(), 3);

        // Ordered by online DESC, players DESC -> Shared Station (32), Community Two (20), Community One (10)
        assert_eq!(merged.servers[0].name, "Shared Station (Fresh)");
        assert_eq!(merged.servers[0].players, 32);
        assert_eq!(merged.servers[0].last_seen_ms, 2500);
        // Backfilled optional fields from older Hub A record!
        assert_eq!(
            merged.servers[0].banner_url.as_deref(),
            Some("https://cdn.example.org/banner.png")
        );
        assert_eq!(merged.servers[0].max_players, 100);
        assert_eq!(
            merged.servers[0].web_url.as_deref(),
            Some("https://play.example.org/play/")
        );

        assert_eq!(merged.servers[1].name, "Community Two");
        assert_eq!(merged.servers[2].name, "Community One");
    }

    #[test]
    fn fetch_directory_federated_queries_in_parallel_and_tolerates_partial_hub_failure() {
        fn spawn_once_http(status_line: &'static str, body: String) -> (String, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            (format!("http://{addr}/api/v1/servers"), handle)
        }

        let hub_b_json = serde_json::json!({
            "schema_version": 1,
            "generated_at": 1500,
            "hub_name": "Hub B",
            "servers": [
                {
                    "id": "orbit",
                    "name": "Orbit Station",
                    "address": "https://station.example.org/play/",
                    "players": 22,
                    "max_players": 100,
                    "online": true,
                    "last_seen_ms": 1500
                },
                {
                    "id": "hub-b-only",
                    "name": "Hub B Station",
                    "address": "https://b.example.org/",
                    "players": 9,
                    "online": true,
                    "last_seen_ms": 1500
                }
            ]
        })
        .to_string();

        let hub_c_json = serde_json::json!({
            "schema_version": 1,
            "generated_at": 3000,
            "hub_name": "Hub C",
            "servers": [
                {
                    "id": "orbit",
                    "name": "Orbit Station",
                    "address": "https://station.example.org/play",
                    "web_url": "https://station.example.org/play/",
                    "players": 41,
                    "max_players": 100,
                    "online": true,
                    "last_seen_ms": 3000
                },
                {
                    "id": "hub-c-only",
                    "name": "Hub C Station",
                    "address": "byond://c.example.org:8382",
                    "web_url": null,
                    "players": 15,
                    "online": true,
                    "last_seen_ms": 3000
                }
            ]
        })
        .to_string();

        let (url_fail, t_fail) = spawn_once_http("503 Service Unavailable", String::new());
        let (url_b, t_b) = spawn_once_http("200 OK", hub_b_json);
        let (url_c, t_c) = spawn_once_http("200 OK", hub_c_json);

        let result = fetch_directory_federated(&[url_fail.clone(), url_b.clone(), url_c.clone()])
            .expect("federated fetch succeeds when any Hub responds");

        t_fail.join().unwrap();
        t_b.join().unwrap();
        t_c.join().unwrap();

        assert_eq!(result.responding_hubs, vec![url_b, url_c]);
        assert_eq!(result.primary_hub, result.responding_hubs[0]);
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].contains("HTTP 503"));

        // Union of 3 unique servers, with `orbit` deduplicated to fresher Hub C data (41 players)
        assert_eq!(result.directory.servers.len(), 3);
        assert_eq!(result.directory.servers[0].id, "orbit");
        assert_eq!(result.directory.servers[0].players, 41);
        assert_eq!(result.directory.servers[0].last_seen_ms, 3000);
        assert_eq!(
            result.directory.servers[0].resolved_web_url(),
            Some("https://station.example.org/play/")
        );
        assert_eq!(result.directory.servers[1].id, "hub-c-only");
        assert_eq!(result.directory.servers[1].resolved_web_url(), None);
        assert_eq!(result.directory.servers[2].id, "hub-b-only");
    }

    #[test]
    fn fetch_directory_single_transparently_handles_unlabelled_gzip_mirror_cache() {
        use flate2::{Compression, write::GzEncoder};

        let raw_json = serde_json::json!({
            "schema_version": 1,
            "servers": [{
                "id": "gzip-mirror-test",
                "name": "Orbit Station",
                "address": "https://station.example.org/play/",
                "web_url": "https://station.example.org/play/",
                "online": true
            }]
        })
        .to_string();
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw_json.as_bytes()).unwrap();
        let gz_bytes = enc.finish().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    gz_bytes.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&gz_bytes);
            }
        });

        let url = format!("http://{addr}/api/v1/servers");
        let agent = build_directory_agent(&url, DIRECTORY_MIRROR_TIMEOUT);
        let parsed = fetch_directory_single(&agent, &url)
            .expect("should transparently decode raw gzipped mirror payload");
        handle.join().unwrap();
        assert_eq!(parsed.servers.len(), 1);
        assert_eq!(parsed.servers[0].id, "gzip-mirror-test");
        assert_eq!(
            parsed.servers[0].resolved_web_url(),
            Some("https://station.example.org/play/")
        );
    }

    #[test]
    fn directory_entry_banner_urls_deserialize_dedup_and_merge() {
        let parsed: DirectoryServerEntry = serde_json::from_value(serde_json::json!({
            "id": "multi-cover",
            "name": "Multi Cover Station",
            "address": "https://multi.example.org/play/",
            "banner_url": "https://cdn.example.org/a.webp",
            "banner_urls": [
                "https://cdn.example.org/a.webp",
                "https://cdn.example.org/b.webp",
                "https://cdn.example.org/c.webp"
            ],
            "online": true
        }))
        .unwrap();
        assert_eq!(
            parsed.resolved_banner_urls(),
            vec![
                "https://cdn.example.org/a.webp",
                "https://cdn.example.org/b.webp",
                "https://cdn.example.org/c.webp",
            ]
        );

        let older = DirectoryResponse {
            servers: vec![DirectoryServerEntry {
                id: "multi-cover".into(),
                name: "Multi Cover Station".into(),
                address: "https://multi.example.org/play/".into(),
                banner_url: Some("https://cdn.example.org/a.webp".into()),
                banner_urls: vec![
                    "https://cdn.example.org/a.webp".into(),
                    "https://cdn.example.org/b.webp".into(),
                ],
                players: 10,
                online: true,
                last_seen_ms: 1000,
                ..Default::default()
            }],
            ..Default::default()
        };
        let newer_without_list = DirectoryResponse {
            servers: vec![DirectoryServerEntry {
                id: "multi-cover".into(),
                name: "Multi Cover Station".into(),
                address: "https://multi.example.org/play/".into(),
                banner_url: Some("https://cdn.example.org/a.webp".into()),
                players: 22,
                online: true,
                last_seen_ms: 2000,
                ..Default::default()
            }],
            ..Default::default()
        };
        let merged = merge_federated_directories(&[
            ("https://hub-a.example/api/v1/servers".into(), older),
            ("https://hub-b.example/api/v1/servers".into(), newer_without_list),
        ]);
        assert_eq!(merged.servers[0].players, 22);
        assert_eq!(
            merged.servers[0].resolved_banner_urls(),
            vec![
                "https://cdn.example.org/a.webp",
                "https://cdn.example.org/b.webp",
            ]
        );
    }

    #[test]
    fn parses_byond_hub_json_and_maps_direct_worlds_to_byond_hub_entries() {
        let json = serde_json::json!({
            "schema_version": 1,
            "source": "byond_hub",
            "hub_path": "Exadv1/SpaceStation13",
            "servers": [
                {
                    "id": "byond:12345",
                    "name": "TG Station Manuel",
                    "address": "byond://BYOND.world.12345",
                    "connect_url": "byond://BYOND.world.12345",
                    "web_url": null,
                    "description": "MRP · Boxstation",
                    "status_text": "MRP · Boxstation",
                    "players": 68,
                    "guests": 4,
                    "auth_mode": "byond",
                    "pubkey_auth": false,
                    "online": true,
                    "source": "byond_hub",
                    "hub_path": "Exadv1/SpaceStation13",
                    "world_id": "12345"
                }
            ]
        })
        .to_string();
        let parsed = parse_byond_hub_json(&json).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "TG Station Manuel");
        assert_eq!(parsed[0].address, "byond://BYOND.world.12345");
        assert_eq!(parsed[0].source.as_deref(), Some("byond_hub"));
        assert_eq!(parsed[0].auth_mode, "byond");
        assert!(parsed[0].web_url.is_none());
        assert_eq!(parsed[0].players, 68);
        assert_eq!(parsed[0].world_id.as_deref(), Some("12345"));

        let direct = byond_worlds_to_directory_entries(vec![
            dmrun_protocol::byond_directory::ByondHubWorld {
                world_id: "99999".to_string(),
                hub_path: "Exadv1/SpaceStation13".to_string(),
                title: "Direct Fallback Station".to_string(),
                status_html: "<b>Direct Fallback Station</b>".to_string(),
                status_text: "Direct Fallback Station · Running".to_string(),
                byond_url: "byond://198.51.100.10:7777".to_string(),
                players: 20,
                guests: 2,
                total_players: 22,
            },
        ]);
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].source.as_deref(), Some("byond_hub"));
        assert_eq!(direct[0].auth_mode, "byond");
        assert!(direct[0].web_url.is_none());
        assert_eq!(direct[0].players, 22);
        assert_eq!(direct[0].address, "byond://198.51.100.10:7777");
    }

    #[test]
    fn detects_adult_directory_entries_without_false_positives_and_honors_filtered_header() {
        let safe_tg13 = DirectoryServerEntry {
            name: "[CN][MRP] TianGuan13-SPLURT".into(),
            tagline: Some("天关13 · SPLURT".into()),
            tags: vec!["CN".into(), "MRP".into(), "SPLURT".into()],
            ..Default::default()
        };
        assert!(!is_adult_directory_entry(&safe_tg13));

        let safe_goon = DirectoryServerEntry {
            name: "Goonstation 4 Roleplay: Sylvester".into(),
            description: Some("Classic SS13 experience since 2018+".into()),
            ..Default::default()
        };
        assert!(!is_adult_directory_entry(&safe_goon));

        for (name, desc) in [
            ("Ratwood Keep 2.0", "Completely rebased! 18+ medieval RP"),
            ("Iskhod Outpost", "(Discord)18+ M/HRP"),
            ("SoL M/ERP +18(WL)", "Main server"),
            ("Nightclub", "成人向 18禁空间站"),
        ] {
            let entry = DirectoryServerEntry {
                name: name.into(),
                description: Some(desc.into()),
                ..Default::default()
            };
            assert!(is_adult_directory_entry(&entry), "expected adult: {name} | {desc}");
        }

        // Loopback HTTP server returning X-DMRun-Adult-Filtered: 1 propagates adult_filtered=true.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("/api/v1/byond-hub") {
                    r#"{"schema_version":1,"adult_filtered":true,"servers":[{"id":"byond:1","name":"Goonstation","address":"byond://BYOND.world.1","players":10}]}"#
                } else {
                    r#"{"schema_version":1,"adult_filtered":true,"servers":[{"id":"cn-1","name":"TianGuan13","address":"https://play.dmrun.org","players":21}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-DMRun-Adult-Filtered: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let mirror_url = format!("http://{addr}/api/v1/servers");
        let (_, dir) = fetch_directory_with_fallback(&[mirror_url.clone()]).unwrap();
        assert!(dir.adult_filtered);
        assert_eq!(dir.servers.len(), 1);

        let byond = fetch_byond_hub_directory_with_policy(&[mirror_url], false).unwrap();
        assert!(byond.adult_filtered);
        assert_eq!(byond.servers.len(), 1);
        server_handle.join().unwrap();
    }

    #[test]
    fn fetches_remote_launcher_presets_over_loopback_and_rejects_non_https_remote() {
        assert!(fetch_remote_launcher_presets("http://evil.example.org/launcher-presets.json").is_err());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = r#"{"schema_version":1,"preset_id":"mirror-v2","preset_version":2,"directory_mirrors":["https://mirror.example.org/api/v1/servers"],"hide_adult_servers":true,"lock_directory_mirror":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let url = format!("http://{addr}/launcher-presets.json");
        let presets = fetch_remote_launcher_presets(&url).unwrap();
        assert_eq!(presets.preset_id, "mirror-v2");
        assert_eq!(presets.preset_version, 2);
        assert!(presets.hide_adult_servers);
        assert!(presets.lock_directory_mirror);
        assert_eq!(presets.presets_url.as_deref(), Some(url.as_str()));
        server_handle.join().unwrap();
    }
}
