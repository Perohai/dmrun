//! Build-time configurable, DreamSeeker-consistent BYOND ad splash gate.
//!
//! Configuration is compiled in via `build.rs` from `DMRUN_BYOND_AD_*`
//! environment variables (never hardcoded), while unit tests can also supply
//! custom policies via [`AdPolicy::custom`].
//!
//! When active for a non-member connecting to a public routable BYOND server,
//! [`ReadyGate`] holds back `C>S 0x00b7 (READY)` until BOTH resource preload is
//! complete AND the configured splash countdown has elapsed (or the safety
//! timeout expires), while resource downloads and `0x008f` idle probes continue
//! normally in parallel.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

mod compiled {
    include!(concat!(env!("OUT_DIR"), "/ad_policy_config.rs"));
}

/// Compile-time or test-supplied BYOND ad splash policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdPolicy {
    pub enabled: bool,
    pub ad_seconds: u64,
    pub skip_seconds: u64,
    pub cooldown_seconds: u64,
    pub timeout_seconds: u64,
    pub ad_url: String,
}

impl AdPolicy {
    /// Return the policy compiled in from `DMRUN_BYOND_AD_*` build env vars.
    pub fn compiled() -> Self {
        Self {
            enabled: compiled::COMPILED_AD_ENABLED,
            ad_seconds: compiled::COMPILED_AD_SECONDS,
            skip_seconds: compiled::COMPILED_AD_SKIP_SECONDS,
            cooldown_seconds: compiled::COMPILED_AD_COOLDOWN_SECONDS,
            timeout_seconds: compiled::COMPILED_AD_TIMEOUT_SECONDS,
            ad_url: compiled::COMPILED_AD_URL.to_owned(),
        }
    }

    /// Construct an explicit custom policy (for tests or specialized embedders).
    pub fn custom(
        enabled: bool,
        ad_seconds: u64,
        skip_seconds: u64,
        cooldown_seconds: u64,
        timeout_seconds: u64,
        ad_url: impl Into<String>,
    ) -> Self {
        Self {
            enabled,
            ad_seconds,
            skip_seconds,
            cooldown_seconds,
            timeout_seconds,
            ad_url: ad_url.into(),
        }
    }
}

impl Default for AdPolicy {
    fn default() -> Self {
        Self::compiled()
    }
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            !v4.is_loopback()
                && !v4.is_private()
                && !v4.is_link_local()
                && !v4.is_unspecified()
                && !v4.is_multicast()
                && !v4.is_broadcast()
                && !matches!(
                    v4.octets(),
                    [0, ..] | [100, 64..=127, ..] | [192, 0, 0, _] | [240..=255, ..]
                )
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !is_ula
                && !is_link_local
                && (seg0 & 0xe000) == 0x2000
        }
    }
}

/// Determine whether a BYOND target is a public routable server subject to
/// DreamSeeker's ad gate.
///
/// Exempts `localhost`, `*.local`, `*.localhost`, loopback (`127.0.0.0/8`, `::1`),
/// RFC1918 private (`10/8`, `172.16/12`, `192.168/16`), IPv6 ULA (`fc00::/7`),
/// link-local (`169.254/16`, `fe80::/10`), and unspecified (`0.0.0.0`, `::`).
///
/// Callers should resolve `BYOND.world.<id>` and DNS first and pass the actual
/// connected `SocketAddr.ip()` as `resolved_ip` so domains resolving to public
/// IPs are classified as public while domains resolving to private/loopback IPs
/// remain exempt.
pub fn is_public_byond_target(host: &str, resolved_ip: Option<IpAddr>) -> bool {
    let mut clean = host.trim();
    if clean.len() >= 8 && clean[..8].eq_ignore_ascii_case("byond://") {
        clean = &clean[8..];
    }
    clean = clean.split(['/', '?']).next().unwrap_or("").trim();
    // Strip optional :port on non-IPv6 or bracketed IPv6 inputs.
    if let Some(rest) = clean.strip_prefix('[') {
        if let Some((ip_part, _)) = rest.split_once(']') {
            clean = ip_part;
        }
    } else if clean.matches(':').count() == 1 {
        if let Some((h, _)) = clean.rsplit_once(':') {
            clean = h;
        }
    }
    let clean = clean.trim_end_matches('.');
    let lower = clean.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".local") || lower.ends_with(".localhost") {
        return false;
    }
    if let Some(ip) = resolved_ip {
        return is_public_ip(ip);
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return is_public_ip(ip);
    }
    false
}

