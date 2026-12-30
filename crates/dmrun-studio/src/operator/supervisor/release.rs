//! Per-child deployment state. Polls collect evidence only. The old world
//! exits of its own accord after fencing its listeners and flushing changes.
//! The replacement is held closed until two matching samples show progress.
use super::*;
use crate::operator::{git, store::InstanceRecord};
use dmrun_core::deployment::{Operation, Request, REQUEST_LIFETIME_MS};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

const STARTUP_LIMIT: Duration = Duration::from_secs(180);
const REQUEST_LIMIT: Duration = Duration::from_millis(REQUEST_LIFETIME_MS);
const MAX_OPEN_ATTEMPTS: usize = 3;
const UNMANAGED_WAIT_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub(crate) struct Binary {
    pub(super) path: PathBuf,
    pub(crate) sha256: String,
}

impl Binary {
    pub(super) fn pin(path: &Path) -> anyhow::Result<Self> {
        let path = path.canonicalize().context("resolve managed executable")?;
        anyhow::ensure!(path.is_file(), "managed executable is not a file");
        let mut input = std::fs::File::open(&path)?;
        let mut buf = vec![0; 128 * 1024];
        let mut hash = Sha256::new();
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 { break; }
            hash.update(&buf[..n]);
        }
        Ok(Self { path, sha256: format!("{:x}", hash.finalize()) })
    }

    pub(super) fn verify(&self) -> anyhow::Result<()> {
        let actual = Self::pin(&self.path)?;
        anyhow::ensure!(actual.path == self.path && actual.sha256 == self.sha256,
            "pinned executable changed");
        Ok(())
    }

    fn check_protocol(&self) -> anyhow::Result<()> {
        let mut cmd = Command::new(&self.path);
        cmd.arg("deployment-protocol");
        // Older Windows servers launch an untracked child at world.Reboot().
        // Their ordinary deployment-protocol response cannot authorize a switch.
        let expected = if cfg!(windows) {
            cmd.arg("--studio-reboot");
            dmrun_core::deployment::REBOOT_PROTOCOL
        } else { PROTOCOL };
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        let (mut probe, job) = crate::job::spawn(&mut cmd)?;
        #[cfg(not(windows))]
        let mut probe = cmd.spawn()?;
        let start = Instant::now();
        loop {
            if let Some(status) = probe.try_wait()? {
                // Close inherited stdout writers before reading to EOF.
                #[cfg(windows)]
                drop(job);
                let mut output = String::new();
                probe.stdout.take().unwrap().take(128).read_to_string(&mut output)?;
                anyhow::ensure!(status.success() && output.trim() == expected,
                    "candidate does not support held startup");
                return Ok(());
            }
            if start.elapsed() > Duration::from_secs(3) {
                let _ = probe.kill();
                let _ = probe.wait();
                bail!("candidate protocol probe timed out");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Plan {
    pub(super) id: u64,
    pub(super) binary: Binary,
    pub(super) checkout: Option<(String, String)>,
    pub(super) live: PathBuf,
    pub(super) layout: git::Layout,
    pub(super) sent: Option<Instant>,
    /// True once `Operation::RoundEndDrain` has been sent to the running world so it
    /// cleanly hands off (`DRAINED`) on its next natural `world.Reboot()` while players are online.
    pub(super) round_end_armed: bool,
}

impl Plan {
    pub(super) fn is_engine_only(&self) -> bool {
        self.checkout.is_none()
    }

    /// True when the plan is only waiting for idle / natural round end and has
    /// not yet dispatched an immediate drain, so Studio can safely hand it off
    /// across a zero-downtime Studio self-replacement.
    pub(super) fn can_handoff_while_waiting(&self) -> bool {
        self.sent.is_none()
    }
}

fn write_control(child: &ManagedChild, message: Request) -> anyhow::Result<()> {
    {
        let mut guard = child.child.lock().unwrap();
        if let Some(stdin) = guard.as_mut().and_then(|c| c.stdin.as_mut()) {
            return stdin
                .write_all(message.encode().as_bytes())
                .context("write private deployment command");
        }
    }
    #[cfg(unix)]
    {
        handoff::send_socket_request(child, message)
    }
    #[cfg(not(unix))]
    {
        bail!("child has exited")
    }
}

fn blocker(prev: Option<&LiveTelemetry>, current: Option<&LiveTelemetry>) -> Option<&'static str> {
    let Some(t) = current else { return Some("probe_missing") };
    if t.players > 0 { return Some("players") }
    if t.save_warnings.is_some_and(|n| n > 0) { return Some("volatile_saves") }
    if t.admission_idle == Some(false) { return Some("handshake") }
    if t.epoch.is_none_or(|v| v == 0) || t.serial.is_none() || t.admission_idle != Some(true)
        || t.save_warnings != Some(0) { return Some("incomplete_probe") }
    let Some(prev) = prev else { return Some("confirming") };
    if !confirmed_idle(prev, t) || prev.epoch != t.epoch || prev.serial != t.serial
        || prev.admission_idle != Some(true) || prev.save_warnings != Some(0)
    {
        return Some("confirming");
    }
    None
}

impl Supervisor {
    /// Also cover a legacy process running without the new lease. A listener
    /// is evidence of possible use, never authority to signal its owner.
    pub(super) fn check_unmanaged(&self, config: &InstanceConfig) -> anyhow::Result<()> {
        self.store.reserve_world(config, None)?;
        let address = instance_http_base(config);
        let endpoint = address.trim_start_matches("http://");
        std::net::TcpListener::bind(endpoint)
            .with_context(|| format!("instance port {endpoint} unavailable, check for an existing world"))?;
        Ok(())
    }

    /// Retry `check_unmanaged` across brief kernel socket / `.world.lock` teardown
    /// immediately following a cooperative drain or `stop_locked()`, while still
    /// failing deterministically if an unmanaged world genuinely remains active.
    pub(super) fn wait_unmanaged(&self, config: &InstanceConfig, grace: Duration) -> anyhow::Result<()> {
        let deadline = Instant::now() + grace;
        loop {
            match self.check_unmanaged(config) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if self.shutdown.load(Ordering::Relaxed) || Instant::now() >= deadline {
                        return Err(err);
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    fn resolve_rollback_binary(
        &self,
        id: &str,
        old: Option<&Binary>,
        plan: &Plan,
    ) -> anyhow::Result<Option<Binary>> {
        let Some(old) = old else {
            return Ok(None);
        };
        match old.verify() {
            Ok(()) => Ok(Some(old.clone())),
            Err(old_err) if plan.is_engine_only() => {
                if let Some(lkg) = self.lkg_binary() {
                    if !lkg.sha256.eq_ignore_ascii_case(&plan.binary.sha256) {
                        if let Ok(pinned) = Binary::pin(&lkg.path) {
                            if pinned.sha256.eq_ignore_ascii_case(&lkg.sha256) {
                                self.push_studio_log(
                                    id,
                                    format!(
                                        "previous engine executable unavailable during rollback ({old_err:#}); falling back to last_known_good_engine ({})",
                                        pinned.path.display(),
                                    ),
                                );
                                return Ok(Some(pinned));
                            }
                        }
                    }
                }
                Err(old_err)
            }
            Err(old_err) => Err(old_err),
        }
    }

    pub(crate) fn resolve_binary(&self) -> anyhow::Result<Binary> {
        Binary::pin(&self.dmrun_bin().context("dmrun executable not found; pass --dmrun-bin or build dmrun")?)
    }

    pub(crate) fn require_mutable(&self, id: &str) -> anyhow::Result<()> {
        let managed = self.processes.lock().unwrap().get(id).cloned();
        if let Some(child) = managed {
            if child.plan.lock().unwrap().as_ref().is_some_and(|p| p.sent.is_some()) {
                bail!("a cooperative drain is already in progress");
            }
        } else {
            let rec = self.store.get(id).context("instance missing")?;
            if rec.config.external_managed {
                return Ok(());
            }
            self.check_unmanaged(&rec.config)?;
            if rec.runtime.deployment.phase == "interrupted"
                || rec.runtime.deployment.blocked.as_deref() == Some("rollback_blocked") {
                bail!("check the interrupted deployment and storage before explicitly starting this instance");
            }
        }
        Ok(())
    }

    /// Old Studio versions could save the same listener twice. Allow a
    /// stopped record to move off it only when our own other child positively
    /// identifies the listener. Never bypass an outstanding lease or a
    /// recovery block. This grants no permission to start/stop a process.
    pub(crate) fn repairable_listener(&self, id: &str, port: u16) -> bool {
        let Some(rec) = self.store.get(id) else { return false };
        if port == 0 || port == rec.config.http_port || rec.runtime.state != "stopped"
            || rec.runtime.pid.is_some() || rec.runtime.pending_deploy
            || rec.runtime.deployment.phase == "interrupted"
            || rec.runtime.deployment.blocked.as_deref() == Some("rollback_blocked")
            || self.is_running(id) || self.store.reserve_world(&rec.config, None).is_err()
        { return false; }
        let base = instance_http_base(&rec.config);
        let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_millis(700)).build();
        for other in self.store.list_records() {
            if other.config.id == id || instance_http_base(&other.config) != base { continue; }
            let Some(child) = self.processes.lock().unwrap().get(&other.config.id).cloned() else { continue };
            if get_json_opt(&agent, &format!("{base}/healthz")).is_some_and(|h| h["pid"] == child.pid)
                && child.is_alive()
            {
                let mut revised = rec.config.clone();
                revised.http_port = port;
                return self.check_unmanaged(&revised).is_ok();
            }
        }
        false
    }

    pub(super) fn allow_restart(&self, id: &str) -> bool {
        let mut all = self.crashes.lock().unwrap();
        let recent = all.entry(id.to_owned()).or_default();
        recent.retain(|at| at.elapsed() < Duration::from_secs(120));
        let allowed = recent.len() < 3;
        if allowed { recent.push_back(Instant::now()); }
        drop(all);
        if !allowed {
            let _ = self.store.mutate_record(id, true, |r| {
                r.runtime.deployment.transition("failed", Some("restart_limit"));
            });
        }
        allowed
    }

    pub(crate) fn prewarm_checked(&self, id: &str) -> anyhow::Result<Option<PrewarmResult>> {
        let rec = self.store.get(id).context("missing instance")?;
        if self.dmrun_bin().is_none() { bail!("no managed executable for deployment preflight"); }
        self.build_candidate(&rec)?;
        let attempted_sha = self.resolve_binary().ok().map(|b| b.sha256);
        let result = (|| {
            if rec.runtime.deployment.candidate_commit.is_some() {
                let dir = self.store.candidate_dir(&rec.config)?;
                let dme = Path::new(&rec.config.dme_path);
                if dme.is_absolute() || dme.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                    bail!("isolated Git deployments require a relative dme_path");
                }
                if !dir.join(dme).is_file() || !dir.join(dme).canonicalize()?.starts_with(&dir) {
                    bail!("prewarm failed: DME missing or outside the candidate");
                }
            }
            let binary = self.resolve_binary()?;
            let warm = if cache_enabled(&rec.config) {
                let p = self.prewarm_locked(id, &binary)?;
                if !p.ok { bail!("{}", p.message); }
                Some(p)
            } else { None };
            self.store.mutate_record(id, true, |r| {
                r.runtime.deployment.candidate_sha256 = Some(binary.sha256);
                r.runtime.deployment.failed_prewarm_sha256 = None;
                r.runtime.deployment.transition("prepared", None);
            })?;
            Ok(warm)
        })();
        if let Err(e) = &result {
            self.push_studio_log(id, format!("prewarm failed: {e:#}"));
            self.store.mutate_record(id, true, |r| {
                r.runtime.deployment.failed_prewarm_sha256 = attempted_sha.clone();
                r.runtime.deployment.transition("failed", Some("prewarm_failed"));
            })?;
        }
        result.context("prewarm failed after sync, activation cancelled")
    }

    pub(crate) fn arm_upgrade_locked(&self, id: &str) -> anyhow::Result<ArmUpgradeResult> {
        self.require_mutable(id)?;
        let rec = self.store.get(id).context("missing instance")?;
        let child = self.processes.lock().unwrap().get(id).cloned().context("no managed process")?;
        let d = &rec.runtime.deployment;
        let binary = self.resolve_binary()?;
        anyhow::ensure!(d.candidate_sha256.as_ref() == Some(&binary.sha256),
            "candidate executable changed after prewarm");
        let _workspace = self.live_workspace(&rec.config)?;
        let live = self.store.resolve_worktree_dir(&rec.config).canonicalize()?;
        let layout = git::Layout::of(&rec.config);
        inspect_storage(&live, &layout, false).context("check live storage before scheduling a drain")?;
        let checkout = if let Some(target) = d.candidate_commit.as_ref() {
            let dir = self.store.candidate_dir(&rec.config)?;
            let _candidate = lock_checkout(&dir, false)?;
            inspect_storage(&dir, &git::Layout::default(), false).context("check candidate storage before scheduling a drain")?;
            let base = git::prepare_switch(&live, &dir, target, &layout)?;
            anyhow::ensure!(d.base_commit.as_ref() == Some(&base), "live revision changed since staging");
            Some((base, target.clone()))
        } else { None };
        let plan = Plan {
            id: (rand::random::<u64>() >> 12).max(1),
            binary,
            checkout,
            live,
            layout,
            sent: None,
            round_end_armed: false,
        };
        self.store.mutate_record(id, true, |r| {
            r.runtime.pending_deploy = true;
            if let Some(t) = &mut r.runtime.telemetry { t.idle_verified = false; }
            r.runtime.deployment.plan = Some(plan.id);
            r.runtime.deployment.transition("waiting", Some("confirming"));
        })?;
        let message = format!("plan {} queued, awaiting idle probes and a graceful drain", plan.id);
        *child.plan.lock().unwrap() = Some(plan);
        self.push_studio_log(id, message.clone());
        Ok(ArmUpgradeResult { ok: true, armed_on_server: false, pending_deploy: true, message })
    }

    /// True if `id` currently has a queued engine-only upgrade plan that has not yet
    /// started an in-world cooperative drain (`sent.is_none() && checkout.is_none()`).
    pub(crate) fn is_pending_engine_only_idle_plan(&self, id: &str) -> bool {
        let Some(child) = self.processes.lock().unwrap().get(id).cloned() else {
            return false;
        };
        let guard = child.plan.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|p| p.sent.is_none() && p.checkout.is_none())
    }

    /// Refresh an already-queued engine-only upgrade plan to the newest staged `dmrun`
    /// binary without cancelling an armed `RoundEndDrain` or clobbering deployment phase.
    ///
    /// Caller MUST hold `deployment_lock(id)`.
    pub(crate) fn refresh_pending_engine_binary_locked(
        &self,
        id: &str,
        staged: Binary,
    ) -> anyhow::Result<bool> {
        let Some(rec) = self.store.get(id) else {
            return Ok(false);
        };
        let Some(child) = self.processes.lock().unwrap().get(id).cloned() else {
            return Ok(false);
        };
        let needs_refresh = {
            let guard = child.plan.lock().unwrap();
            guard.as_ref().is_some_and(|p| {
                p.sent.is_none() && p.checkout.is_none() && p.binary.sha256 != staged.sha256
            })
        };
        if !needs_refresh {
            return Ok(false);
        }
        staged.verify()?;
        staged.check_protocol()?;
        if cache_enabled(&rec.config) {
            let warm = self.prewarm_locked(id, &staged)?;
            if !warm.ok {
                bail!("{}", warm.message);
            }
        }
        staged.verify()?;
        let mut guard = child.plan.lock().unwrap();
        let Some(plan) = guard.as_mut() else {
            return Ok(false);
        };
        if plan.sent.is_some() || plan.checkout.is_some() || plan.binary.sha256 == staged.sha256 {
            return Ok(false);
        }
        let prev_sha = plan.binary.sha256.clone();
        let plan_id = plan.id;
        plan.binary = staged.clone();
        drop(guard);
        let _ = self.store.mutate_record(id, true, |r| {
            r.runtime.deployment.candidate_sha256 = Some(staged.sha256.clone());
            r.runtime.deployment.failed_prewarm_sha256 = None;
        });
        self.push_studio_log(
            id,
            format!(
                "refreshed queued round-end plan {plan_id} engine target {} -> {}",
                &prev_sha[..prev_sha.len().min(7)],
                &staged.sha256[..staged.sha256.len().min(7)],
            ),
        );
        Ok(true)
    }

    pub(super) fn best_effort_cancel_round_end(&self, id: &str, plan: &Plan) {
        if !plan.round_end_armed {
            return;
        }
        let Some(child) = self.processes.lock().unwrap().get(id).cloned() else {
            return;
        };
        let Some(rec) = self.store.get(id) else {
            return;
        };
        let Some(t) = rec.runtime.telemetry.as_ref() else {
            return;
        };
        let (Some(epoch), Some(serial)) = (t.epoch.filter(|&v| v > 0), t.serial) else {
            return;
        };
        if t.tick == 0 {
            return;
        }
        let request = Request {
            operation: Operation::CancelRoundEnd,
            plan: plan.id,
            epoch,
            serial,
            tick: t.tick,
            issued_ms: dmrun_core::deployment::now_ms(),
        };
        let _ = write_control(&child, request);
    }

    pub(super) fn try_drain(&self, rec: &InstanceRecord, current: Option<&LiveTelemetry>) -> anyhow::Result<()> {
        let id = &rec.config.id;
        let child = self.processes.lock().unwrap().get(id).cloned().context("missing child")?;
        if rec.runtime.pid != Some(child.pid) || child.stop_requested.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut guard = child.plan.lock().unwrap();
        let plan = guard.as_mut().context("no in-memory activation plan")?;
        if let Some(sent) = plan.sent {
            // A request whose response never arrived is never a signal to
            // force-stop. Resume sampling only after an advancing live tick.
            if sent.elapsed() <= REQUEST_LIMIT || !current.is_some_and(|t| t.ready && t.online
                && rec.runtime.telemetry.as_ref().is_some_and(|old| t.tick > old.tick && t.epoch == old.epoch)) {
                return Ok(());
            }
            plan.sent = None;
            let reason = current.and_then(|t| t.last_drain_result.as_ref())
                .filter(|(id, _)| *id == plan.id)
                .map(|(_, reason)| reason.as_str())
                .filter(|reason| matches!(*reason, "flush_failed" | "volatile_saves" | "busy" | "expired" | "changed"))
                .unwrap_or("drain_deferred");
            self.store.mutate_record(id, true, |r| {
                r.runtime.deployment.transition("waiting", Some(reason));
                if let Some(t) = &mut r.runtime.telemetry { t.idle_verified = false; }
            })?;
            return Ok(());
        }
        if let Some(reason) = blocker(rec.runtime.telemetry.as_ref(), current) {
            if reason == "players" {
                if !plan.round_end_armed {
                    if let Some(sample) = current.filter(|t| {
                        t.online
                            && t.ready
                            && t.epoch.is_some_and(|e| e > 0)
                            && t.serial.is_some()
                            && t.tick > 0
                            && t.save_warnings == Some(0)
                    }) {
                        let validate = (|| {
                            let _workspace = self.live_workspace(&rec.config)?;
                            child.binary.verify()?;
                            plan.binary.verify()?;
                            plan.binary.check_protocol()?;
                            inspect_storage(&plan.live, &plan.layout, false)
                                .context("check storage before arming round-end handoff")?;
                            if let Some((base, target)) = &plan.checkout {
                                git::check_switch(&plan.live, base, target, &plan.layout)?;
                            }
                            Ok::<_, anyhow::Error>(())
                        })();
                        if let Err(error) = validate {
                            self.store.mutate_record(id, true, |r| {
                                r.runtime.pending_deploy = false;
                                r.runtime.deployment.transition("failed", Some("candidate_changed"));
                            })?;
                            guard.take();
                            return Err(error);
                        }
                        let request = Request {
                            operation: Operation::RoundEndDrain,
                            plan: plan.id,
                            epoch: sample.epoch.unwrap(),
                            serial: sample.serial.unwrap(),
                            tick: sample.tick,
                            issued_ms: sample.sampled_at_ms,
                        };
                        if request.fresh(request.epoch, request.tick)
                            && !self.shutdown.load(Ordering::Relaxed)
                        {
                            write_control(&child, request)?;
                            plan.round_end_armed = true;
                            self.push_studio_log(
                                id,
                                format!(
                                    "plan {} armed for zero-disruption round-end swap ({} player(s) online)",
                                    plan.id, sample.players
                                ),
                            );
                        }
                    }
                }
            }
            if rec.runtime.deployment.blocked.as_deref() != Some(reason) {
                self.store.mutate_record(id, false, |r| {
                    r.runtime.deployment.transition("waiting", Some(reason));
                })?;
            }
            return Ok(());
        }
        let sample = current.unwrap();
        let validate = (|| {
            let _workspace = self.live_workspace(&rec.config)?;
            child.binary.verify()?;
            plan.binary.verify()?;
            plan.binary.check_protocol()?;
            inspect_storage(&plan.live, &plan.layout, false).context("check storage again before draining")?;
            if let Some((base, target)) = &plan.checkout {
                git::check_switch(&plan.live, base, target, &plan.layout)?;
            }
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(error) = validate {
            self.store.mutate_record(id, true, |r| {
                r.runtime.pending_deploy = false;
                r.runtime.deployment.transition("failed", Some("candidate_changed"));
            })?;
            guard.take();
            return Err(error);
        }
        let request = Request {
            operation: Operation::Drain, plan: plan.id,
            epoch: sample.epoch.unwrap(), serial: sample.serial.unwrap(),
            tick: sample.tick, issued_ms: sample.sampled_at_ms,
        };
        if !request.fresh(request.epoch, request.tick) || self.shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.store.mutate_record(id, true, |r| {
            r.runtime.deployment.transition("draining", None);
        })?;
        write_control(&child, request)?;
        plan.sent = Some(Instant::now());
        self.push_studio_log(id, format!("plan {} submitted for in-world drain", plan.id));
        Ok(())
    }
}

/// Ephemeral scratch or DMRun-owned cache/diagnostic directories inside a game
/// worktree. Skipping them during rollback storage inspection prevents false
/// `rollback_blocked` stops (for example `/tg/station`'s `tmp/dummy-save-*.sav`
/// written by `icon2base64()` during `world/New`) and avoids walking large
/// extracted asset caches such as `data/dmrun-rsc`.
fn is_ephemeral_storage_dir(rel_lower: &str) -> bool {
    matches!(
        rel_lower,
        "tmp"
            | "data/dmrun-cache"
            | "data/dmrun-rsc"
            | "data/dmrun-movement"
            | "data/replays"
            | "data/incidents"
    )
}

/// DMRun-owned internal SQLite stores (and their WAL/SHM/journal sidecars) that
/// the engine itself initializes at boot while admission is held closed.
/// Because no players or auth mutations are admitted before `Operation::Open`,
/// schema/WAL touchups on these files never represent game save progress that
/// would be unsafe to roll back across.
fn is_dmrun_internal_storage_file(rel_lower: &str) -> bool {
    rel_lower == "data/dmrun-auth.sqlite"
        || rel_lower.starts_with("data/dmrun-auth.sqlite-")
        || rel_lower == "data/dmrun-bans.sqlite3"
        || rel_lower.starts_with("data/dmrun-bans.sqlite3-")
}

/// Summarize added, removed, or modified storage paths between two sorted
/// `inspect_storage()` snapshots for actionable `rollback_blocked` diagnostics.
fn changed_storage_paths(
    dir: &Path,
    before: &[(PathBuf, String)],
    after: &[(PathBuf, String)],
) -> Vec<String> {
    let mut changed = Vec::new();
    let mut i = 0;
    let mut j = 0;
    let format_rel = |p: &Path| {
        p.strip_prefix(dir)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    };
    while i < before.len() && j < after.len() {
        match before[i].0.cmp(&after[j].0) {
            std::cmp::Ordering::Equal => {
                if before[i].1 != after[j].1 {
                    changed.push(format_rel(&after[j].0));
                }
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => {
                changed.push(format!("removed:{}", format_rel(&before[i].0)));
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                changed.push(format!("added:{}", format_rel(&after[j].0)));
                j += 1;
            }
        }
    }
    while i < before.len() {
        changed.push(format!("removed:{}", format_rel(&before[i].0)));
        i += 1;
    }
    while j < after.len() {
        changed.push(format!("added:{}", format_rel(&after[j].0)));
        j += 1;
    }
    const MAX_LISTED: usize = 5;
    if changed.len() > MAX_LISTED {
        let extra = changed.len() - MAX_LISTED;
        changed.truncate(MAX_LISTED);
        changed.push(format!("+{extra} more"));
    }
    changed
}

/// Compare local save generations across a failed, held startup. A change is
/// a stop condition, never a reason to restore files over later progress.
/// Declared external storage is skipped: other writers may share it and it can be large.
fn inspect_storage(dir: &Path, layout: &git::Layout, fingerprint: bool) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let mut dirs = vec![dir.to_owned()];
    let mut out = Vec::new();
    while let Some(path) = dirs.pop() {
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy().to_ascii_lowercase();
            if name == ".git" { continue; }
            let rel = entry
                .path()
                .strip_prefix(dir)
                .ok()
                .and_then(Path::to_str)
                .map(|rel| rel.replace('\\', "/"));
            if rel.as_deref().is_some_and(|rel| layout.is_external(rel)) { continue; }
            let rel_lower = rel.as_deref().map(str::to_ascii_lowercase);
            let meta = std::fs::symlink_metadata(entry.path())?;
            if git::is_any_link(&meta) {
                if git::storage_file(&name) {
                    bail!("unsupported indirect storage");
                }
                if git::storage_component(&name)
                    || entry.path().strip_prefix(dir)?.components().any(|p| git::storage_component(&p.as_os_str().to_string_lossy()))
                    || !entry.path().is_file()
                {
                    bail!("external storage needs an independent rollback check");
                }
            } else if meta.is_dir() {
                if rel.as_deref().is_some_and(|r| layout.is_generated(r))
                    || rel_lower.as_deref().is_some_and(is_ephemeral_storage_dir)
                {
                    continue;
                }
                dirs.push(entry.path());
            } else if git::storage_file(&name) {
                if rel.as_deref().is_some_and(|r| layout.is_generated(r))
                    || rel_lower.as_deref().is_some_and(is_dmrun_internal_storage_file)
                {
                    continue;
                }
                anyhow::ensure!(meta.is_file(), "unsupported indirect storage");
                if !fingerprint { continue; }
                let mut file = std::fs::File::open(entry.path())?;
                let mut buf = [0; 16 * 1024];
                let mut hash = Sha256::new();
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 { break; }
                    hash.update(&buf[..n]);
                }
                out.push((entry.path(), format!("{:x}", hash.finalize())));
            }
        }
    }
    out.sort_unstable();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn live_successor_blocks_both_checkout_activation_and_rollback() {
        use crate::operator::store::CreateInstanceRequest;
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&temp.path().join("studio")).unwrap());
        let live = temp.path().join("work");
        fs::create_dir(&live).unwrap();
        let live = live.canonicalize().unwrap();
        let config = store.create(CreateInstanceRequest {
            id: Some("game".into()), name: "Game".into(),
            worktree_dir: Some(live.to_str().unwrap().to_owned()),
            ..Default::default()
        }).unwrap().config;
        let sup = Arc::new(Supervisor::new(store.clone(), None, Arc::new(AtomicBool::new(false))));
        let ticket = "d".repeat(32);
        let lease = store.reserve_world(&config, Some(&ticket)).unwrap();
        let _successor = join_world(&lease, &ticket).unwrap();
        let image = temp.path().join("unused");
        fs::write(&image, b"never run").unwrap();
        let plan = Plan {
            id: 7, binary: Binary::pin(&image).unwrap(), checkout: None, live, layout: git::Layout::default(),
            sent: None, round_end_armed: false,
        };
        store.mutate_record("game", true, |r| r.runtime.deployment.plan = Some(plan.id)).unwrap();
        let err = sup.activate("game", &plan, None, lock_checkout(&plan.live, false).unwrap()).unwrap_err();
        assert!(format!("{err:#}").contains("world still active before activation"));
        let d = store.get("game").unwrap().runtime.deployment;
        assert_eq!(d.blocked.as_deref(), Some("rollback_blocked"));
        assert_eq!(d.rollback_count, 0);
        assert!(!d.retry_held);
        assert!(join_world(&lease, &ticket).is_ok());
    }

    #[test]
    fn opening_requires_the_current_request_before_retry_or_rollback() {
        use serde_json::json;
        let req = Request {
            operation: Operation::Open, epoch: 2, plan: 7, tick: 30, serial: 0, issued_ms: 1,
        };
        let mut h = json!({
            "status":"ok", "pid":42, "deployment":{
                "protocol":PROTOCOL, "epoch":2, "plan":7, "holding":true, "result":"expired"
            }
        });
        let reply = |h: &serde_json::Value, attempt| open_reply(h, 42, req, attempt);
        // Legacy single-attempt worlds can confirm a decision, never a retry.
        assert_eq!(reply(&h, 1), OpenReply::Refused);
        assert_eq!(reply(&h, 2), OpenReply::Pending);
        h["deployment"]["result_tick"] = json!(29);
        assert_eq!(reply(&h, 2), OpenReply::Pending);
        h["deployment"]["result_tick"] = json!(30);
        assert_eq!(reply(&h, 2), OpenReply::Retry);
        h["deployment"]["result"] = json!("busy");
        assert_eq!(reply(&h, 1), OpenReply::Retry);
        assert_eq!(reply(&h, MAX_OPEN_ATTEMPTS), OpenReply::Refused);
        for key in ["protocol", "epoch", "plan", "holding", "result_tick", "result"] {
            let mut malformed = h.clone();
            malformed["deployment"][key] = serde_json::Value::Null;
            assert_eq!(reply(&malformed, 2), OpenReply::Pending, "{key}");
        }
        assert_eq!(open_reply(&h, 43, req, 1), OpenReply::Pending);
        h["deployment"]["result"] = json!("startup_errors");
        assert_eq!(reply(&h, 2), OpenReply::Refused);
        h["deployment"]["holding"] = json!(false);
        assert_eq!(reply(&h, 2), OpenReply::Pending);
        h["deployment"]["result"] = json!("opened");
        assert_eq!(reply(&h, 2), OpenReply::Opened);
        h["deployment"]["result_tick"] = json!(29);
        assert_eq!(reply(&h, 2), OpenReply::Pending);
        h["deployment"].as_object_mut().unwrap().remove("result_tick");
        assert_eq!(reply(&h, 1), OpenReply::Opened);
    }

    #[test]
    fn git_and_rollback_cover_the_same_persistent_extensions() {
        let dir = tempfile::tempdir().unwrap();
        assert!(git::storage_file("data/player_saves/test/preferences.json"));
        assert!(!git::storage_file("unrelated-preferences.json"));
        assert!(!git::storage_file("package.json"));
        for name in ["Preferences.JSON", "preferences.json.pending", "preferences.json.updatebac.1",
                     "Save.SAV", "user.SAV.bak", "slot.dmrun-sidecar", "game.DB", "a.SQLITE",
                     "b.sqlite3", "game.db3", "game.db-wal", "b.db-shm", "state.sqlite3-journal"] {
            let before = inspect_storage(dir.path(),&git::Layout::default(),true).unwrap();
            assert!(git::storage_file(name));
            let file = dir.path().join(name);
            fs::write(&file, b"before").unwrap();
            let middle = inspect_storage(dir.path(),&git::Layout::default(),true).unwrap();
            assert_ne!(before,middle);
            fs::write(&file, b"after").unwrap();
            assert_ne!(middle,inspect_storage(dir.path(),&git::Layout::default(),true).unwrap());
        }
    }

    #[test]
    #[cfg(unix)]
    fn indirect_preferences_outside_a_storage_directory_block_activation() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("ordinary.json"), b"{}").unwrap();
        std::os::unix::fs::symlink("ordinary.json", root.path().join("Preferences.JSON")).unwrap();
        assert!(inspect_storage(root.path(),&git::Layout::default(),false).is_err());
        assert!(inspect_storage(root.path(),&git::Layout::default(),true).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn indirect_storage_blocks_the_preflight_before_a_drain() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        fs::create_dir(&data).unwrap();
        std::os::unix::fs::symlink(external.path(),data.join("characters")).unwrap();
        assert!(inspect_storage(root.path(),&git::Layout::default(),false).is_err());
        assert!(inspect_storage(root.path(),&git::Layout::default(),true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn declared_external_storage_is_left_to_its_owner() {
        let root = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::create_dir(shared.path().join("player_saves")).unwrap();
        fs::write(shared.path().join("player_saves/preferences.json"), "{}").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), shared.path().join("asset-store")).unwrap();
        std::os::unix::fs::symlink(shared.path(), root.path().join("data")).unwrap();
        fs::write(root.path().join("local.sav"), "save").unwrap();
        assert!(inspect_storage(root.path(), &git::Layout::default(), false).is_err());
        let layout = git::Layout { external: vec![("data".into(), String::new())], generated: Vec::new() };
        let seen = inspect_storage(root.path(), &layout, true).unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].0.ends_with("local.sav"));
    }

    #[test]
    fn ephemeral_and_dmrun_internal_storage_paths_do_not_block_rollback() {
        let root = tempfile::tempdir().unwrap();
        let layout = git::Layout::default();
        fs::create_dir_all(root.path().join("data/player_saves/a/alice")).unwrap();
        fs::write(
            root.path().join("data/player_saves/a/alice/preferences.json"),
            r#"{"name":"Alice"}"#,
        )
        .unwrap();
        fs::write(root.path().join("data/game.sqlite"), b"v1").unwrap();

        let before = inspect_storage(root.path(), &layout, true).unwrap();
        assert_eq!(before.len(), 2);

        // Typical /tg/station startup scratch saves and DMRun internal engine stores.
        fs::create_dir_all(root.path().join("tmp")).unwrap();
        fs::write(root.path().join("tmp/dummy-save-1.sav"), b"icon-scratch-1").unwrap();
        fs::write(root.path().join("tmp/dummy-save-2.sav"), b"icon-scratch-2").unwrap();
        fs::create_dir_all(root.path().join("data/dmrun-cache")).unwrap();
        fs::write(root.path().join("data/dmrun-cache/state.sqlite3"), b"cache").unwrap();
        fs::create_dir_all(root.path().join("data/dmrun-rsc")).unwrap();
        fs::write(root.path().join("data/dmrun-rsc/sprite.sav"), b"rsc").unwrap();
        fs::create_dir_all(root.path().join("data/dmrun-movement")).unwrap();
        fs::write(root.path().join("data/dmrun-movement/trace.sqlite3"), b"trace").unwrap();
        fs::create_dir_all(root.path().join("data/replays")).unwrap();
        fs::write(root.path().join("data/replays/index.sqlite"), b"replay").unwrap();
        fs::create_dir_all(root.path().join("data/incidents")).unwrap();
        fs::write(root.path().join("data/incidents/dump.db"), b"incident").unwrap();
        fs::write(root.path().join("data/dmrun-auth.sqlite"), b"auth-db").unwrap();
        fs::write(root.path().join("data/dmrun-auth.sqlite-wal"), b"auth-wal").unwrap();
        fs::write(root.path().join("data/dmrun-auth.sqlite-shm"), b"auth-shm").unwrap();
        fs::write(root.path().join("data/dmrun-bans.sqlite3"), b"bans-db").unwrap();
        fs::write(root.path().join("data/dmrun-bans.sqlite3-wal"), b"bans-wal").unwrap();

        let after_ephemeral = inspect_storage(root.path(), &layout, true).unwrap();
        assert_eq!(before, after_ephemeral);

        // Mutating real game savefiles or databases must still be detected immediately.
        fs::write(root.path().join("changed.sav"), b"real-save").unwrap();
        fs::write(root.path().join("data/game.sqlite"), b"v2").unwrap();
        let after_real = inspect_storage(root.path(), &layout, true).unwrap();
        assert_ne!(before, after_real);
        let diff = changed_storage_paths(root.path(), &before, &after_real);
        assert_eq!(diff, vec!["added:changed.sav", "data/game.sqlite"]);

        // Symlinks targeting excluded names must still fail the indirect-storage guard.
        #[cfg(unix)]
        {
            let sym_root = tempfile::tempdir().unwrap();
            fs::create_dir_all(sym_root.path().join("data")).unwrap();
            fs::write(sym_root.path().join("other.db"), b"x").unwrap();
            std::os::unix::fs::symlink(
                sym_root.path().join("other.db"),
                sym_root.path().join("data/dmrun-auth.sqlite"),
            )
            .unwrap();
            assert!(inspect_storage(sym_root.path(), &layout, false).is_err());
        }
    }

    #[test]
    fn changed_storage_paths_reports_added_modified_and_removed_files() {
        let dir = Path::new("/srv/game");
        let before = vec![
            (dir.join("a.sav"), "1".into()),
            (dir.join("b.sav"), "2".into()),
            (dir.join("data/c.sqlite"), "3".into()),
        ];
        let after = vec![
            (dir.join("a.sav"), "1".into()),
            (dir.join("data/c.sqlite"), "3-mod".into()),
            (dir.join("data/d.sav"), "4".into()),
        ];
        assert_eq!(
            changed_storage_paths(dir, &before, &after),
            vec!["removed:b.sav", "data/c.sqlite", "added:data/d.sav"]
        );

        let many_after: Vec<(PathBuf, String)> = (0..7)
            .map(|i| (dir.join(format!("save-{i}.sav")), format!("h{i}")))
            .collect();
        let truncated = changed_storage_paths(dir, &[], &many_after);
        assert_eq!(truncated.len(), 6);
        assert_eq!(truncated.last().map(String::as_str), Some("+2 more"));
    }

    #[test]
    fn verify_rollback_health_allows_preexisting_runtime_errors_only_when_permitted() {
        use serde_json::json;
        let mut tele = LiveTelemetry {
            online: true,
            ready: true,
            boot: 100,
            tick: 10,
            epoch: Some(7),
            save_warnings: Some(0),
            runtime_errors: Some(0),
            ..Default::default()
        };
        let mut health = json!({
            "deployment": { "save_warnings": 0, "runtime_errors": 0 }
        });

        assert_eq!(verify_rollback_health(&tele, &health, false).unwrap(), 0);
        assert_eq!(verify_rollback_health(&tele, &health, true).unwrap(), 0);

        // Pre-existing non-fatal DM runtime errors: rejected for Git rollbacks,
        // allowed for engine-only rollbacks on an unchanged checkout.
        tele.runtime_errors = Some(2);
        health["deployment"]["runtime_errors"] = json!(2);
        assert!(verify_rollback_health(&tele, &health, false).is_err());
        assert_eq!(verify_rollback_health(&tele, &health, true).unwrap(), 2);

        // Missing/malformed runtime_errors field must still be rejected even when permitted.
        health["deployment"]["runtime_errors"] = serde_json::Value::Null;
        assert!(verify_rollback_health(&tele, &health, true).is_err());
        health["deployment"]["runtime_errors"] = json!(2);

        // Non-persistent save warnings must ALWAYS block rollback confirmation.
        tele.save_warnings = Some(1);
        health["deployment"]["save_warnings"] = json!(1);
        assert!(verify_rollback_health(&tele, &health, true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn confirm_rollback_accepts_engine_only_restore_with_preexisting_runtime_errors() {
        use crate::operator::store::CreateInstanceRequest;
        use serde_json::json;
        use std::sync::atomic::AtomicU64;

        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&temp.path().join("studio")).unwrap());
        let live = temp.path().join("work");
        fs::create_dir(&live).unwrap();
        let image = temp.path().join("dmrun-old");
        fs::write(&image, b"old-binary").unwrap();

        let mock = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = mock.server_addr().to_ip().unwrap().port();
        store
            .create(CreateInstanceRequest {
                id: Some("game".into()),
                name: "Game".into(),
                worktree_dir: Some(live.to_str().unwrap().to_owned()),
                http_port: Some(port),
                bind_addr: Some("127.0.0.1".into()),
                ..Default::default()
            })
            .unwrap();
        let sup = Arc::new(Supervisor::new(
            store.clone(),
            None,
            Arc::new(AtomicBool::new(false)),
        ));

        let sleeper = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = sleeper.id();
        let managed = Arc::new(ManagedChild {
            generation: 1,
            pid,
            stop_requested: Arc::new(AtomicBool::new(false)),
            exited: Arc::new(AtomicBool::new(false)),
            child: Arc::new(Mutex::new(Some(sleeper))),
            binary: Binary::pin(&image).unwrap(),
            workspace: Mutex::new(None),
            plan: Mutex::default(),
            polling: Mutex::default(),
            accepted: AtomicBool::new(false),
            ever_ready: AtomicBool::new(false),
            lkg_recorded: AtomicBool::new(false),
            #[cfg(unix)]
            handoff: Mutex::new(None),
            #[cfg(unix)]
            control_sock: Mutex::new(None),
        });
        sup.processes
            .lock()
            .unwrap()
            .insert("game".into(), managed.clone());

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let tick = Arc::new(AtomicU64::new(10));
        let tick_bg = Arc::clone(&tick);
        let worker = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                let Ok(Some(req)) = mock.recv_timeout(Duration::from_millis(50)) else {
                    continue;
                };
                let body = match req.url() {
                    "/healthz" => json!({
                        "status": "ok",
                        "pid": pid,
                        "boot": 1001,
                        "deployment": {
                            "protocol": PROTOCOL,
                            "epoch": 42,
                            "holding": false,
                            "save_warnings": 0,
                            "runtime_errors": 1
                        }
                    }),
                    "/readyz" => {
                        let cur = tick_bg.fetch_add(1, Ordering::Relaxed);
                        json!({ "ready": true, "tick": cur, "players": 0 })
                    }
                    "/status" => json!({ "boot": 1001, "players": 0 }),
                    _ => {
                        let _ = req.respond(tiny_http::Response::empty(404));
                        continue;
                    }
                };
                let _ = req.respond(tiny_http::Response::from_string(body.to_string()));
            }
        });

        let base = format!("http://127.0.0.1:{port}");
        // Git rollback still rejects runtime_errors > 0.
        let strict_err = sup.confirm_rollback("game", &base, pid, false).unwrap_err();
        assert!(format!("{strict_err:#}").contains("runtime_errors=1"));
        assert!(!managed.accepted.load(Ordering::Acquire));

        // Engine-only rollback accepts the restored previous engine and logs the pre-existing DM error.
        let restored_errors = sup.confirm_rollback("game", &base, pid, true).unwrap();
        assert_eq!(restored_errors, 1);
        assert!(managed.accepted.load(Ordering::Acquire));
        assert!(managed.ever_ready.load(Ordering::Acquire));
        assert_eq!(store.get("game").unwrap().runtime.state, "running");
        let logs = sup.log_hub("game").snapshot(20, 0);
        assert!(logs
            .iter()
            .any(|l| l.text.contains("pre-existing DM runtime error(s)")));

        stop.store(true, Ordering::Relaxed);
        let _ = worker.join();
        let child = managed.child.lock().unwrap().take();
        if let Some(mut ch) = child {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }

    #[test]
    fn wait_unmanaged_recovers_when_port_releases_within_grace_window() {
        use crate::operator::store::CreateInstanceRequest;
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&temp.path().join("studio")).unwrap());
        let live = temp.path().join("work");
        fs::create_dir(&live).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = store
            .create(CreateInstanceRequest {
                id: Some("port-race".into()),
                name: "Port Race".into(),
                worktree_dir: Some(live.to_str().unwrap().to_owned()),
                http_port: Some(port),
                bind_addr: Some("127.0.0.1".into()),
                ..Default::default()
            })
            .unwrap()
            .config;
        let sup = Arc::new(Supervisor::new(
            store,
            None,
            Arc::new(AtomicBool::new(false)),
        ));

        // Single-shot check fails while listener holds the port.
        assert!(sup.check_unmanaged(&cfg).is_err());

        // Release the port 220ms later on a background thread; wait_unmanaged must recover cleanly.
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(220));
            drop(listener);
        });
        sup.wait_unmanaged(&cfg, Duration::from_secs(2)).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn inspect_storage_skips_declared_runtime_generated_paths() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("data/generated")).unwrap();
        fs::write(root.path().join("data/boot_cache.sqlite"), b"v1").unwrap();
        fs::write(root.path().join("data/generated/scratch.sav"), b"v1").unwrap();
        fs::write(root.path().join("real.sav"), b"keep").unwrap();

        let layout = git::Layout {
            external: Vec::new(),
            generated: vec!["data/boot_cache.sqlite".into(), "data/generated".into()],
        };
        let before = inspect_storage(root.path(), &layout, true).unwrap();
        assert_eq!(before.len(), 1);
        assert!(before[0].0.ends_with("real.sav"));

        fs::write(root.path().join("data/boot_cache.sqlite"), b"v2").unwrap();
        fs::write(root.path().join("data/generated/scratch.sav"), b"v2").unwrap();
        assert_eq!(before, inspect_storage(root.path(), &layout, true).unwrap());

        fs::write(root.path().join("real.sav"), b"mutated").unwrap();
        assert_ne!(before, inspect_storage(root.path(), &layout, true).unwrap());
    }

    #[test]
    fn resolve_rollback_binary_falls_back_to_lkg_when_old_binary_vanished() {
        struct MockLkg(EngineBinaryInfo);
        impl EngineLkgHook for MockLkg {
            fn record_healthy_engine(&self, _: &str, _: &EngineBinaryInfo) {}
            fn is_known_good_binary_sha256(&self, sha: &str) -> bool {
                self.0.sha256.eq_ignore_ascii_case(sha)
            }
            fn try_cold_start_rollback(
                &self,
                _: &str,
                _: &EngineBinaryInfo,
                _: &dyn Fn(&Path) -> anyhow::Result<()>,
            ) -> anyhow::Result<Option<EngineRollbackOutcome>> {
                Ok(None)
            }
            fn last_known_good_binary(&self) -> Option<EngineBinaryInfo> {
                Some(self.0.clone())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&temp.path().join("studio")).unwrap());
        let sup = Arc::new(Supervisor::new(
            store,
            None,
            Arc::new(AtomicBool::new(false)),
        ));
        let old_path = temp.path().join("dmrun-old");
        let new_path = temp.path().join("dmrun-new");
        let lkg_path = temp.path().join("dmrun-lkg");
        fs::write(&old_path, b"old-bytes").unwrap();
        fs::write(&new_path, b"new-bytes").unwrap();
        fs::write(&lkg_path, b"lkg-bytes").unwrap();

        let old_bin = Binary::pin(&old_path).unwrap();
        let new_bin = Binary::pin(&new_path).unwrap();
        let lkg_bin = Binary::pin(&lkg_path).unwrap();
        sup.set_lkg_hook(Arc::new(MockLkg(EngineBinaryInfo {
            path: lkg_bin.path.clone(),
            sha256: lkg_bin.sha256.clone(),
        })));

        // Delete the previously running binary from disk (simulating external/prune removal).
        fs::remove_file(&old_path).unwrap();

        // Engine-only upgrade falls back to LKG cleanly when LKG differs from failed candidate.
        let engine_only_plan = Plan {
            id: 1,
            binary: new_bin.clone(),
            checkout: None,
            live: temp.path().to_path_buf(),
            layout: git::Layout::default(),
            sent: None,
            round_end_armed: false,
        };
        let resolved = sup
            .resolve_rollback_binary("game", Some(&old_bin), &engine_only_plan)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.sha256, lkg_bin.sha256);

        // Must refuse LKG fallback if LKG is the exact same SHA as the failed candidate.
        let same_as_lkg_plan = Plan {
            binary: lkg_bin.clone(),
            ..engine_only_plan.clone()
        };
        assert!(sup
            .resolve_rollback_binary("game", Some(&old_bin), &same_as_lkg_plan)
            .is_err());

        // Git checkout deployment does not silently substitute a different binary.
        let git_plan = Plan {
            checkout: Some(("a".repeat(40), "b".repeat(40))),
            ..engine_only_plan
        };
        assert!(sup
            .resolve_rollback_binary("game", Some(&old_bin), &git_plan)
            .is_err());
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct Sample {
    epoch: u64,
    serial: u64,
    tick: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum OpenReply {
    Pending,
    Opened,
    Retry,
    Refused,
}

fn open_reply(h: &serde_json::Value, pid: u32, request: Request, attempt: usize) -> OpenReply {
    let d = &h["deployment"];
    if h["status"] != "ok" || h["pid"] != pid || d["protocol"] != PROTOCOL
        || d["epoch"] != request.epoch || d["plan"] != request.plan
    {
        return OpenReply::Pending;
    }
    // Old worlds do not echo a tick. Only the first and sole request can
    // be attributed safely in that case. Never correlate by plan alone
    // after retrying: an old refusal can coexist with a live player.
    let legacy = attempt == 1 && d.get("result_tick").is_none();
    if !legacy && d["result_tick"] != request.tick {
        return OpenReply::Pending;
    }
    if d["holding"] == false && d["result"] == "opened" {
        return OpenReply::Opened;
    }
    if d["holding"] != true {
        return OpenReply::Pending;
    }
    match d["result"].as_str() {
        Some("busy" | "expired") if !legacy && attempt < MAX_OPEN_ATTEMPTS => OpenReply::Retry,
        Some("busy" | "expired" | "volatile_saves" | "flush_failed" | "wrong_plan" | "startup_errors") => OpenReply::Refused,
        _ => OpenReply::Pending,
    }
}

fn held_sample(agent: &ureq::Agent, base: &str, pid: u32) -> anyhow::Result<Option<Sample>> {
    let Some(h) = get_json_opt(agent, &format!("{base}/healthz")) else { return Ok(None) };
    let deployment = &h["deployment"];
    anyhow::ensure!(h["status"] == "ok" && h["pid"].as_u64() == Some(u64::from(pid))
        && deployment["protocol"] == PROTOCOL && deployment["holding"] == true,
        "probe identity or admission state does not match the candidate");
    let Some(r) = get_json_opt(agent, &format!("{base}/readyz")) else { return Ok(None) };
    let Some(s) = get_json_opt(agent, &format!("{base}/status")) else { return Ok(None) };
    let save_warnings = deployment["save_warnings"].as_u64();
    let runtime_errors = deployment["runtime_errors"].as_u64();
    anyhow::ensure!(
        save_warnings == Some(0) && runtime_errors == Some(0),
        "candidate raised startup errors or non-persistent writes (runtime_errors={}, save_warnings={})",
        runtime_errors.map(|v| v.to_string()).unwrap_or_else(|| "missing".into()),
        save_warnings.map(|v| v.to_string()).unwrap_or_else(|| "missing".into()),
    );
    if h["boot"].as_u64().unwrap_or(0) == 0 || h["boot"] != s["boot"] || deployment["idle"] != true
        || r["phase"] != "verifying" || r["ready"] != false || s["players"] != 0 || r["players"] != 0
    {
        return Ok(None);
    }
    let tick = r["tick"].as_u64().unwrap_or(0);
    if tick == 0 { return Ok(None); }
    Ok(Some(Sample {
        epoch: deployment["epoch"].as_u64().filter(|v| *v != 0).context("missing epoch")?,
        serial: deployment["serial"].as_u64().context("missing admission serial")?,
        tick,
    }))
}

// Bound connect itself as well: if a suspended child fills its accept
// backlog, the default socket connect timeout may outlive the boot limit.
fn verification_agent() -> ureq::Agent {
    let timeout = Duration::from_millis(900);
    ureq::AgentBuilder::new().redirects(0)
        .timeout_connect(timeout).timeout_read(timeout).timeout_write(timeout)
        .timeout(timeout).build()
}

fn verify_rollback_health(
    t: &LiveTelemetry,
    h: &serde_json::Value,
    allow_preexisting_runtime_errors: bool,
) -> anyhow::Result<u64> {
    anyhow::ensure!(
        t.save_warnings == Some(0) && h["deployment"]["save_warnings"] == 0,
        "restored process reported non-persistent writes (save_warnings={})",
        t.save_warnings
            .map(|v| v.to_string())
            .unwrap_or_else(|| "missing".into()),
    );
    let tele_errors = t.runtime_errors;
    let health_errors = h["deployment"]["runtime_errors"].as_u64();
    match (tele_errors, health_errors) {
        (Some(0), Some(0)) => Ok(0),
        (Some(te), Some(he)) if allow_preexisting_runtime_errors => Ok(te.max(he)),
        _ => bail!(
            "restored process reported startup errors or non-persistent writes (runtime_errors={})",
            tele_errors
                .or(health_errors)
                .map(|v| v.to_string())
                .unwrap_or_else(|| "missing".into()),
        ),
    }
}

impl Supervisor {
    fn confirm_rollback(
        &self,
        id: &str,
        base: &str,
        pid: u32,
        allow_preexisting_runtime_errors: bool,
    ) -> anyhow::Result<u64> {
        let agent = verification_agent();
        let started = Instant::now();
        let managed = self.processes.lock().unwrap().get(id).cloned().context("rollback missing")?;
        anyhow::ensure!(managed.pid == pid, "rollback process changed");
        // A restoring world may already be serving. Never kill it on an
        // inconclusive probe, but don't automatically restart it on failure.
        managed.accepted.store(false, Ordering::Release);
        let mut previous = None;
        loop {
            if self.shutdown.load(Ordering::Relaxed) { bail!("supervisor stopping"); }
            if !managed.is_alive() {
                bail!("rollback process exited");
            }
            if started.elapsed() > STARTUP_LIMIT { bail!("rollback readiness timeout"); }
            let current = poll_instance_telemetry(&agent, base, Some(pid));
            let sample = current.as_ref().filter(|t| t.ready && t.boot > 0 && t.tick > 0 && t.epoch.is_some());
            if let Some(t) = sample {
                let health = get_json_opt(&agent, &format!("{base}/healthz"));
                let Some(h) = health.as_ref().filter(|h| h["status"] == "ok"
                    && h["pid"] == pid && h["boot"] == t.boot
                    && h["deployment"]["protocol"] == PROTOCOL && h["deployment"]["holding"] == false
                    && h["deployment"]["epoch"].as_u64() == t.epoch) else {
                    previous = None;
                    thread::sleep(Duration::from_millis(180));
                    continue;
                };
                let restored_runtime_errors =
                    verify_rollback_health(t, h, allow_preexisting_runtime_errors)?;
                if previous.is_some_and(|(epoch, tick)| t.epoch == epoch && t.tick > tick) {
                    self.store.mutate_record(id, false, |r| {
                        r.runtime.state = "running".into();
                        r.runtime.telemetry = current;
                    })?;
                    managed.accepted.store(true, Ordering::Release);
                    managed.ever_ready.store(true, Ordering::Release);
                    if !managed.lkg_recorded.swap(true, Ordering::AcqRel) {
                        self.notify_engine_healthy(id, &managed.binary);
                    }
                    if allow_preexisting_runtime_errors && restored_runtime_errors > 0 {
                        self.push_studio_log(
                            id,
                            format!(
                                "restored previous engine (pid={pid}) reached ready with {restored_runtime_errors} pre-existing DM runtime error(s) in the unchanged checkout; keeping service online"
                            ),
                        );
                    }
                    return Ok(restored_runtime_errors);
                }
                previous = Some((t.epoch, t.tick));
            } else {
                previous = None;
            }
            thread::sleep(Duration::from_millis(180));
        }
    }

    /// A stopped deployment uses the same admission fence and storage
    /// check as a drained upgrade, without starting an old service on
    /// failure. Caller holds the instance lock.
    pub(crate) fn start_prepared(self: &Arc<Self>, id: &str) -> anyhow::Result<u32> {
        let rec = self.store.get(id).context("missing deployment record")?;
        anyhow::ensure!(!self.is_running(id), "instance is already running");
        self.check_unmanaged(&rec.config)?;
        let d = &rec.runtime.deployment;
        anyhow::ensure!(d.phase == "prepared_offline", "no prepared deployment");
        let binary = self.resolve_binary()?;
        anyhow::ensure!(d.candidate_sha256.as_ref() == Some(&binary.sha256),
            "candidate executable changed after prewarm");
        binary.check_protocol()?;
        let live = self.store.resolve_worktree_dir(&rec.config);
        let layout = git::Layout::of(&rec.config);
        let workspace = lock_checkout(&live, d.candidate_commit.is_some() && d.base_commit.is_none())?;
        let checkout = if let Some(target) = &d.candidate_commit {
            let dir = self.store.candidate_dir(&rec.config)?;
            let _candidate = lock_checkout(&dir, false)?;
            inspect_storage(&dir, &git::Layout::default(), false).context("check candidate storage")?;
            if d.base_commit.is_none() {
                // Never replace an unversioned directory or an existing
                // checkout that appeared after the first deployment.
                git::install_first(&live, &dir, target, &rec.config.repo_url, &layout)?;
                self.store.mutate_record(id, true, |r| {
                    r.runtime.git_commit = Some(target.clone());
                    r.runtime.deployment.base_commit = Some(target.clone());
                })?;
            }
            let base = git::prepare_switch(&live, &dir, target, &layout)?;
            anyhow::ensure!(d.base_commit.as_ref().unwrap_or(target) == &base, "live revision changed since staging");
            Some((base, target.clone()))
        } else { None };
        let live = live.canonicalize()?;
        inspect_storage(&live, &layout, false).context("check live storage")?;
        let plan = Plan {
            id: (rand::random::<u64>() >> 12).max(1),
            binary,
            checkout,
            live,
            layout,
            sent: None,
            round_end_armed: false,
        };
        self.store.mutate_record(id, true, |r| {
            r.runtime.deployment.plan = Some(plan.id);
            r.runtime.deployment.transition("switching", None);
        })?;
        self.activate(id, &plan, None, workspace)?;
        self.store.get(id).and_then(|r| r.runtime.pid).context("missing active process")
    }

    /// The exit monitor holds this instance's deployment lock. Other
    /// instances, logs and read-only operator views stay available.
    pub(super) fn activate(
        self: &Arc<Self>, id: &str, plan: &Plan, old: Option<&Binary>, workspace: Arc<WorkspaceLock>,
    ) -> anyhow::Result<()> {
        let rec = self.store.get(id).context("missing deployment record")?;
        let live = &plan.live;
        let base = instance_http_base(&rec.config);
        let mut snapshot = None;
        let mut switched = false;
        let mut launched = false;
        let mut opening = false;
        let result = (|| {
            if let Some(old) = old {
                self.resolve_rollback_binary(id, Some(old), plan)?;
            }
            plan.binary.verify()?;
            anyhow::ensure!(rec.runtime.deployment.plan == Some(plan.id)
                && self.store.resolve_worktree_dir(&rec.config).canonicalize()? == *live,
                "unexpected deployment plan or working directory");
            workspace.verify(live).context("managed checkout changed before activation")?;
            // Revoke delayed launches from the previous generation. A process
            // exit alone does not rule out a legacy successor on the same ticket.
            self.wait_unmanaged(&rec.config, UNMANAGED_WAIT_GRACE)
                .context("world still active before activation")?;
            snapshot = Some(inspect_storage(live, &plan.layout, true)?);
            if let Some((before, target)) = &plan.checkout {
                git::switch(live, before, target, &plan.layout)?;
                switched = true;
            }
            self.store.mutate_record(id, true, |r| r.runtime.deployment.transition("verifying", None))?;
            let pid = self.start_claimed(id, Some(plan.binary.clone()), Some(plan.id), workspace.clone())?;
            launched = true;
            let child = self.processes.lock().unwrap().get(id).cloned().context("missing candidate")?;
            let agent = verification_agent();
            let start = Instant::now();
            let mut prior: Option<Sample> = None;
            let mut attempt = 0;
            let accepted = 'attempts: loop {
                let mut last: Option<Sample> = None;
                let sample = loop {
                    if self.shutdown.load(Ordering::Relaxed) { bail!("supervisor stopping"); }
                    if !child.is_alive() { bail!("candidate exited during startup"); }
                    if start.elapsed() > STARTUP_LIMIT { bail!("candidate readiness timeout"); }
                    let sample = held_sample(&agent, &base, pid)?;
                    if let (Some(a), Some(b)) = (last, sample) {
                        if a.epoch == b.epoch && a.serial == b.serial && a.tick < b.tick {
                            if let Some(old) = prior {
                                anyhow::ensure!(b.epoch == old.epoch && b.tick > old.tick,
                                    "candidate changed before retry");
                            }
                            break b;
                        }
                    }
                    last = sample;
                    thread::sleep(Duration::from_millis(180));
                };
                plan.binary.verify()?;
                self.store.mutate_record(id, true, |r| r.runtime.deployment.transition("opening", None))?;
                if self.shutdown.load(Ordering::Relaxed) { bail!("supervisor stopping"); }
                if start.elapsed() > STARTUP_LIMIT { bail!("candidate readiness timeout"); }
                attempt += 1;
                let request = Request {
                    operation: Operation::Open, epoch: sample.epoch, serial: sample.serial,
                    tick: sample.tick, plan: plan.id, issued_ms: now_ms(),
                };
                // From the first byte onward a player might be admitted.
                // Only an exact held refusal permits another open or rollback.
                opening = true;
                write_control(&child, request)?;
                loop {
                    if let Some(h) = get_json_opt(&agent, &format!("{base}/healthz")) {
                        match open_reply(&h, pid, request, attempt) {
                            OpenReply::Opened => {
                                let t = poll_instance_telemetry(&agent, &base, Some(pid));
                                if let Some(t) = t.filter(|t| t.ready && t.epoch == Some(sample.epoch) && t.tick > sample.tick) {
                                    break 'attempts t;
                                }
                            }
                            OpenReply::Retry => {
                                opening = false;
                                prior = Some(sample);
                                self.store.mutate_record(id, true, |r| r.runtime.deployment.transition("verifying", None))?;
                                continue 'attempts;
                            }
                            OpenReply::Refused => {
                                opening = false;
                                bail!("world refused to open the admission gate");
                            }
                            OpenReply::Pending => {}
                        }
                    }
                    // Request validity limits when the world can act, not how
                    // long it can take to observe a late, definitive refusal.
                    if start.elapsed() > STARTUP_LIMIT || self.shutdown.load(Ordering::Relaxed)
                        || !child.is_alive()
                    {
                        bail!("no authoritative acknowledgement after opening");
                    }
                    thread::sleep(Duration::from_millis(120));
                }
            };
            child.accepted.store(true, Ordering::Release);
            child.ever_ready.store(true, Ordering::Release);
            if !child.lkg_recorded.swap(true, Ordering::AcqRel) {
                self.notify_engine_healthy(id, &child.binary);
            }
            self.store.mutate_record(id, true, |r| {
                let rt = &mut r.runtime;
                rt.state = "running".into();
                rt.telemetry = Some(accepted);
                if let Some((before, target)) = &plan.checkout {
                    if before != target { rt.previous_commit = Some(before.clone()); }
                    rt.git_commit = Some(target.clone());
                }
                let d = &mut rt.deployment;
                d.previous_sha256 = old.map(|b| b.sha256.clone()).or_else(|| d.active_sha256.clone());
                d.active_sha256 = Some(plan.binary.sha256.clone());
                d.candidate_sha256 = None;
                d.failed_prewarm_sha256 = None;
                d.candidate_commit = None;
                d.base_commit = None;
                d.retry_held = false;
                d.last_success_ms = Some(now_ms());
                d.transition("active", None);
            })?;
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(reason) = result {
            if opening {
                self.store.mutate_record(id, true, |r| {
                    r.runtime.deployment.transition("interrupted", Some("opening_unknown"));
                })?;
                return Err(reason);
            }
            let rollback = (|| {
                if launched { self.stop_locked(id)?; }
                self.wait_unmanaged(&rec.config, UNMANAGED_WAIT_GRACE)
                    .context("cannot confirm world exit before rollback")?;
                let rollback_binary = self.resolve_rollback_binary(id, old, plan)?;
                workspace.verify(live).context("managed checkout changed before rollback")?;
                if launched {
                    let after = inspect_storage(live, &plan.layout, true)?;
                    if let Some(before) = snapshot.as_ref() {
                        if before != &after {
                            let changed = changed_storage_paths(live, before, &after);
                            if changed.is_empty() {
                                bail!("persistent data changed during startup; rollback blocked");
                            }
                            bail!(
                                "persistent data changed during startup; rollback blocked ({})",
                                changed.join(", ")
                            );
                        }
                    }
                }
                if let Some((before, target)) = &plan.checkout {
                    if switched {
                        git::switch(live, target, before, &plan.layout)?;
                    } else {
                        git::check_switch(live, before, before, &plan.layout)?;
                    }
                }
                if let Some(restore_bin) = rollback_binary.filter(|_| !self.shutdown.load(Ordering::Relaxed)) {
                    let mut restored_errors = None;
                    let mut last_err = None;
                    for attempt in 0..2 {
                        if attempt > 0 {
                            self.push_studio_log(
                                id,
                                "previous version failed to come up on first rollback attempt; retrying once",
                            );
                            let _ = self.stop_locked(id);
                            self.wait_unmanaged(&rec.config, UNMANAGED_WAIT_GRACE)
                                .context("cannot confirm world exit before rollback retry")?;
                            thread::sleep(Duration::from_millis(300));
                        }
                        match self
                            .start_claimed(id, Some(restore_bin.clone()), None, workspace.clone())
                            .and_then(|pid| {
                                self.confirm_rollback(id, &base, pid, plan.is_engine_only())
                            }) {
                            Ok(errors) => {
                                restored_errors = Some(errors);
                                break;
                            }
                            Err(err) => {
                                // Only retry when no restored process stayed alive; never kill
                                // a restored world that may already be serving players.
                                let still_alive = self
                                    .processes
                                    .lock()
                                    .unwrap()
                                    .get(id)
                                    .is_some_and(|m| m.is_alive());
                                last_err = Some(err);
                                if still_alive || self.shutdown.load(Ordering::Relaxed) {
                                    break;
                                }
                            }
                        }
                    }
                    let restored_errors = match restored_errors {
                        Some(n) => n,
                        None => return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("rollback failed"))),
                    };
                    if plan.is_engine_only() && restored_errors == 0 {
                        self.notify_engine_activation_regression(id, &plan.binary, &restore_bin);
                    }
                }
                Ok::<_, anyhow::Error>(())
            })();
            let no_previous = old.is_none() && !plan.checkout.as_ref().is_some_and(|(a,b)| a != b);
            let observed = rollback.is_err().then(|| git::inspect_repo_status(live, &plan.layout).commit);
            self.store.mutate_record(id, true, |r| {
                let d = &mut r.runtime.deployment;
                if rollback.is_ok() && no_previous {
                    d.retry_held = true;
                    d.transition("failed", Some("startup_failed"));
                } else if rollback.is_ok() {
                    d.rollback_count = d.rollback_count.saturating_add(1);
                    d.transition("rolled_back", Some("startup_failed"));
                } else {
                    r.runtime.git_commit = observed.flatten();
                    d.transition("failed", Some("rollback_blocked"));
                }
            })?;
            rollback.with_context(|| format!("initial failure: {reason:#}"))?;
            if no_previous {
                return Err(reason.context("candidate rejected, no prior version to restore"));
            }
            return Err(reason.context("candidate rejected, previous revision restored"));
        }
        self.push_studio_log(id, format!("plan {} verified and opened", plan.id));
        Ok(())
    }
}