/// Build BYOND's gamesplash URL with current Unix timestamp.
pub fn build_splash_url(base_url: &str, target_url: &str, skip_mode: bool) -> String {
    let unix_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    build_splash_url_at(base_url, target_url, skip_mode, unix_ts)
}

/// Deterministic splash URL builder:
/// `<ad_url>?time=<unix_ts>&url=<url_encode(target_url)>[&skip]`
pub fn build_splash_url_at(
    base_url: &str,
    target_url: &str,
    skip_mode: bool,
    unix_ts: u64,
) -> String {
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let encoded_target = dmrun_core::encoding::url_encode(target_url);
    let mut url = format!("{base_url}{sep}time={unix_ts}&url={encoded_target}");
    if skip_mode {
        url.push_str("&skip");
    }
    url
}

/// Decision computed for a single bridge session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdDecision {
    Skip {
        reason: &'static str,
    },
    ShowAd {
        duration_secs: u64,
        timeout_secs: u64,
        skip_mode: bool,
        ad_url: String,
    },
}

/// Evaluate [`AdDecision`] from policy, network visibility, membership, and cooldown state.
pub fn evaluate_ad_decision(
    policy: &AdPolicy,
    is_public_target: bool,
    is_byond_member: bool,
    in_cooldown: bool,
    target_url: &str,
) -> AdDecision {
    let unix_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    evaluate_ad_decision_at(
        policy,
        is_public_target,
        is_byond_member,
        in_cooldown,
        target_url,
        unix_ts,
    )
}

pub fn evaluate_ad_decision_at(
    policy: &AdPolicy,
    is_public_target: bool,
    is_byond_member: bool,
    in_cooldown: bool,
    target_url: &str,
    unix_ts: u64,
) -> AdDecision {
    if !policy.enabled {
        AdDecision::Skip {
            reason: "disabled_at_build",
        }
    } else if !is_public_target {
        AdDecision::Skip {
            reason: "local_or_private_network",
        }
    } else if is_byond_member {
        AdDecision::Skip {
            reason: "byond_member",
        }
    } else if in_cooldown && policy.skip_seconds > 0 {
        AdDecision::ShowAd {
            duration_secs: policy.skip_seconds,
            timeout_secs: policy.timeout_seconds.max(policy.skip_seconds),
            skip_mode: true,
            ad_url: build_splash_url_at(&policy.ad_url, target_url, true, unix_ts),
        }
    } else if policy.ad_seconds == 0 {
        AdDecision::Skip {
            reason: "zero_duration",
        }
    } else {
        AdDecision::ShowAd {
            duration_secs: policy.ad_seconds,
            timeout_secs: policy.timeout_seconds.max(policy.ad_seconds),
            skip_mode: false,
            ad_url: build_splash_url_at(&policy.ad_url, target_url, false, unix_ts),
        }
    }
}

/// Tracks the last completed full BYOND ad timestamp so reconnections within
/// `cooldown_seconds` (default 180s) receive the short skip countdown (`skip_seconds`).
pub struct AdCooldownTracker {
    last_completed_unix: AtomicU64,
    persist_path: Option<PathBuf>,
}

impl AdCooldownTracker {
    pub fn in_memory() -> Arc<Self> {
        Arc::new(Self {
            last_completed_unix: AtomicU64::new(0),
            persist_path: None,
        })
    }

    pub fn with_file(path: PathBuf) -> Arc<Self> {
        let initial = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        Arc::new(Self {
            last_completed_unix: AtomicU64::new(initial),
            persist_path: Some(path),
        })
    }

    pub fn is_in_cooldown(&self, cooldown_seconds: u64) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.is_in_cooldown_at(now, cooldown_seconds)
    }

    pub fn is_in_cooldown_at(&self, now_unix: u64, cooldown_seconds: u64) -> bool {
        if cooldown_seconds == 0 {
            return false;
        }
        let last = self.last_completed_unix.load(Ordering::Acquire);
        last > 0 && now_unix >= last && (now_unix - last) < cooldown_seconds
    }

    pub fn record_full_ad_completed(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.record_full_ad_completed_at(now);
    }

    pub fn record_full_ad_completed_at(&self, now_unix: u64) {
        self.last_completed_unix.store(now_unix, Ordering::Release);
        if let Some(path) = &self.persist_path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, now_unix.to_string());
        }
    }
}

/// Protocol-enforced gate holding `C>S 0x00b7 (READY)` until BOTH resource
/// preload finishes AND the required BYOND ad countdown elapses.
pub struct ReadyGate {
    decision: AdDecision,
    started_at: Option<Instant>,
    resources_done: bool,
    client_ad_done: bool,
    released: bool,
    member_checked: bool,
    is_member: bool,
    cooldown: Option<Arc<AdCooldownTracker>>,
    ad_active: Option<Arc<AtomicBool>>,
}

impl ReadyGate {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        policy: AdPolicy,
        is_public_target: bool,
        is_byond_member: bool,
        member_checked: bool,
        target_url: String,
        cooldown: Option<Arc<AdCooldownTracker>>,
        ad_active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let in_cooldown = cooldown
            .as_ref()
            .is_some_and(|tracker| tracker.is_in_cooldown(policy.cooldown_seconds));
        let decision = evaluate_ad_decision(
            &policy,
            is_public_target,
            is_byond_member,
            in_cooldown,
            &target_url,
        );
        Self {
            decision,
            started_at: None,
            resources_done: false,
            client_ad_done: false,
            released: false,
            member_checked,
            is_member: is_byond_member,
            cooldown,
            ad_active,
        }
    }

    /// Construct a pre-skipped gate for an in-session BYOND reconnect or round
    /// reboot on the same server (matching official DreamSeeker behavior where
    /// reconnecting inside an already-open session does not replay the ad).
    pub fn for_same_session_reconnect(ad_active: Option<Arc<AtomicBool>>) -> Self {
        if let Some(flag) = &ad_active {
            flag.store(false, Ordering::Release);
        }
        Self {
            decision: AdDecision::Skip {
                reason: "same_session_reconnect",
            },
            started_at: None,
            resources_done: false,
            client_ad_done: false,
            released: false,
            member_checked: false,
            is_member: false,
            cooldown: None,
            ad_active,
        }
    }

    pub fn decision(&self) -> &AdDecision {
        &self.decision
    }

    pub fn requires_ad(&self) -> bool {
        matches!(self.decision, AdDecision::ShowAd { .. })
    }

    pub fn is_released(&self) -> bool {
        self.released
    }

    pub fn resources_done(&self) -> bool {
        self.resources_done
    }

    /// Start the splash countdown (once) and return the initial `byond_ad` `"show"` WS event.
    pub fn activate(&mut self, now: Instant) -> Option<Value> {
        let AdDecision::ShowAd {
            duration_secs,
            timeout_secs,
            skip_mode,
            ref ad_url,
        } = self.decision
        else {
            return None;
        };
        if self.started_at.is_some() || self.released {
            return None;
        }
        self.started_at = Some(now);
        if let Some(flag) = &self.ad_active {
            flag.store(true, Ordering::Release);
        }
        Some(json!({
            "t": "byond_ad",
            "type": "byond_ad",
            "action": "show",
            "url": ad_url,
            "duration_secs": duration_secs,
            "remaining_secs": duration_secs,
            "skip_mode": skip_mode,
            "timeout_secs": timeout_secs,
            "reason": "non_member_public",
            "member_checked": self.member_checked,
            "is_member": self.is_member,
        }))
    }

    /// Mark pre-READY resource preload complete.
    pub fn mark_resources_done(&mut self) {
        self.resources_done = true;
    }

    /// Record a client-sent `{"type":"byond_ad_done"}` signal.
    ///
    /// Does NOT bypass the Rust-side minimum countdown (`duration_secs`); the
    /// gate will still wait until `elapsed >= duration_secs`.
    pub fn on_client_ad_done(&mut self) {
        self.client_ad_done = true;
    }

    /// Remaining seconds of the ad countdown.
    pub fn remaining_secs(&self, now: Instant) -> u64 {
        let AdDecision::ShowAd { duration_secs, .. } = self.decision else {
            return 0;
        };
        let Some(start) = self.started_at else {
            return duration_secs;
        };
        let elapsed = now.saturating_duration_since(start).as_secs();
        duration_secs.saturating_sub(elapsed)
    }

    /// Build a periodic `byond_ad` `"progress"` event while the gate is active.
    pub fn progress_event(&self, now: Instant, loaded: usize, total: usize) -> Option<Value> {
        if !self.requires_ad() || self.released || self.started_at.is_none() {
            return None;
        }
        Some(json!({
            "t": "byond_ad",
            "type": "byond_ad",
            "action": "progress",
            "remaining_secs": self.remaining_secs(now),
            "resources_done": self.resources_done,
            "loaded": loaded,
            "total": total,
        }))
    }

    /// Whether the gate is now permitted to release `C>S 0x00b7 (READY)`.
    pub fn can_release(&self, now: Instant) -> bool {
        if self.released || !self.resources_done {
            return false;
        }
        match self.decision {
            AdDecision::Skip { .. } => true,
            AdDecision::ShowAd {
                duration_secs,
                timeout_secs,
                ..
            } => {
                let Some(start) = self.started_at else {
                    return false;
                };
                let elapsed = now.saturating_duration_since(start);
                if elapsed >= Duration::from_secs(timeout_secs) {
                    return true;
                }
                if elapsed >= Duration::from_secs(duration_secs) {
                    // Release immediately at duration_secs once the client signals done,
                    // or wait until timeout_secs if the client page hasn't acknowledged yet
                    // — wait: if duration_secs == 0, already skipped.
                    return self.client_ad_done || timeout_secs <= duration_secs;
                }
                false
            }
        }
    }

    /// Attempt to release the gate. When it transitions from held -> released,
    /// returns `Some(optional_hide_event)` and clears `ad_active` (recording
    /// cooldown for full ads).
    pub fn try_release(&mut self, now: Instant) -> Option<Option<Value>> {
        if !self.can_release(now) {
            return None;
        }
        self.released = true;
        if let Some(flag) = &self.ad_active {
            flag.store(false, Ordering::Release);
        }
        match self.decision {
            AdDecision::Skip { .. } => Some(None),
            AdDecision::ShowAd { skip_mode, .. } => {
                if !skip_mode {
                    if let Some(tracker) = &self.cooldown {
                        tracker.record_full_ad_completed();
                    }
                }
                Some(Some(json!({
                    "t": "byond_ad",
                    "type": "byond_ad",
                    "action": "hide",
                })))
            }
        }
    }
}

impl Drop for ReadyGate {
    fn drop(&mut self) {
        if let Some(flag) = &self.ad_active {
            flag.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn compiled_policy_reflects_build_time_configuration() {
        let policy = AdPolicy::compiled();
        let expected_enabled = match option_env!("DMRUN_BYOND_AD_ENABLED") {
            Some(v) => matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            None => true,
        };
        let expected_seconds = option_env!("DMRUN_BYOND_AD_SECONDS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(15);
        let expected_skip = option_env!("DMRUN_BYOND_AD_SKIP_SECONDS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(2);
        let expected_cooldown = option_env!("DMRUN_BYOND_AD_COOLDOWN_SECONDS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(180);
        let expected_timeout = option_env!("DMRUN_BYOND_AD_TIMEOUT_SECONDS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(20);
        let expected_url = option_env!("DMRUN_BYOND_AD_URL")
            .map(|v| v.trim())
            .unwrap_or("https://www.byond.com/rsc/gamesplash.html");
        assert_eq!(policy.enabled, expected_enabled);
        assert_eq!(policy.ad_seconds, expected_seconds);
        assert_eq!(policy.skip_seconds, expected_skip);
        assert_eq!(policy.cooldown_seconds, expected_cooldown);
        assert_eq!(policy.timeout_seconds, expected_timeout);
        assert_eq!(policy.ad_url, expected_url);
    }

    #[test]
    fn public_byond_target_exempts_local_private_ula_link_local_and_accepts_public_ips() {
        let pub_v4 = IpAddr::V4(Ipv4Addr::new(51, 222, 10, 10));
        let pub_v6 = IpAddr::V6("2606:4700:4700::1111".parse::<Ipv6Addr>().unwrap());

        assert!(is_public_byond_target("play.tgstation13.org", Some(pub_v4)));
        assert!(is_public_byond_target("BYOND.world.12345", Some(pub_v4)));
        assert!(is_public_byond_target("51.222.10.10", None));
        assert!(is_public_byond_target("51.222.10.10:7777", None));
        assert!(is_public_byond_target("play.example.org", Some(pub_v6)));
        assert!(is_public_byond_target("[2606:4700:4700::1111]:7777", None));

        // Localhost and *.local exempt even if a weird IP is passed.
        assert!(!is_public_byond_target("localhost", Some(pub_v4)));
        assert!(!is_public_byond_target("LOCALHOST:7777", Some(pub_v4)));
        assert!(!is_public_byond_target("devbox.local", Some(pub_v4)));
        assert!(!is_public_byond_target("app.localhost", Some(pub_v4)));

        // Private, loopback, link-local, ULA, and unspecified IPs are always exempt.
        for ip_str in [
            "127.0.0.1",
            "127.255.255.254",
            "::1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.42",
            "169.254.1.1",
            "0.0.0.0",
            "::",
            "fc00::1",
            "fd12:3456:789a::1",
            "fe80::1",
            "::ffff:192.168.1.5",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = ip_str.parse().unwrap();
            assert!(
                !is_public_byond_target("play.example.org", Some(ip)),
                "expected {ip_str} to be exempt"
            );
            assert!(
                !is_public_byond_target(ip_str, None),
                "expected literal {ip_str} to be exempt"
            );
        }

        // Unresolved hostname without resolved IP returns false (only public routable IPs).
        assert!(!is_public_byond_target("play.example.org", None));
    }

    #[test]
    fn ad_decision_and_splash_url_follow_dreamseeker_rules() {
        let policy = AdPolicy::custom(
            true,
            15,
            2,
            180,
            20,
            "https://www.byond.com/rsc/gamesplash.html",
        );

        let disabled = AdPolicy::custom(false, 15, 2, 180, 20, "https://www.byond.com/rsc/gamesplash.html");
        assert_eq!(
            evaluate_ad_decision_at(&disabled, true, false, false, "byond://1.2.3.4:7777", 1000),
            AdDecision::Skip { reason: "disabled_at_build" }
        );

        assert_eq!(
            evaluate_ad_decision_at(&policy, false, false, false, "byond://127.0.0.1:7777", 1000),
            AdDecision::Skip { reason: "local_or_private_network" }
        );

        assert_eq!(
            evaluate_ad_decision_at(&policy, true, true, false, "byond://1.2.3.4:7777", 1000),
            AdDecision::Skip { reason: "byond_member" }
        );

        assert_eq!(
            evaluate_ad_decision_at(&policy, true, false, false, "byond://BYOND.world.12345", 1700000000),
            AdDecision::ShowAd {
                duration_secs: 15,
                timeout_secs: 20,
                skip_mode: false,
                ad_url: "https://www.byond.com/rsc/gamesplash.html?time=1700000000&url=byond%3a%2f%2fBYOND.world.12345".to_owned(),
            }
        );

        assert_eq!(
            evaluate_ad_decision_at(&policy, true, false, true, "byond://BYOND.world.12345", 1700000050),
            AdDecision::ShowAd {
                duration_secs: 2,
                timeout_secs: 20,
                skip_mode: true,
                ad_url: "https://www.byond.com/rsc/gamesplash.html?time=1700000050&url=byond%3a%2f%2fBYOND.world.12345&skip".to_owned(),
            }
        );
    }

    #[test]
    fn ready_gate_enforces_countdown_blocks_early_bypass_and_honors_safety_timeout() {
        let policy = AdPolicy::custom(
            true,
            15,
            2,
            180,
            20,
            "https://www.byond.com/rsc/gamesplash.html",
        );
        let ad_active = Arc::new(AtomicBool::new(false));
        let cooldown = AdCooldownTracker::in_memory();
        let mut gate = ReadyGate::new(
            policy.clone(),
            true,
            false,
            true,
            "byond://51.222.10.10:7777".into(),
            Some(Arc::clone(&cooldown)),
            Some(Arc::clone(&ad_active)),
        );

        let t0 = Instant::now();
        let show = gate.activate(t0).expect("show event");
        assert_eq!(show["type"], "byond_ad");
        assert_eq!(show["action"], "show");
        assert_eq!(show["duration_secs"], 15);
        assert_eq!(show["timeout_secs"], 20);
        assert_eq!(show["skip_mode"], false);
        assert_eq!(show["reason"], "non_member_public");
        assert_eq!(show["member_checked"], true);
        assert_eq!(show["is_member"], false);
        assert!(ad_active.load(Ordering::Acquire));

        // Resources finish early, and a buggy/malicious client sends byond_ad_done at t+2s:
        // ReadyGate MUST NOT release before 15s!
        gate.mark_resources_done();
        gate.on_client_ad_done();
        assert!(!gate.can_release(t0 + Duration::from_secs(2)));
        assert!(!gate.can_release(t0 + Duration::from_secs(14)));
        assert!(gate.try_release(t0 + Duration::from_secs(14)).is_none());
        assert!(ad_active.load(Ordering::Acquire));

        // At t+15s with client_ad_done + resources_done, gate releases, emits hide,
        // clears ad_active, and records full-ad cooldown!
        let hide = gate
            .try_release(t0 + Duration::from_secs(15))
            .expect("should release at 15s")
            .expect("should emit hide");
        assert_eq!(hide["type"], "byond_ad");
        assert_eq!(hide["action"], "hide");
        assert!(!ad_active.load(Ordering::Acquire));
        assert!(cooldown.is_in_cooldown(180));

        // Subsequent reconnect within 180s gets skip_mode (2s countdown) and releases
        // at timeout_secs even if client NEVER sends byond_ad_done!
        let mut gate2 = ReadyGate::new(
            policy,
            true,
            false,
            true,
            "byond://51.222.10.10:7777".into(),
            Some(Arc::clone(&cooldown)),
            Some(Arc::clone(&ad_active)),
        );
        let show2 = gate2.activate(t0).expect("skip show event");
        assert_eq!(show2["skip_mode"], true);
        assert_eq!(show2["duration_secs"], 2);
        assert!(show2["url"].as_str().unwrap().ends_with("&skip"));
        gate2.mark_resources_done();
        assert!(!gate2.can_release(t0 + Duration::from_secs(19)));
        assert!(gate2.can_release(t0 + Duration::from_secs(20)));
        assert!(gate2.try_release(t0 + Duration::from_secs(20)).is_some());
        assert!(!ad_active.load(Ordering::Acquire));
    }

    #[test]
    fn cooldown_tracker_persists_timestamp_to_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ad-cooldown.txt");
        let t1 = AdCooldownTracker::with_file(file.clone());
        assert!(!t1.is_in_cooldown_at(1000, 180));
        t1.record_full_ad_completed_at(1000);
        assert!(t1.is_in_cooldown_at(1100, 180));
        assert!(!t1.is_in_cooldown_at(1180, 180));

        let t2 = AdCooldownTracker::with_file(file);
        assert!(t2.is_in_cooldown_at(1179, 180));
        assert!(!t2.is_in_cooldown_at(1180, 180));
    }

    #[test]
    fn same_session_reconnect_gate_skips_ad_and_releases_on_resources() {
        let ad_active = Arc::new(AtomicBool::new(true));
        let mut gate = ReadyGate::for_same_session_reconnect(Some(Arc::clone(&ad_active)));
        assert!(!gate.requires_ad());
        assert!(!ad_active.load(Ordering::Acquire));
        assert_eq!(
            gate.decision(),
            &AdDecision::Skip {
                reason: "same_session_reconnect"
            }
        );
        let t0 = Instant::now();
        assert!(gate.activate(t0).is_none());
        assert!(gate.try_release(t0).is_none());
        gate.mark_resources_done();
        assert_eq!(gate.try_release(t0), Some(None));
        assert!(gate.is_released());
    }
}
