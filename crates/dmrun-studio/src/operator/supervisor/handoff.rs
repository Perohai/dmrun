//! Zero-downtime Studio hot-restart handoff & live child re-adoption (Unix).
//!
//! When Studio replaces itself on Unix with child preservation enabled, eligible
//! managed game servers stay completely alive serving players:
//! 1. Each managed child binds a `0600` Unix domain control socket
//!    (`DMRUN_DEPLOY_SOCKET`) authenticated by `SO_PEERCRED` (same UID) and the
//!    per-generation 128-bit `WORLD_TICKET`, and writes stdout/stderr to
//!    per-instance console log files rather than anonymous pipes (preventing
//!    `EPIPE`/`SIGPIPE` when the parent Studio exits).
//! 2. Before exiting for self-replacement, old Studio pings each child's control
//!    socket, persists `handoff.json` (including exact console log byte offsets),
//!    and detaches without signalling the child.
//! 3. New Studio boots, verifies `/healthz` + `auth <ticket>`, receives the
//!    child's live `WorkspaceLock` open file descriptions over `SCM_RIGHTS`,
//!    resumes console log tailing from the exact byte offsets, and monitors the
//!    adopted child over the persistent control socket.

use super::*;
#[cfg(unix)]
use dmrun_core::deployment::{DEPLOY_SOCKET_AUTH_PREFIX, PROTOCOL};
#[cfg(unix)]
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::sync::Condvar;

#[cfg(unix)]
const HANDOFF_VERSION: u32 = 1;

#[cfg(unix)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct HandoffPlan {
    pub(super) id: u64,
    pub(super) binary_path: PathBuf,
    pub(super) binary_sha256: String,
    pub(super) checkout: Option<(String, String)>,
    pub(super) live: PathBuf,
    pub(super) round_end_armed: bool,
}

#[cfg(unix)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct HandoffManifest {
    pub(super) version: u32,
    pub(super) instance_id: String,
    pub(super) pid: u32,
    pub(super) ticket: String,
    pub(super) socket_path: PathBuf,
    pub(super) binary_path: PathBuf,
    pub(super) binary_sha256: String,
    pub(super) started_at_ms: u64,
    pub(super) stdout_log: PathBuf,
    pub(super) stdout_offset: u64,
    pub(super) stderr_log: PathBuf,
    pub(super) stderr_offset: u64,
    #[serde(default)]
    pub(super) pending_plan: Option<HandoffPlan>,
    #[serde(default)]
    pub(super) isolated_tmpdir: bool,
}

#[cfg(unix)]
pub(super) struct HandoffRuntime {
    pub(super) ticket: String,
    pub(super) socket_path: PathBuf,
    pub(super) started_at_ms: u64,
    pub(super) stdout_log: PathBuf,
    pub(super) stdout_offset: Arc<AtomicU64>,
    pub(super) stderr_log: PathBuf,
    pub(super) stderr_offset: Arc<AtomicU64>,
    pub(super) control_socket_ready: AtomicBool,
    pub(super) isolated_tmpdir: bool,
    pub(super) private_tmp_warned: AtomicBool,
    /// True while `spawn_adopted_monitor` is actively reading from the persistent
    /// Unix control socket (`managed.control_sock` holds its writer clone).
    pub(super) monitor_connected: Arc<AtomicBool>,
    /// Incremented and notified by `spawn_adopted_monitor` whenever `"pong\n"` arrives
    /// over the persistent control socket, so pings never open a second connection
    /// against the child's single-threaded control socket accept loop.
    pub(super) pong: Arc<(Mutex<u64>, Condvar)>,
}

#[cfg(unix)]
#[derive(Clone)]
struct PingTarget {
    socket_path: PathBuf,
    ticket: String,
    monitor_connected: Arc<AtomicBool>,
    pong: Arc<(Mutex<u64>, Condvar)>,
}

/// True when `path` is an absolute path with no `..` traversal that resides
/// outside systemd `PrivateTmp`-mounted directories (`/tmp` and `/var/tmp`).
#[cfg(unix)]
pub(crate) fn is_isolated_tmpdir_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    !path.starts_with("/tmp") && !path.starts_with("/var/tmp")
}

/// Inspect a Linux `/proc/<pid>/environ` NUL-delimited byte buffer and return
/// `true` iff `TMPDIR` is explicitly set to an isolated path outside `/tmp` and `/var/tmp`.
#[cfg(unix)]
pub(crate) fn parse_proc_environ_isolated_tmpdir(environ_bytes: &[u8]) -> bool {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    for entry in environ_bytes.split(|&b| b == 0) {
        if let Some(val) = entry.strip_prefix(b"TMPDIR=") {
            if val.is_empty() {
                return false;
            }
            return is_isolated_tmpdir_path(Path::new(OsStr::from_bytes(val)));
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn linux_pid_has_isolated_tmpdir(pid: u32) -> Option<bool> {
    let bytes = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(parse_proc_environ_isolated_tmpdir(&bytes))
}

#[cfg(unix)]
fn child_has_isolated_tmpdir(pid: u32, recorded: bool) -> bool {
    if recorded {
        return true;
    }
    #[cfg(target_os = "linux")]
    if let Some(actual) = linux_pid_has_isolated_tmpdir(pid) {
        return actual;
    }
    false
}

#[cfg(unix)]
pub(super) fn socket_path_for_ticket(instance_dir: &Path, ticket: &str) -> Option<PathBuf> {
    let prefix = ticket.get(..8).unwrap_or(ticket);
    let path = instance_dir.join(format!("ctl-{prefix}.sock"));
    // Linux/BSD sun_path limit is 108 bytes (104 on macOS); leave safe margin.
    (path.as_os_str().len() <= 100).then_some(path)
}

#[cfg(unix)]
pub(super) fn open_console_log(path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("open console log {}", path.display()))
}

#[cfg(unix)]
pub(super) fn spawn_log_tailer(
    path: PathBuf,
    stream_name: &'static str,
    hub: Arc<LogHub>,
    offset: Arc<AtomicU64>,
    exited: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    instance_id: &str,
) {
    use std::io::{Seek, SeekFrom};
    let name = format!("studio-tail-{stream_name}-{instance_id}");
    let _ = thread::Builder::new().name(name).spawn(move || {
        let Ok(mut file) = std::fs::File::open(&path) else {
            return;
        };
        let mut pos = offset.load(Ordering::Acquire);
        if let Ok(meta) = file.metadata() {
            if pos > meta.len() {
                pos = meta.len();
                offset.store(pos, Ordering::Release);
            }
        }
        let _ = file.seek(SeekFrom::Start(pos));
        let mut pending: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        let mut final_drain = false;
        loop {
            match file.read(&mut buf) {
                Ok(0) => {
                    if final_drain {
                        if !pending.is_empty() {
                            let text = String::from_utf8_lossy(&pending)
                                .trim_end_matches('\r')
                                .to_string();
                            offset.store(pos + pending.len() as u64, Ordering::Release);
                            hub.push(stream_name, text);
                        }
                        break;
                    }
                    if exited.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
                        final_drain = true;
                        continue;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    while let Some(nl) = pending.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = pending.drain(..=nl).collect();
                        pos += line_bytes.len() as u64;
                        offset.store(pos, Ordering::Release);
                        let trimmed = line_bytes
                            .strip_suffix(b"\n")
                            .unwrap_or(&line_bytes);
                        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
                        hub.push(stream_name, String::from_utf8_lossy(trimmed).into_owned());
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
}

#[cfg(unix)]
pub(super) fn connect_authenticated(
    socket_path: &Path,
    ticket: &str,
    timeout: Duration,
) -> anyhow::Result<std::os::unix::net::UnixStream> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path)
        .with_context(|| format!("connect control socket {}", socket_path.display()))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(format!("{DEPLOY_SOCKET_AUTH_PREFIX}{ticket}\n").as_bytes())?;
    stream.flush()?;

    let mut line = String::new();
    let mut reader = BufReader::new(&stream);
    reader.by_ref().take(128).read_line(&mut line)?;
    anyhow::ensure!(
        line == "ok\n",
        "control socket authentication rejected: {}",
        line.trim()
    );
    Ok(stream)
}

#[cfg(unix)]
pub(super) fn ping_control_socket(socket_path: &Path, ticket: &str) -> anyhow::Result<()> {
    use std::io::Write;
    let mut stream = connect_authenticated(socket_path, ticket, Duration::from_millis(1500))?;
    stream.write_all(b"ping\n")?;
    stream.flush()?;
    let mut line = String::new();
    BufReader::new(&stream).take(64).read_line(&mut line)?;
    anyhow::ensure!(line == "pong\n", "unexpected control ping reply: {}", line.trim());
    Ok(())
}

/// Ping a live managed child's Unix control socket without colliding with an
/// already-open persistent monitor connection.
///
/// The game server's `dmrun-deploy-sock` thread accepts one client at a time.
/// For freshly spawned children (`control_sock == None`), this opens a short-lived
/// authenticated ping connection. For already re-adopted children whose persistent
/// connection is actively read by `spawn_adopted_monitor`, this writes `ping\n`
/// on the existing `control_sock` and waits for `pong\n` via `target.pong`.
#[cfg(unix)]
fn ping_managed_child(managed: &ManagedChild, target: &PingTarget) -> anyhow::Result<()> {
    use std::io::Write;
    use std::net::Shutdown;

    let write_existing = {
        let mut sock_guard = managed.control_sock.lock().unwrap();
        if let Some(stream) = sock_guard.as_mut() {
            if target.monitor_connected.load(Ordering::Acquire) {
                let (ref lock, ref _cvar) = *target.pong;
                let before = *lock.lock().unwrap();
                let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
                let ok = stream.write_all(b"ping\n").is_ok() && stream.flush().is_ok();
                if ok {
                    Some(before)
                } else {
                    if let Some(stale) = sock_guard.take() {
                        let _ = stale.shutdown(Shutdown::Both);
                    }
                    target.monitor_connected.store(false, Ordering::Release);
                    target.pong.1.notify_all();
                    None
                }
            } else {
                // Close any stale unmonitored socket so the child's accept loop is free.
                if let Some(stale) = sock_guard.take() {
                    let _ = stale.shutdown(Shutdown::Both);
                }
                None
            }
        } else {
            None
        }
    };

    if let Some(before) = write_existing {
        let (ref lock, ref cvar) = *target.pong;
        let guard = lock.lock().unwrap();
        let (after, _) = cvar
            .wait_timeout_while(guard, Duration::from_millis(1500), |count| {
                *count == before && target.monitor_connected.load(Ordering::Acquire)
            })
            .unwrap();
        if *after > before {
            return Ok(());
        }
        drop(after);
        // Persistent connection timed out or dropped; shut it down so a fresh probe
        // can succeed if the child rebound its socket (e.g. after in-place reboot).
        if let Some(stale) = managed.control_sock.lock().unwrap().take() {
            let _ = stale.shutdown(Shutdown::Both);
        }
        target.monitor_connected.store(false, Ordering::Release);
        target.pong.1.notify_all();
    }

    ping_control_socket(&target.socket_path, &target.ticket)
}

#[cfg(unix)]
pub(super) fn adopt_control_socket(
    socket_path: &Path,
    ticket: &str,
    worktree: &Path,
) -> anyhow::Result<(std::os::unix::net::UnixStream, WorkspaceLock)> {
    use std::io::Write;
    let mut stream = connect_authenticated(socket_path, ticket, Duration::from_secs(3))?;
    stream.write_all(b"adopt\n")?;
    stream.flush()?;

    // Read the header line directly byte-by-byte (without BufReader buffering
    // ahead into the subsequent SCM_RIGHTS recvmsg payload!).
    let mut line = Vec::with_capacity(32);
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
        if byte[0] == b'\n' || line.len() >= 64 {
            break;
        }
    }
    anyhow::ensure!(
        line == b"workspace\n",
        "control socket did not offer workspace lock: {}",
        String::from_utf8_lossy(&line).trim()
    );
    let workspace = WorkspaceLock::recv_over_unix(&stream, worktree)
        .context("receive live workspace lock via SCM_RIGHTS")?;
    stream.set_read_timeout(None)?;
    Ok((stream, workspace))
}

#[cfg(unix)]
pub(super) fn send_socket_request(
    managed: &ManagedChild,
    message: dmrun_core::deployment::Request,
) -> anyhow::Result<()> {
    use std::io::Write;
    use std::net::Shutdown;
    let encoded = message.encode();
    {
        let mut sock_guard = managed.control_sock.lock().unwrap();
        if let Some(stream) = sock_guard.as_mut() {
            if stream.write_all(encoded.as_bytes()).is_ok() && stream.flush().is_ok() {
                return Ok(());
            }
            if let Some(stale) = sock_guard.take() {
                let _ = stale.shutdown(Shutdown::Both);
            }
        }
    }
    // Reconnect once using the generation's ticket (e.g. after an in-place world.Reboot exec).
    let (socket_path, ticket, monitor_connected, pong) = {
        let guard = managed.handoff.lock().unwrap();
        let Some(rt) = guard.as_ref() else {
            bail!("child has exited and has no control socket");
        };
        (
            rt.socket_path.clone(),
            rt.ticket.clone(),
            Arc::clone(&rt.monitor_connected),
            Arc::clone(&rt.pong),
        )
    };
    monitor_connected.store(false, Ordering::Release);
    pong.1.notify_all();
    let mut stream = connect_authenticated(&socket_path, &ticket, Duration::from_secs(2))?;
    stream
        .write_all(encoded.as_bytes())
        .context("write deployment request to control socket")?;
    stream.flush()?;
    // Consume the acknowledgement and close this temporary connection so we never
    // hold an unmonitored persistent client that would block `spawn_adopted_monitor`
    // or future handoff pings on the child's single-threaded accept loop.
    let mut ack = String::new();
    let _ = BufReader::new(&stream).take(64).read_line(&mut ack);
    Ok(())
}

#[cfg(unix)]
pub(super) fn send_socket_stop(managed: &ManagedChild) -> bool {
    use std::io::Write;
    use std::net::Shutdown;
    {
        let mut sock_guard = managed.control_sock.lock().unwrap();
        if let Some(stream) = sock_guard.as_mut() {
            if stream.write_all(b"stop\n").is_ok() && stream.flush().is_ok() {
                return true;
            }
            if let Some(stale) = sock_guard.take() {
                let _ = stale.shutdown(Shutdown::Both);
            }
        }
    }
    let creds = {
        let guard = managed.handoff.lock().unwrap();
        guard
            .as_ref()
            .map(|rt| (rt.socket_path.clone(), rt.ticket.clone()))
    };
    if let Some((socket_path, ticket)) = creds {
        if let Ok(mut stream) = connect_authenticated(&socket_path, &ticket, Duration::from_secs(1)) {
            let ok = stream.write_all(b"stop\n").is_ok() && stream.flush().is_ok();
            return ok;
        }
    }
    false
}

/// Non-blocking check for whether `pid` has exited.
/// Returns `None` while still alive, or `Some(exit_code)` once exited.
/// When `pid` is still a direct child (e.g. `exec()` self-replace), `waitpid`
/// reaps the zombie and recovers the exact exit code. When reparented to PID 1
/// (e.g. systemd restart), `kill(pid, 0) == ESRCH` detects process termination.
#[cfg(unix)]
pub(super) fn try_reap_pid(pid: u32) -> Option<Option<i32>> {
    let raw_pid = pid as libc::pid_t;
    if raw_pid <= 0 {
        return Some(None);
    }
    let mut status: libc::c_int = 0;
    let rc = unsafe { libc::waitpid(raw_pid, &mut status, libc::WNOHANG) };
    if rc == raw_pid {
        let code = if libc::WIFEXITED(status) {
            Some(libc::WEXITSTATUS(status))
        } else {
            None
        };
        return Some(code);
    }
    if rc == 0 {
        return None;
    }
    // ECHILD (reparented to init/systemd): probe liveness with kill(pid, 0).
    let krc = unsafe { libc::kill(raw_pid, 0) };
    if krc == 0 {
        return None;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EPERM) => None,
        Some(libc::ESRCH) => Some(None),
        _ => None,
    }
}

#[cfg(unix)]
fn write_handoff_manifest(path: &Path, manifest: &HandoffManifest) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(manifest)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

#[cfg(unix)]
fn parse_drained_event(line: &str) -> Option<(u64, u64)> {
    let mut parts = line.split_ascii_whitespace();
    if parts.next()? != "drained" {
        return None;
    }
    let epoch = parts.next()?.parse::<u64>().ok()?;
    let plan = parts.next()?.parse::<u64>().ok()?;
    (parts.next().is_none() && epoch > 0 && plan > 0).then_some((epoch, plan))
}

#[cfg(unix)]
fn spawn_adopted_monitor(
    sup: Arc<Supervisor>,
    id_owned: String,
    managed: Arc<ManagedChild>,
    hub_watch: Arc<LogHub>,
    initial_stream: std::os::unix::net::UnixStream,
    monitor_connected: Arc<AtomicBool>,
    pong: Arc<(Mutex<u64>, Condvar)>,
) {
    let pid = managed.pid;
    let _ = thread::Builder::new()
        .name(format!("studio-watch-adopted-{id_owned}"))
        .spawn(move || {
            let mut stream = initial_stream;
            let mut drained_plan: Option<u64> = None;
            let exit_code = 'monitor: loop {
                let mut reader = BufReader::new(&stream);
                loop {
                    let mut line = String::new();
                    match reader.by_ref().take(256).read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if line == "pong\n" {
                                let (ref lock, ref cvar) = *pong;
                                let mut count = lock.lock().unwrap();
                                *count = count.wrapping_add(1);
                                cvar.notify_all();
                            } else if let Some((_epoch, plan)) = parse_drained_event(&line) {
                                drained_plan = Some(plan);
                            }
                        }
                    }
                }
                monitor_connected.store(false, Ordering::Release);
                pong.1.notify_all();
                if managed.exited.load(Ordering::Acquire)
                    || managed.stop_requested.load(Ordering::Acquire)
                    || sup.shutdown.load(Ordering::Acquire)
                {
                    return;
                }
                *managed.control_sock.lock().unwrap() = None;
                if drained_plan.is_some() {
                    // Server authoritatively reported DRAINED right before exit(75).
                    // Wait for PID exit so port & world lease have cleared.
                    let deadline = Instant::now() + Duration::from_secs(15);
                    while Instant::now() < deadline {
                        if let Some(reaped) = try_reap_pid(pid) {
                            break 'monitor reaped.or(Some(DRAINED));
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                    break 'monitor Some(DRAINED);
                }
                if let Some(reaped) = try_reap_pid(pid) {
                    break 'monitor reaped;
                }
                // Process is still alive (e.g. in-place Linux `world.Reboot()` exec):
                // wait briefly for it to rebind its control socket and reconnect.
                let creds = {
                    let guard = managed.handoff.lock().unwrap();
                    guard
                        .as_ref()
                        .map(|rt| (rt.socket_path.clone(), rt.ticket.clone()))
                };
                let Some((socket_path, ticket)) = creds else {
                    break 'monitor None;
                };
                let reconnect_deadline = Instant::now() + Duration::from_secs(10);
                let mut reconnected = None;
                while Instant::now() < reconnect_deadline {
                    if managed.exited.load(Ordering::Acquire)
                        || managed.stop_requested.load(Ordering::Acquire)
                        || sup.shutdown.load(Ordering::Acquire)
                    {
                        return;
                    }
                    if let Some(reaped) = try_reap_pid(pid) {
                        break 'monitor reaped;
                    }
                    if let Ok(new_stream) =
                        connect_authenticated(&socket_path, &ticket, Duration::from_secs(1))
                    {
                        let _ = new_stream.set_read_timeout(None);
                        if let Ok(writer) = new_stream.try_clone() {
                            *managed.control_sock.lock().unwrap() = Some(writer);
                            monitor_connected.store(true, Ordering::Release);
                            reconnected = Some(new_stream);
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                if let Some(next_stream) = reconnected {
                    stream = next_stream;
                    continue 'monitor;
                }
                // Still alive without rebinding control socket; fall back to PID poll.
                loop {
                    if managed.exited.load(Ordering::Acquire)
                        || managed.stop_requested.load(Ordering::Acquire)
                        || sup.shutdown.load(Ordering::Acquire)
                    {
                        return;
                    }
                    if let Some(reaped) = try_reap_pid(pid) {
                        break 'monitor reaped;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            };

            monitor_connected.store(false, Ordering::Release);
            pong.1.notify_all();
            managed.exited.store(true, Ordering::Release);
            *managed.control_sock.lock().unwrap() = None;
            if let Some(rt) = managed.handoff.lock().unwrap().as_ref() {
                let _ = std::fs::remove_file(&rt.socket_path);
            }
            sup.handle_child_exit(&id_owned, &managed, &hub_watch, exit_code, None);
        });
}

impl Supervisor {
    /// Single-source-of-truth check of all static preconditions required to hand
    /// off `managed` across a zero-downtime Studio self-replacement.
    #[cfg(unix)]
    fn check_child_handoff_eligible(
        &self,
        id: &str,
        managed: &ManagedChild,
        private_tmp: bool,
        emit_private_tmp_warning: bool,
    ) -> Result<(Option<HandoffPlan>, PingTarget, bool), String> {
        if !managed.accepted.load(Ordering::Acquire) {
            return Err(format!("instance '{id}' is still verifying startup"));
        }
        if !managed.is_alive() {
            return Err(format!("instance '{id}' is no longer running"));
        }
        let Some(rec) = self.store.get(id) else {
            return Err(format!("instance '{id}' record missing"));
        };
        let phase = rec.runtime.deployment.phase.as_str();
        if matches!(
            phase,
            "draining" | "verifying" | "opening" | "switching" | "recovering"
        ) {
            return Err(format!(
                "instance '{id}' is mid-cutover (deployment phase '{phase}')"
            ));
        }
        // Allow a waiting round-end / idle deployment plan to be carried across
        // Studio hot-restart, while blocking active drains or mismatched state.
        let pending_plan = {
            let plan_guard = managed.plan.lock().unwrap();
            match plan_guard.as_ref() {
                None => {
                    if rec.runtime.pending_deploy {
                        return Err(format!(
                            "instance '{id}' has pending_deploy without a handoffable plan"
                        ));
                    }
                    None
                }
                Some(plan) => {
                    if !plan.can_handoff_while_waiting() {
                        return Err(format!(
                            "instance '{id}' already dispatched an active deployment drain"
                        ));
                    }
                    if phase != "waiting" || !rec.runtime.pending_deploy {
                        return Err(format!(
                            "instance '{id}' plan state is not waiting (phase='{phase}', pending_deploy={})",
                            rec.runtime.pending_deploy
                        ));
                    }
                    Some(HandoffPlan {
                        id: plan.id,
                        binary_path: plan.binary.path.clone(),
                        binary_sha256: plan.binary.sha256.clone(),
                        checkout: plan.checkout.clone(),
                        live: plan.live.clone(),
                        round_end_armed: plan.round_end_armed,
                    })
                }
            }
        };

        let mut warn_msg = None;
        let target_res = {
            let guard = managed.handoff.lock().unwrap();
            match guard.as_ref() {
                None => Err(format!(
                    "instance '{id}' (pid={}) has no Unix control socket handoff runtime",
                    managed.pid
                )),
                Some(rt) => {
                    if !rt.control_socket_ready.load(Ordering::Acquire) {
                        Err(format!(
                            "instance '{id}' (pid={}) control socket is not yet confirmed ready",
                            managed.pid
                        ))
                    } else if !rt.socket_path.exists() {
                        Err(format!(
                            "instance '{id}' (pid={}) control socket {} does not exist",
                            managed.pid,
                            rt.socket_path.display()
                        ))
                    } else {
                        let isolated_tmpdir =
                            child_has_isolated_tmpdir(managed.pid, rt.isolated_tmpdir);
                        if private_tmp && !isolated_tmpdir {
                            if emit_private_tmp_warning
                                && !rt.private_tmp_warned.swap(true, Ordering::AcqRel)
                            {
                                warn_msg = Some(format!(
                                    "deferring zero-downtime Studio handoff for '{id}' (pid={}): Studio is running under systemd PrivateTmp=true while this child was started without an isolated TMPDIR outside /tmp; waiting for round end so child /tmp is not stranded",
                                    managed.pid
                                ));
                            }
                            Err(format!(
                                "instance '{id}' (pid={}) lacks isolated TMPDIR outside /tmp under systemd PrivateTmp=true",
                                managed.pid
                            ))
                        } else {
                            Ok((
                                PingTarget {
                                    socket_path: rt.socket_path.clone(),
                                    ticket: rt.ticket.clone(),
                                    monitor_connected: Arc::clone(&rt.monitor_connected),
                                    pong: Arc::clone(&rt.pong),
                                },
                                isolated_tmpdir,
                            ))
                        }
                    }
                }
            }
        };
        if let Some(msg) = warn_msg {
            eprintln!("[studio] {msg}");
            self.push_studio_log(id, msg);
        }
        let (target, isolated_tmpdir) = target_res?;
        if self.store.handoff_path(id).is_err() {
            return Err(format!("instance '{id}' handoff manifest path unavailable"));
        }
        Ok((pending_plan, target, isolated_tmpdir))
    }

    /// True when every currently running managed child supports zero-downtime
    /// Unix socket handoff across Studio self-replacement (accepted, not
    /// mid-cutover, verified `control_socket: true`, and isolated `TMPDIR`
    /// whenever Studio runs under systemd `PrivateTmp=true`).
    pub fn all_managed_children_handoff_ready(&self) -> bool {
        self.all_managed_children_handoff_ready_for_private_tmp(
            crate::self_update::running_under_systemd_private_tmp(),
        )
    }

    pub fn all_managed_children_handoff_ready_for_private_tmp(&self, private_tmp: bool) -> bool {
        #[cfg(not(unix))]
        {
            let _ = private_tmp;
            return false;
        }
        #[cfg(unix)]
        {
            let entries: Vec<(String, Arc<ManagedChild>)> = self
                .processes
                .lock()
                .unwrap()
                .iter()
                .map(|(id, m)| (id.clone(), Arc::clone(m)))
                .collect();
            if entries.is_empty() {
                return true;
            }
            for (id, managed) in entries {
                if self
                    .check_child_handoff_eligible(&id, &managed, private_tmp, true)
                    .is_err()
                {
                    return false;
                }
            }
            true
        }
    }

    /// Active preflight check run right before arming or executing automatic
    /// Studio self-replacement: verifies EVERY running managed child satisfies
    /// all `try_handoff_locked` preconditions AND responds live to a control
    /// socket `ping` (without racing an in-progress deployment lock).
    pub fn verify_managed_children_handoff_ready(&self) -> Result<(), String> {
        self.verify_managed_children_handoff_ready_for_private_tmp(
            crate::self_update::running_under_systemd_private_tmp(),
        )
    }

    pub fn verify_managed_children_handoff_ready_for_private_tmp(
        &self,
        private_tmp: bool,
    ) -> Result<(), String> {
        #[cfg(not(unix))]
        {
            let _ = private_tmp;
            if self.managed_child_count() > 0 {
                return Err("zero-downtime child handoff is only supported on Unix".into());
            }
            return Ok(());
        }
        #[cfg(unix)]
        {
            let ids: Vec<String> = self.processes.lock().unwrap().keys().cloned().collect();
            if ids.is_empty() {
                return Ok(());
            }
            for id in ids {
                let lock = self.deployment_lock(&id);
                let Ok(_guard) = lock.try_lock() else {
                    return Err(format!(
                        "instance '{id}' has an active deployment operation"
                    ));
                };
                let Some(managed) = self.processes.lock().unwrap().get(&id).cloned() else {
                    continue;
                };
                let (_, target, _) =
                    self.check_child_handoff_eligible(&id, &managed, private_tmp, true)?;
                if let Err(err) = ping_managed_child(&managed, &target) {
                    return Err(format!(
                        "instance '{id}' (pid={}) failed live handoff ping: {err:#}",
                        managed.pid
                    ));
                }
            }
            Ok(())
        }
    }

    /// Hand off all eligible managed children for zero-downtime Studio
    /// self-replacement, stopping only any children that cannot be handed off.
    /// Returns the number of live children preserved across the restart.
    pub fn handoff_all_for_restart(&self) -> usize {
        #[cfg(not(unix))]
        {
            self.stop_all();
            return 0;
        }
        #[cfg(unix)]
        {
            let ids: Vec<String> = self.processes.lock().unwrap().keys().cloned().collect();
            let mut handed_off = 0usize;
            for id in ids {
                let lock = self.deployment_lock(&id);
                let _guard = lock.lock().unwrap();
                if self.try_handoff_locked(&id) {
                    handed_off += 1;
                } else {
                    let _ = self.stop_locked(&id);
                }
            }
            handed_off
        }
    }

    #[cfg(unix)]
    fn try_handoff_locked(&self, id: &str) -> bool {
        let managed = { self.processes.lock().unwrap().get(id).cloned() };
        let Some(managed) = managed else {
            return false;
        };
        let private_tmp = crate::self_update::running_under_systemd_private_tmp();
        let (pending_plan, target, isolated_tmpdir) =
            match self.check_child_handoff_eligible(id, &managed, private_tmp, false) {
                Ok(ok) => ok,
                Err(reason) => {
                    let msg = format!(
                        "skipping zero-downtime live handoff for '{id}' (pid={}): {reason}; falling back to graceful stop",
                        managed.pid
                    );
                    eprintln!("[studio] {msg}");
                    self.push_studio_log(id, msg);
                    return false;
                }
            };

        let mut ping_res = ping_managed_child(&managed, &target);
        if ping_res.is_err() {
            thread::sleep(Duration::from_millis(100));
            ping_res = ping_managed_child(&managed, &target);
        }
        if let Err(err) = ping_res {
            self.push_studio_log(
                id,
                format!("live handoff ping failed; falling back to graceful stop: {err:#}"),
            );
            return false;
        }

        let manifest = {
            let guard = managed.handoff.lock().unwrap();
            let Some(rt) = guard.as_ref() else {
                return false;
            };
            HandoffManifest {
                version: HANDOFF_VERSION,
                instance_id: id.to_string(),
                pid: managed.pid,
                ticket: rt.ticket.clone(),
                socket_path: rt.socket_path.clone(),
                binary_path: managed.binary.path.clone(),
                binary_sha256: managed.binary.sha256.clone(),
                started_at_ms: rt.started_at_ms,
                stdout_log: rt.stdout_log.clone(),
                stdout_offset: rt.stdout_offset.load(Ordering::Acquire),
                stderr_log: rt.stderr_log.clone(),
                stderr_offset: rt.stderr_offset.load(Ordering::Acquire),
                pending_plan,
                isolated_tmpdir,
            }
        };
        let Ok(handoff_path) = self.store.handoff_path(id) else {
            return false;
        };
        if let Err(err) = write_handoff_manifest(&handoff_path, &manifest) {
            self.push_studio_log(
                id,
                format!("failed to write handoff manifest; falling back to stop: {err:#}"),
            );
            return false;
        }

        // Detach cleanly WITHOUT signalling or killing the live game process:
        // 1. Mark stop_requested & exited so our local monitor/tailer threads exit
        //    without mutating Store or removing the socket/workspace.
        // 2. Remove from `self.processes`, shut down & drop our control socket so
        //    both `spawn_adopted_monitor` and the child's single-threaded control
        //    socket accept loop unblock immediately for the replacement Studio,
        //    and drop our Rust `Child` handle (dropping `Child` on Unix does NOT kill it!).
        // 3. Drop our `Arc<WorkspaceLock>` whose `passed == true` closes our fds
        //    without `flock(LOCK_UN)`, leaving the live child holding the flock!
        managed.stop_requested.store(true, Ordering::Release);
        managed.exited.store(true, Ordering::Release);
        target.monitor_connected.store(false, Ordering::Release);
        target.pong.1.notify_all();
        self.processes.lock().unwrap().remove(id);
        if let Some(stream) = managed.control_sock.lock().unwrap().take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        let _detached_child = managed.child.lock().unwrap().take();
        let _detached_ws = managed.workspace.lock().unwrap().take();
        eprintln!(
            "[studio] handed off live instance '{}' (pid={}) for zero-downtime Studio restart",
            id, managed.pid
        );
        true
    }

    /// Re-adopt any live managed children preserved across a Studio hot-restart.
    /// Must run on boot BEFORE `start_auto_start_instances()`.
    pub fn adopt_handed_off_children(self: &Arc<Self>) -> usize {
        #[cfg(not(unix))]
        {
            return 0;
        }
        #[cfg(unix)]
        {
            let mut adopted = 0usize;
            for rec in self.store.list_records() {
                if rec.config.external_managed {
                    continue;
                }
                let id = rec.config.id.clone();
                let Ok(handoff_path) = self.store.handoff_path(&id) else {
                    continue;
                };
                if !handoff_path
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file())
                {
                    continue;
                }
                let raw = std::fs::read(&handoff_path);
                let _ = std::fs::remove_file(&handoff_path);
                let attempt = raw
                    .map_err(anyhow::Error::from)
                    .and_then(|bytes| {
                        serde_json::from_slice::<HandoffManifest>(&bytes)
                            .context("parse handoff manifest")
                    })
                    .and_then(|manifest| self.adopt_one_locked(&rec, manifest));
                match attempt {
                    Ok(pid) => {
                        adopted += 1;
                        eprintln!(
                            "[studio] re-adopted live instance '{id}' (pid={pid}) after zero-downtime Studio restart"
                        );
                    }
                    Err(err) => {
                        eprintln!(
                            "[studio] failed to re-adopt handed-off instance '{id}': {err:#}"
                        );
                        self.push_studio_log(
                            &id,
                            format!("handoff re-adoption failed: {err:#}"),
                        );
                        // Fail-closed: if the old world lease is still held by an
                        // unreachable child, restore the exact orphaned/interrupted
                        // guard that `Store::open()` skipped for this handoff.
                        if self.store.reserve_world(&rec.config, None).is_err() {
                            let _ = self.store.mutate_record(&id, true, |r| {
                                r.runtime.state = "orphaned".into();
                                r.runtime.pending_deploy = false;
                                r.runtime
                                    .deployment
                                    .transition("interrupted", Some("world_lease_held"));
                            });
                        } else if rec.runtime.deployment.phase == "waiting" {
                            // The handed-off child already exited cleanly (`.world.lock`
                            // is free) while only `waiting` for idle/round end — never
                            // mid-cutover. Clear the stale waiting plan so `auto_start`
                            // can boot cleanly on the active binary.
                            let _ = self.store.mutate_record(&id, true, |r| {
                                r.runtime.pending_deploy = false;
                                r.runtime.deployment.plan = None;
                                r.runtime.deployment.candidate_sha256 = None;
                                r.runtime.deployment.candidate_commit = None;
                                r.runtime.deployment.base_commit = None;
                                r.runtime.deployment.transition("cancelled", None);
                            });
                        } else if rec.runtime.pending_deploy
                            || matches!(
                                rec.runtime.deployment.phase.as_str(),
                                "draining" | "verifying" | "opening" | "switching" | "recovering"
                            )
                        {
                            let _ = self.store.mutate_record(&id, true, |r| {
                                r.runtime.pending_deploy = false;
                                r.runtime
                                    .deployment
                                    .transition("interrupted", Some("supervisor_changed"));
                            });
                        }
                    }
                }
            }
            adopted
        }
    }

    #[cfg(unix)]
    fn adopt_one_locked(
        self: &Arc<Self>,
        rec: &InstanceRecord,
        manifest: HandoffManifest,
    ) -> anyhow::Result<u32> {
        let id = &rec.config.id;
        anyhow::ensure!(
            manifest.version == HANDOFF_VERSION && manifest.instance_id == *id,
            "handoff manifest mismatch"
        );
        anyhow::ensure!(
            manifest.pid > 0 && try_reap_pid(manifest.pid).is_none(),
            "handed-off process pid={} is no longer running",
            manifest.pid
        );
        let inst_dir = self.store.instance_dir(id)?;
        anyhow::ensure!(
            manifest.socket_path.parent() == Some(inst_dir.as_path())
                && manifest.stdout_log.parent() == Some(inst_dir.as_path())
                && manifest.stderr_log.parent() == Some(inst_dir.as_path()),
            "handoff paths escape Studio instance directory"
        );
        let worktree = self.store.resolve_worktree_dir(&rec.config);

        // Verify live `/healthz` matches the exact PID and deployment protocol
        // (unless the world is momentarily between ticks; retry briefly).
        let base = instance_http_base(&rec.config);
        let agent = ureq::AgentBuilder::new()
            .try_proxy_from_env(false)
            .redirects(0)
            .timeout(Duration::from_millis(800))
            .build();
        let mut health_ok = false;
        for _ in 0..3 {
            if let Some(h) = get_json_opt(&agent, &format!("{base}/healthz")) {
                if h["pid"].as_u64() == Some(u64::from(manifest.pid))
                    && h["deployment"]["protocol"] == PROTOCOL
                    && h["deployment"]["holding"] == false
                {
                    health_ok = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(120));
        }
        anyhow::ensure!(
            health_ok,
            "could not verify /healthz for handed-off pid={} on {}",
            manifest.pid,
            base
        );

        let (stream, workspace) =
            adopt_control_socket(&manifest.socket_path, &manifest.ticket, &worktree)?;
        let reader_stream = stream.try_clone().context("clone control socket reader")?;

        let binary = match Binary::pin(&manifest.binary_path) {
            Ok(pinned) if pinned.sha256.eq_ignore_ascii_case(&manifest.binary_sha256) => pinned,
            _ => Binary {
                path: manifest.binary_path.clone(),
                sha256: manifest.binary_sha256.clone(),
            },
        };

        let restored_plan = manifest.pending_plan.and_then(|hp| {
            let pinned = Binary::pin(&hp.binary_path).ok()?;
            if !pinned.sha256.eq_ignore_ascii_case(&hp.binary_sha256) {
                return None;
            }
            Some(Plan {
                id: hp.id,
                binary: pinned,
                checkout: hp.checkout,
                live: hp.live,
                layout: crate::operator::git::Layout::of(&rec.config),
                sent: None,
                round_end_armed: hp.round_end_armed,
            })
        });
        let has_restored_plan = restored_plan.is_some();

        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let stop_requested = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let stdout_offset = Arc::new(AtomicU64::new(manifest.stdout_offset));
        let stderr_offset = Arc::new(AtomicU64::new(manifest.stderr_offset));
        let monitor_connected = Arc::new(AtomicBool::new(true));
        let pong = Arc::new((Mutex::new(0u64), Condvar::new()));

        let managed = Arc::new(ManagedChild {
            generation,
            pid: manifest.pid,
            stop_requested,
            exited: Arc::clone(&exited),
            child: Arc::new(Mutex::new(None)),
            binary: binary.clone(),
            workspace: Mutex::new(Some(Arc::new(workspace))),
            plan: Mutex::new(restored_plan),
            polling: Mutex::default(),
            accepted: AtomicBool::new(true),
            ever_ready: AtomicBool::new(true),
            lkg_recorded: AtomicBool::new(true),
            handoff: Mutex::new(Some(HandoffRuntime {
                ticket: manifest.ticket,
                socket_path: manifest.socket_path,
                started_at_ms: manifest.started_at_ms,
                stdout_log: manifest.stdout_log.clone(),
                stdout_offset: Arc::clone(&stdout_offset),
                stderr_log: manifest.stderr_log.clone(),
                stderr_offset: Arc::clone(&stderr_offset),
                control_socket_ready: AtomicBool::new(true),
                isolated_tmpdir: child_has_isolated_tmpdir(manifest.pid, manifest.isolated_tmpdir),
                private_tmp_warned: AtomicBool::new(false),
                monitor_connected: Arc::clone(&monitor_connected),
                pong: Arc::clone(&pong),
            })),
            control_sock: Mutex::new(Some(stream)),
        });

        self.processes
            .lock()
            .unwrap()
            .insert(id.clone(), Arc::clone(&managed));

        let tele = poll_instance_telemetry(&agent, &base, Some(manifest.pid));
        let persist_deployment_change = !has_restored_plan
            && (rec.runtime.pending_deploy || rec.runtime.deployment.phase == "waiting");
        self.store.mutate_record(id, persist_deployment_change, |r| {
            r.runtime.state = "running".to_string();
            r.runtime.pid = Some(manifest.pid);
            r.runtime.started_at_ms = Some(manifest.started_at_ms);
            r.runtime.deployment.active_sha256 = Some(binary.sha256.clone());
            if has_restored_plan {
                r.runtime.pending_deploy = true;
                if r.runtime.deployment.phase != "waiting" {
                    r.runtime.deployment.transition("waiting", None);
                }
            } else if r.runtime.pending_deploy || r.runtime.deployment.phase == "waiting" {
                r.runtime.pending_deploy = false;
                r.runtime.deployment.transition("active", None);
            }
            r.runtime.telemetry = tele;
        })?;

        let hub = self.log_hub(id);
        hub.push(
            "studio",
            format!(
                "re-adopted live {} (pid={}) across zero-downtime Studio restart",
                id, manifest.pid
            ),
        );
        spawn_log_tailer(
            manifest.stdout_log,
            "stdout",
            Arc::clone(&hub),
            stdout_offset,
            Arc::clone(&exited),
            Arc::clone(&self.shutdown),
            id,
        );
        spawn_log_tailer(
            manifest.stderr_log,
            "stderr",
            Arc::clone(&hub),
            stderr_offset,
            exited,
            Arc::clone(&self.shutdown),
            id,
        );
        spawn_adopted_monitor(
            Arc::clone(self),
            id.clone(),
            managed,
            hub,
            reader_stream,
            monitor_connected,
            pong,
        );
        Ok(manifest.pid)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::live_mapping::LiveMappingManager;
    use crate::operator::store::CreateInstanceRequest;
    use crate::operator::OperatorManager;
    use crate::preview::Worlds;
    use crate::self_update::{SelfUpdateConfig, SelfUpdater};
    use std::os::unix::fs::PermissionsExt;

    /// Tiny standalone mock game process written as a Python3 helper so it runs
    /// identically as an external binary under `Supervisor::start()` without
    /// depending on test-runner flag forwarding.
    fn write_mock_handoff_world_script(path: &Path) {
        let script = r#"#!/usr/bin/env python3
import array, fcntl, http.server, json, os, signal, socket, sys, threading, time

lease_path = os.environ["DMRUN_STUDIO_WORLD_LEASE"]
ticket = os.environ["DMRUN_STUDIO_WORLD_TICKET"]
sock_path = os.environ["DMRUN_DEPLOY_SOCKET"]
ws_fds = [int(x) for x in os.environ.get("DMRUN_STUDIO_WORKSPACE_FDS", "").split(",") if x]

# Hold shared flock on .world.lock like real dmrun does.
lease_f = open(lease_path, "r")
fcntl.flock(lease_f.fileno(), fcntl.LOCK_SH | fcntl.LOCK_NB)
assert lease_f.read().strip() == ticket

port = 0
for i, a in enumerate(sys.argv):
    if a in ("--http", "--http-port", "--port") and i + 1 < len(sys.argv):
        port = int(sys.argv[i + 1])

stop_evt = threading.Event()
exit_code = [0]
received_req = []

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def _json(self, obj):
        body = json.dumps(obj).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        if self.path == "/healthz":
            self._json({
                "status": "ok",
                "pid": os.getpid(),
                "boot": 777,
                "uptime_secs": 12.0,
                "deployment": {
                    "protocol": "dmrun-deploy-v1",
                    "epoch": 55,
                    "serial": 1,
                    "idle": False,
                    "holding": False,
                    "control_socket": True,
                    "save_warnings": 0,
                    "runtime_errors": 0,
                },
            })
        elif self.path == "/readyz":
            self._json({"ready": True, "phase": "ready", "players": 12, "tick": 99, "tick_lag_ms": 1.0})
        elif self.path == "/status":
            self._json({"name": "HandoffStation", "players": 12, "boot": 777, "admission_open": True})
        else:
            self.send_response(404)
            self.end_headers()

httpd = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
threading.Thread(target=httpd.serve_forever, daemon=True).start()

if os.path.exists(sock_path):
    os.unlink(sock_path)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
os.chmod(sock_path, 0o600)
srv.listen(4)
srv.settimeout(0.2)

def sock_loop():
    while not stop_evt.is_set():
        try:
            conn, _ = srv.accept()
        except socket.timeout:
            continue
        except OSError:
            break
        try:
            conn.settimeout(2.0)
            f = conn.makefile("rwb", buffering=0)
            auth = f.readline().decode("utf-8", "replace")
            if auth != f"auth {ticket}\n":
                conn.sendall(b"err unauthorized\n")
                conn.close()
                continue
            conn.sendall(b"ok\n")
            conn.settimeout(0.2)
            buf = b""
            while not stop_evt.is_set():
                try:
                    chunk = conn.recv(256)
                except socket.timeout:
                    continue
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    raw, buf = buf.split(b"\n", 1)
                    line = raw.decode("utf-8", "replace") + "\n"
                    if line == "ping\n":
                        conn.sendall(b"pong\n")
                    elif line == "adopt\n":
                        conn.sendall(b"workspace\n")
                        if ws_fds:
                            conn.sendmsg([b"W"], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", ws_fds))])
                        else:
                            conn.sendall(b"N")
                    elif line == "stop\n":
                        conn.sendall(b"stopping\n")
                        stop_evt.set()
                        break
                    elif line.startswith("dmrun-deploy-v1 "):
                        received_req.append(line.strip())
                        conn.sendall(b"accepted\n")
                        if " drain " in line:
                            parts = line.split()
                            conn.sendall(f"drained {parts[2]} {parts[5]}\n".encode())
                            exit_code[0] = 75
                            stop_evt.set()
                            break
        finally:
            try:
                conn.close()
            except Exception:
                pass

threading.Thread(target=sock_loop, daemon=True).start()

def handle_sigterm(signum, frame):
    stop_evt.set()

signal.signal(signal.SIGTERM, handle_sigterm)

print("before-handoff stdout", flush=True)
print("before-handoff stderr", file=sys.stderr, flush=True)

# Emit a periodic line while running so Studio #2 verifies live log continuity.
counter = 0
while not stop_evt.is_set():
    time.sleep(0.1)
    counter += 1
    if counter % 5 == 0:
        print(f"heartbeat-{counter}", flush=True)

httpd.shutdown()
try:
    srv.close()
    if os.path.exists(sock_path):
        os.unlink(sock_path)
except Exception:
    pass
sys.exit(exit_code[0])
"#;
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn zero_downtime_studio_hot_restart_preserves_live_game_and_re_adopts_full_control() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("studio-data");
        let worktree = dir.path().join("world");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("game.dme"), "// mock").unwrap();
        let mock_bin = dir.path().join("mock-dmrun");
        write_mock_handoff_world_script(&mock_bin);

        // Pick an ephemeral loopback port for the mock world HTTP server.
        let probe_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe_sock.local_addr().unwrap().port();
        drop(probe_sock);

        // --- Studio #1 boots and starts the live managed game ---
        let shutdown1 = Arc::new(AtomicBool::new(false));
        let op1 = OperatorManager::new(
            data_dir.clone(),
            Some(mock_bin.clone()),
            Arc::clone(&shutdown1),
            false,
        )
        .unwrap();
        op1.store
            .create(CreateInstanceRequest {
                id: Some("live".into()),
                name: "Live Game".into(),
                worktree_dir: Some(worktree.display().to_string()),
                dme_path: Some("game.dme".into()),
                http_port: Some(port),
                bind_addr: Some("127.0.0.1".into()),
                auto_start: Some(true),
                auto_restart: Some(true),
                ..Default::default()
            })
            .unwrap();
        let pid = op1.supervisor.start("live").unwrap();

        // Wait for mock world to report ready + control_socket: true (with 12 players online!).
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            op1.supervisor.poll_telemetry_tick();
            if op1.all_managed_children_handoff_ready() {
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
        assert!(
            op1.all_managed_children_handoff_ready(),
            "live child should report control_socket: true and be handoff-ready"
        );
        // Verify initial stdout/stderr logs landed with exact stream names.
        let logs1 = op1.supervisor.log_hub("live").snapshot(50, 0);
        assert!(logs1.iter().any(|l| l.stream == "stdout" && l.text.contains("before-handoff stdout")));
        assert!(logs1.iter().any(|l| l.stream == "stderr" && l.text.contains("before-handoff stderr")));

        // Verify SelfUpdater allows zero-downtime hot-restart even with 12 players online
        // when preserve_children_on_restart is enabled (and blocks when disabled!).
        let live_mapping = LiveMappingManager::new();
        let worlds = Worlds::default();
        let su_preserve = SelfUpdater::with_target_and_fp(
            SelfUpdateConfig {
                reboot_exit_code: Some(75),
                preserve_children_on_restart: Some(true),
                ..Default::default()
            },
            None,
            None,
        );
        assert!(su_preserve.can_preserve_children_now(&op1));
        assert!(
            su_preserve
                .busy_reasons(&op1, &live_mapping, &worlds, false)
                .is_empty(),
            "busy_reasons should be empty when preserve_children is ready: {:?}",
            su_preserve.busy_reasons(&op1, &live_mapping, &worlds, false)
        );
        let su_no_preserve = SelfUpdater::with_target_and_fp(
            SelfUpdateConfig {
                reboot_exit_code: Some(75),
                preserve_children_on_restart: Some(false),
                ..Default::default()
            },
            None,
            None,
        );
        assert!(su_no_preserve
            .busy_reasons(&op1, &live_mapping, &worlds, false)
            .contains(&"managed_players_online"));

        // Also verify that an armed waiting round-end engine upgrade plan
        // (`phase == "waiting"`, `round_end_armed == true`, `sent == None`) does NOT
        // block zero-downtime Studio hot-restart and is restored intact by Studio #2!
        {
            let managed1 = op1.supervisor.processes.lock().unwrap().get("live").cloned().unwrap();
            let candidate_bin = Binary::pin(&mock_bin).unwrap();
            *managed1.plan.lock().unwrap() = Some(Plan {
                id: 987654,
                binary: candidate_bin,
                checkout: None,
                live: worktree.canonicalize().unwrap(),
                layout: crate::operator::git::Layout::default(),
                sent: None,
                round_end_armed: true,
            });
            op1.store
                .mutate_record("live", true, |r| {
                    r.runtime.pending_deploy = true;
                    r.runtime.deployment.plan = Some(987654);
                    r.runtime.deployment.transition("waiting", None);
                })
                .unwrap();
        }
        assert!(
            op1.all_managed_children_handoff_ready(),
            "waiting round-end deploy plan must not block Studio hot-restart"
        );
        assert!(su_preserve
            .busy_reasons(&op1, &live_mapping, &worlds, false)
            .is_empty());

        // --- Studio #1 hands off live child + waiting plan and exits cleanly ---
        let handed_off = op1.handoff_and_join();
        assert_eq!(handed_off, 1);
        drop(op1);

        // Live game process MUST STILL BE RUNNING with the exact same PID while Studio is down!
        assert!(
            try_reap_pid(pid).is_none(),
            "live child pid={pid} must stay alive while Studio restarts"
        );
        // Workspace flock is still held exclusively by the live child!
        assert!(dmrun_core::deployment::lock_workspace(&worktree).is_err());

        // --- Studio #2 boots and re-adopts the running game + waiting plan with zero disruption ---
        let shutdown2 = Arc::new(AtomicBool::new(false));
        let op2 = OperatorManager::new(
            data_dir.clone(),
            Some(mock_bin.clone()),
            Arc::clone(&shutdown2),
            false,
        )
        .unwrap();
        let adopted = op2.supervisor.adopt_handed_off_children();
        assert_eq!(adopted, 1, "Studio #2 must re-adopt the live game");
        assert!(op2.is_running("live"));
        let rec2 = op2.store.get("live").unwrap();
        assert_eq!(rec2.runtime.state, "running");
        assert_eq!(rec2.runtime.pid, Some(pid));
        assert_eq!(rec2.runtime.pending_deploy, true);
        assert_eq!(rec2.runtime.deployment.phase, "waiting");
        {
            let managed2 = op2.supervisor.processes.lock().unwrap().get("live").cloned().unwrap();
            let restored = managed2.plan.lock().unwrap();
            assert_eq!(restored.as_ref().map(|p| (p.id, p.round_end_armed)), Some((987654, true)));
        }

        // WorkspaceLock was received via SCM_RIGHTS so `live_workspace()` works immediately!
        let ws = op2.supervisor.live_workspace(&rec2.config).unwrap();
        ws.verify(&worktree).unwrap();

        // Subsequent heartbeats arrive in Studio #2's LogHub without re-emitting pre-handoff lines!
        let log_deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_heartbeat = false;
        while Instant::now() < log_deadline {
            let snap = op2.supervisor.log_hub("live").snapshot(50, 0);
            if snap.iter().any(|l| l.stream == "stdout" && l.text.contains("heartbeat-")) {
                assert!(
                    !snap.iter().any(|l| l.text.contains("before-handoff stdout")),
                    "should resume from exact byte offset without duplicating old log lines"
                );
                saw_heartbeat = true;
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
        assert!(saw_heartbeat, "Studio #2 should continue tailing live console logs");

        // Studio #2 can also hand off AGAIN (Studio #2 -> Studio #3) or stop the adopted child cleanly!
        assert!(op2.all_managed_children_handoff_ready());
        let stopped = op2.supervisor.stop("live").unwrap();
        assert!(stopped);
        assert!(!op2.is_running("live"));
        // After clean stop, PID is gone and workspace + world lease are completely released!
        assert!(try_reap_pid(pid).is_some());
        drop(ws);
        op2.store.reserve_world(&rec2.config, None).unwrap();
        let _fresh_ws = dmrun_core::deployment::lock_workspace(&worktree).unwrap();
        op2.shutdown_and_join();
    }

    #[test]
    fn child_receives_durable_instance_tmpdir_and_private_tmp_guards_legacy_children() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("studio-data");
        let worktree = dir.path().join("world");
        let simulated_studio_tmp = dir.path().join("studio-private-tmp");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&simulated_studio_tmp).unwrap();
        std::fs::write(worktree.join("game.dme"), "// mock").unwrap();
        let mock_bin = dir.path().join("mock-dmrun");
        write_mock_handoff_world_script(&mock_bin);

        let probe_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe_sock.local_addr().unwrap().port();
        drop(probe_sock);

        let shutdown1 = Arc::new(AtomicBool::new(false));
        let op1 = OperatorManager::new(
            data_dir.clone(),
            Some(mock_bin.clone()),
            Arc::clone(&shutdown1),
            false,
        )
        .unwrap();
        op1.store
            .create(CreateInstanceRequest {
                id: Some("live".into()),
                name: "Live Game".into(),
                worktree_dir: Some(worktree.display().to_string()),
                dme_path: Some("game.dme".into()),
                http_port: Some(port),
                bind_addr: Some("127.0.0.1".into()),
                auto_start: Some(true),
                auto_restart: Some(true),
                ..Default::default()
            })
            .unwrap();

        // Pre-populate a stale file in `<instance_dir>/tmp` -> fresh spawn must prune it.
        let inst_dir = op1.store.instance_dir("live").unwrap();
        let expected_child_tmp = inst_dir.join("tmp");
        std::fs::create_dir_all(&expected_child_tmp).unwrap();
        let stale_file = expected_child_tmp.join("stale-from-old-round.tmp");
        std::fs::write(&stale_file, b"stale").unwrap();

        let pid = op1.supervisor.start("live").unwrap();
        assert!(
            !stale_file.exists(),
            "fresh instance spawn must prune stale files in <instance_dir>/tmp"
        );
        assert!(expected_child_tmp.is_dir());

        // Wait for child to become ready & handoff-capable before inspecting `/proc/<pid>/environ`
        // so `execve()` has definitely completed even under heavy parallel test load.
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            op1.supervisor.poll_telemetry_tick();
            if op1.all_managed_children_handoff_ready() {
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
        assert!(op1.all_managed_children_handoff_ready());

        // On Linux, verify child's live `/proc/<pid>/environ` received exact `<instance_dir>/tmp`.
        #[cfg(target_os = "linux")]
        {
            let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
            let expected_entry = format!("TMPDIR={}", expected_child_tmp.display());
            assert!(
                environ
                    .split(|&b| b == 0)
                    .any(|e| e == expected_entry.as_bytes()),
                "child TMPDIR must be set to {}",
                expected_child_tmp.display()
            );
        }

        // Deleting Studio's own temp directory must leave `<instance_dir>/tmp` intact & writable.
        std::fs::remove_dir_all(&simulated_studio_tmp).unwrap();
        assert!(!simulated_studio_tmp.exists());
        let live_child_file = expected_child_tmp.join("active-round.dmi");
        std::fs::write(&live_child_file, b"live-data").unwrap();
        assert_eq!(std::fs::read(&live_child_file).unwrap(), b"live-data");

        // Verify PrivateTmp guard:
        // 1. A child without isolated TMPDIR (here `data_dir` is under `/tmp`, mimicking a
        //    legacy child whose TMPDIR is unset or under `/tmp`) must block mid-round handoff
        //    when `private_tmp == true` and emit a clear warning!
        let live_mapping = LiveMappingManager::new();
        let worlds = Worlds::default();
        let su_preserve = SelfUpdater::with_target_and_fp(
            SelfUpdateConfig {
                reboot_exit_code: Some(75),
                preserve_children_on_restart: Some(true),
                ..Default::default()
            },
            None,
            None,
        );
        assert!(
            !su_preserve.can_preserve_children_with_private_tmp(&op1, true),
            "PrivateTmp=true must refuse mid-round handoff for child with TMPDIR under /tmp"
        );
        let busy_legacy = su_preserve.busy_reasons_with_private_tmp(
            &op1,
            &live_mapping,
            &worlds,
            false,
            true,
        );
        assert!(
            busy_legacy.contains(&"managed_players_online"),
            "unsafe PrivateTmp handoff must defer like active players: {busy_legacy:?}"
        );
        let studio_logs = op1.supervisor.log_hub("live").snapshot(50, 0);
        assert!(
            studio_logs
                .iter()
                .any(|l| l.stream == "studio" && l.text.contains("PrivateTmp=true")),
            "expected PrivateTmp deferral warning in studio logs"
        );

        // 2. Once child has an isolated TMPDIR outside `/tmp` (production `/var/lib/dmrun/...`),
        //    PrivateTmp=true permits zero-downtime handoff cleanly!
        {
            let managed = op1.supervisor.processes.lock().unwrap().get("live").cloned().unwrap();
            let mut guard = managed.handoff.lock().unwrap();
            guard.as_mut().unwrap().isolated_tmpdir = true;
        }
        assert!(su_preserve.can_preserve_children_with_private_tmp(&op1, true));
        assert!(su_preserve
            .busy_reasons_with_private_tmp(&op1, &live_mapping, &worlds, false, true)
            .is_empty());

        // 3. Re-adoption across handoff must NOT prune active files in `<instance_dir>/tmp`!
        let handed_off = op1.handoff_and_join();
        assert_eq!(handed_off, 1);
        drop(op1);

        // Wait briefly for op1's detached `studio-watch-live` thread (75ms poll) to drop
        // its `Arc<Supervisor>` and release `.studio.lock` in this single-process test.
        let shutdown2 = Arc::new(AtomicBool::new(false));
        let open_deadline = Instant::now() + Duration::from_secs(2);
        let op2 = loop {
            match OperatorManager::new(
                data_dir.clone(),
                Some(mock_bin.clone()),
                Arc::clone(&shutdown2),
                false,
            ) {
                Ok(op) => break op,
                Err(_) if Instant::now() < open_deadline => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => panic!("failed to open Studio #2 after handoff: {err:#}"),
            }
        };
        assert_eq!(op2.supervisor.adopt_handed_off_children(), 1);
        assert!(
            live_child_file.exists(),
            "re-adoption must NOT prune files inside <instance_dir>/tmp"
        );
        assert!(op2.supervisor.stop("live").unwrap());
        assert!(try_reap_pid(pid).is_some());
        op2.shutdown_and_join();
    }

    #[test]
    fn isolated_tmpdir_path_and_proc_environ_helpers_classify_correctly() {
        assert!(is_isolated_tmpdir_path(Path::new(
            "/var/lib/dmrun/studio/instances/live/tmp"
        )));
        assert!(!is_isolated_tmpdir_path(Path::new("/tmp")));
        assert!(!is_isolated_tmpdir_path(Path::new("/tmp/foo")));
        assert!(!is_isolated_tmpdir_path(Path::new("/var/tmp")));
        assert!(!is_isolated_tmpdir_path(Path::new("/var/tmp/bar")));
        assert!(!is_isolated_tmpdir_path(Path::new("relative/tmp")));
        assert!(!is_isolated_tmpdir_path(Path::new("/var/lib/../tmp/foo")));

        assert!(!parse_proc_environ_isolated_tmpdir(b"PATH=/usr/bin\0HOME=/root\0"));
        assert!(!parse_proc_environ_isolated_tmpdir(b"TMPDIR=\0PATH=/usr/bin\0"));
        assert!(!parse_proc_environ_isolated_tmpdir(b"TMPDIR=/tmp\0PATH=/usr/bin\0"));
        assert!(!parse_proc_environ_isolated_tmpdir(b"TMPDIR=/tmp/sub\0"));
        assert!(!parse_proc_environ_isolated_tmpdir(b"TMPDIR=/var/tmp/sub\0"));
        assert!(parse_proc_environ_isolated_tmpdir(
            b"PATH=/usr/bin\0TMPDIR=/var/lib/dmrun/studio/instances/live/tmp\0"
        ));

        // Legacy v1 HandoffManifest JSON without `isolated_tmpdir` defaults to false.
        let legacy_json = r#"{
            "version": 1,
            "instance_id": "live",
            "pid": 1234,
            "ticket": "abcd",
            "socket_path": "/var/lib/dmrun/studio/instances/live/ctl-abcd.sock",
            "binary_path": "/opt/dmrun/dmrun",
            "binary_sha256": "deadbeef",
            "started_at_ms": 1,
            "stdout_log": "/var/lib/dmrun/studio/instances/live/console-stdout.log",
            "stdout_offset": 0,
            "stderr_log": "/var/lib/dmrun/studio/instances/live/console-stderr.log",
            "stderr_offset": 0
        }"#;
        let parsed: HandoffManifest = serde_json::from_str(legacy_json).unwrap();
        assert!(!parsed.isolated_tmpdir);
    }

    fn reopen_operator_with_retry(
        data_dir: &Path,
        bin: &Path,
        shutdown: Arc<AtomicBool>,
    ) -> Arc<OperatorManager> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match OperatorManager::new(
                data_dir.to_path_buf(),
                Some(bin.to_path_buf()),
                Arc::clone(&shutdown),
                false,
            ) {
                Ok(op) => return op,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                Err(err) => panic!("failed to reopen OperatorManager: {err:#}"),
            }
        }
    }

    #[test]
    fn re_adopted_child_with_newly_armed_round_end_upgrade_hands_off_cleanly_across_multiple_studio_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("studio-data");
        let worktree = dir.path().join("world");
        let v1_dir = dir.path().join("v1");
        let v2_dir = dir.path().join("v2");
        for d in [&worktree, &v1_dir, &v2_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(worktree.join("game.dme"), "// mock").unwrap();
        let mock_bin = v1_dir.join("dmrun");
        write_mock_handoff_world_script(&mock_bin);
        let staged_v2_bin = v2_dir.join("dmrun");
        std::fs::write(
            &staged_v2_bin,
            b"#!/bin/sh\nif [ \"$1\" = \"prewarm\" ]; then exit 0; fi\nif [ \"$1\" = \"deployment-protocol\" ]; then echo 'dmrun-deploy-v1'; exit 0; fi\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&staged_v2_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let probe_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe_sock.local_addr().unwrap().port();
        drop(probe_sock);

        // --- Studio #1 starts live game (12 players) and hands off to Studio #2 ---
        let shutdown1 = Arc::new(AtomicBool::new(false));
        let op1 = OperatorManager::new(
            data_dir.clone(),
            Some(mock_bin.clone()),
            Arc::clone(&shutdown1),
            false,
        )
        .unwrap();
        op1.store
            .create(CreateInstanceRequest {
                id: Some("live".into()),
                name: "Live Game".into(),
                worktree_dir: Some(worktree.display().to_string()),
                dme_path: Some("game.dme".into()),
                http_port: Some(port),
                bind_addr: Some("127.0.0.1".into()),
                auto_start: Some(true),
                auto_restart: Some(true),
                auto_deploy_mode: Some("round_end".into()),
                ..Default::default()
            })
            .unwrap();
        let pid = op1.supervisor.start("live").unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            op1.supervisor.poll_telemetry_tick();
            if op1.all_managed_children_handoff_ready_for_private_tmp(false) {
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
        assert!(op1
            .verify_managed_children_handoff_ready_for_private_tmp(false)
            .is_ok());
        assert_eq!(op1.handoff_and_join(), 1);
        drop(op1);

        // --- Studio #2 re-adopts the live game (holding persistent Unix control socket) ---
        let shutdown2 = Arc::new(AtomicBool::new(false));
        let op2 = reopen_operator_with_retry(&data_dir, &staged_v2_bin, Arc::clone(&shutdown2));
        assert_eq!(op2.supervisor.adopt_handed_off_children(), 1);
        assert!(op2.is_running("live"));

        // Now Studio #2 arms a NEW round-end engine upgrade on the ALREADY re-adopted child
        // while 12 players are online (the exact 23:00:40 CST production sequence!).
        op2.supervisor.poll_telemetry_tick();
        op2.validate_engine_binary_pre_flip(&staged_v2_bin, "v2")
            .unwrap();
        let armed = op2.arm_staged_engine_upgrades();
        assert_eq!(armed, vec!["live".to_string()]);
        // Trigger one telemetry poll so `try_drain()` sends `Operation::RoundEndDrain`
        // over the re-adopted child's persistent control socket.
        op2.supervisor.poll_telemetry_tick();
        let rec2 = op2.store.get("live").unwrap();
        assert!(rec2.runtime.pending_deploy);
        assert_eq!(rec2.runtime.deployment.phase, "waiting");
        let plan_id = {
            let managed2 = op2.supervisor.processes.lock().unwrap().get("live").cloned().unwrap();
            let guard = managed2.plan.lock().unwrap();
            let p = guard.as_ref().expect("armed plan must be populated on re-adopted child");
            assert!(p.round_end_armed, "RoundEndDrain should be armed over adopted control socket");
            assert!(p.can_handoff_while_waiting());
            p.id
        };

        // Live preflight MUST succeed over the existing persistent control socket (no deadlock!).
        assert!(
            op2.verify_managed_children_handoff_ready_for_private_tmp(false)
                .is_ok(),
            "re-adopted child with armed round-end plan must pass live handoff ping"
        );

        // Studio #2 hands off the ALREADY re-adopted child + waiting plan to Studio #3!
        // Before our fix, `ping_control_socket` opened a 2nd connection that deadlocked
        // against the child's single-threaded accept loop and fell back to `stop_locked`,
        // kicking all live players mid-round!
        assert_eq!(
            op2.handoff_and_join(),
            1,
            "second-hop handoff of re-adopted child must preserve live process instead of stopping it"
        );
        drop(op2);

        // Exact same live game process MUST still be running with zero interruption!
        assert!(
            try_reap_pid(pid).is_none(),
            "live child pid={pid} must stay alive across Studio #2 -> Studio #3 handoff"
        );

        // --- Studio #3 boots and re-adopts the exact same live child + armed plan ---
        let shutdown3 = Arc::new(AtomicBool::new(false));
        let op3 = reopen_operator_with_retry(&data_dir, &staged_v2_bin, Arc::clone(&shutdown3));
        assert_eq!(
            op3.supervisor.adopt_handed_off_children(),
            1,
            "Studio #3 must re-adopt live child immediately after Studio #2 shutdowns its socket"
        );
        let rec3 = op3.store.get("live").unwrap();
        assert_eq!(rec3.runtime.state, "running");
        assert_eq!(rec3.runtime.pid, Some(pid));
        assert!(rec3.runtime.pending_deploy);
        assert_eq!(rec3.runtime.deployment.phase, "waiting");
        {
            let managed3 = op3.supervisor.processes.lock().unwrap().get("live").cloned().unwrap();
            let guard = managed3.plan.lock().unwrap();
            assert_eq!(
                guard.as_ref().map(|p| (p.id, p.round_end_armed)),
                Some((plan_id, true))
            );
        }
        assert!(op3
            .verify_managed_children_handoff_ready_for_private_tmp(false)
            .is_ok());

        assert!(op3.supervisor.stop("live").unwrap());
        assert!(try_reap_pid(pid).is_some());
        op3.shutdown_and_join();
    }

    #[test]
    fn idle_self_replace_preflight_refuses_when_running_instance_is_not_handoff_ready() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("studio-data");
        let worktree = dir.path().join("world");
        let v1_dir = dir.path().join("v1");
        let v2_dir = dir.path().join("v2");
        for d in [&worktree, &v1_dir, &v2_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(worktree.join("game.dme"), "// mock").unwrap();
        let v1_bin = v1_dir.join("dmrun");
        write_mock_handoff_world_script(&v1_bin);
        let v2_bin = v2_dir.join("dmrun");
        std::fs::write(
            &v2_bin,
            b"#!/bin/sh\nif [ \"$1\" = \"prewarm\" ]; then exit 0; fi\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&v2_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let studio_link = dir.path().join("studio-active");
        std::os::unix::fs::symlink(&v1_dir, &studio_link).unwrap();
        let target_exe = studio_link.join("dmrun");
        let boot_fp = crate::self_update::BinaryFingerprint::capture(&target_exe).unwrap();

        let probe_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe_sock.local_addr().unwrap().port();
        drop(probe_sock);

        let shutdown = Arc::new(AtomicBool::new(false));
        let op = OperatorManager::new(
            data_dir.clone(),
            Some(v1_bin.clone()),
            Arc::clone(&shutdown),
            false,
        )
        .unwrap();
        op.store
            .create(CreateInstanceRequest {
                id: Some("live".into()),
                name: "Live Game".into(),
                worktree_dir: Some(worktree.display().to_string()),
                dme_path: Some("game.dme".into()),
                http_port: Some(port),
                bind_addr: Some("127.0.0.1".into()),
                auto_start: Some(true),
                ..Default::default()
            })
            .unwrap();
        let pid = op.supervisor.start("live").unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            op.supervisor.poll_telemetry_tick();
            if op.all_managed_children_handoff_ready_for_private_tmp(false) {
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
        assert!(op.all_managed_children_handoff_ready_for_private_tmp(false));

        // Stage verified v2 Studio binary and wait 1s so `auto_restart_idle_secs = 1` is satisfied.
        op.validate_engine_binary_pre_flip(&v2_bin, "v2").unwrap();
        let tmp_link = dir.path().join("studio-active.new");
        std::os::unix::fs::symlink(&v2_dir, &tmp_link).unwrap();
        std::fs::rename(&tmp_link, &studio_link).unwrap();

        let make_updater = |preserve: bool| {
            let su = SelfUpdater::with_target_and_fp(
                SelfUpdateConfig {
                    reboot_exe: Some(target_exe.clone()),
                    auto_restart_idle_secs: 1,
                    auto_restart_on_round_swap: true,
                    reboot_exit_code: Some(75),
                    preserve_children_on_restart: Some(preserve),
                },
                Some(target_exe.clone()),
                Some(boot_fp.clone()),
            );
            assert!(su.check_staged_now());
            su
        };

        let live_mapping = LiveMappingManager::new();
        let worlds = Worlds::default();

        // Construct all updaters upfront, then sleep once so `idle_secs() >= 1` for all.
        let su_no_plan = make_updater(true);
        let su_mid_cutover = make_updater(true);
        let su_private_tmp = make_updater(true);
        let su_bad_ping = make_updater(true);
        let su_missing_sock = make_updater(true);
        let su_no_preserve = make_updater(false);
        let su_ready = make_updater(true);
        thread::sleep(Duration::from_millis(1100));

        // (a1) pending_deploy == true with managed.plan == None -> MUST refuse idle self-replace.
        op.store
            .mutate_record("live", false, |r| {
                r.runtime.pending_deploy = true;
                r.runtime.deployment.transition("waiting", Some("players"));
            })
            .unwrap();
        su_no_plan.poll_tick_with_private_tmp(&op, &live_mapping, &worlds, false, false);
        assert!(
            !su_no_plan.restart_requested(),
            "must refuse idle self-replace when pending_deploy=true without handoffable plan"
        );
        assert!(su_no_plan
            .request_manual_restart(false, &op, &live_mapping, &worlds, false)
            .is_err());

        // (a2) Mid-cutover deployment phase (`switching`) with plan=None -> MUST refuse.
        op.store
            .mutate_record("live", false, |r| {
                r.runtime.pending_deploy = false;
                r.runtime.deployment.transition("switching", None);
            })
            .unwrap();
        su_mid_cutover.poll_tick_with_private_tmp(&op, &live_mapping, &worlds, false, false);
        assert!(
            !su_mid_cutover.restart_requested(),
            "must refuse idle self-replace during mid-cutover phase"
        );
        op.store
            .mutate_record("live", false, |r| {
                r.runtime.deployment.transition("active", None);
            })
            .unwrap();

        // (a3) PrivateTmp=true while child lacks isolated TMPDIR -> MUST refuse.
        su_private_tmp.poll_tick_with_private_tmp(&op, &live_mapping, &worlds, false, true);
        assert!(
            !su_private_tmp.restart_requested(),
            "must refuse idle self-replace under PrivateTmp=true without isolated TMPDIR"
        );

        // (a4) preserve_children_on_restart == false while players online -> MUST refuse.
        su_no_preserve.poll_tick_with_private_tmp(&op, &live_mapping, &worlds, false, false);
        assert!(
            !su_no_preserve.restart_requested(),
            "must refuse idle self-replace when preserve_children is disabled and players are online"
        );

        // (a5) Static checks pass, BUT live control-socket ping fails (wrong ticket) -> MUST refuse!
        let real_ticket = {
            let managed = op.supervisor.processes.lock().unwrap().get("live").cloned().unwrap();
            let mut guard = managed.handoff.lock().unwrap();
            let rt = guard.as_mut().unwrap();
            let prev = rt.ticket.clone();
            rt.ticket = "0".repeat(32);
            prev
        };
        assert!(
            op.all_managed_children_handoff_ready_for_private_tmp(false),
            "static readiness is true before live ping"
        );
        su_bad_ping.poll_tick_with_private_tmp(&op, &live_mapping, &worlds, false, false);
        assert!(
            !su_bad_ping.restart_requested(),
            "live handoff ping failure must block idle self-replace instead of killing players"
        );
        assert!(
            su_bad_ping
                .busy_reasons_with_private_tmp(&op, &live_mapping, &worlds, false, false)
                .contains(&"managed_players_online"),
            "failed live ping should surface busy reason during cooldown"
        );
        assert!(su_bad_ping
            .request_manual_restart(false, &op, &live_mapping, &worlds, false)
            .is_err());

        // Restore real ticket, then test missing socket path on disk.
        let orig_sock_path = {
            let managed = op.supervisor.processes.lock().unwrap().get("live").cloned().unwrap();
            let mut guard = managed.handoff.lock().unwrap();
            let rt = guard.as_mut().unwrap();
            rt.ticket = real_ticket;
            let orig = rt.socket_path.clone();
            rt.socket_path = dir.path().join("missing-ctl.sock");
            orig
        };
        su_missing_sock.poll_tick_with_private_tmp(&op, &live_mapping, &worlds, false, false);
        assert!(
            !su_missing_sock.restart_requested(),
            "missing control socket must block idle self-replace"
        );

        // Restore valid socket path -> now preflight passes and idle self-replace arms cleanly!
        {
            let managed = op.supervisor.processes.lock().unwrap().get("live").cloned().unwrap();
            managed.handoff.lock().unwrap().as_mut().unwrap().socket_path = orig_sock_path;
        }
        su_ready.poll_tick_with_private_tmp(&op, &live_mapping, &worlds, false, false);
        assert!(
            su_ready.restart_requested(),
            "idle self-replace should arm once all preconditions and live ping pass"
        );
        assert_eq!(su_ready.restart_reason().as_deref(), Some("idle"));

        // Live child remained completely untouched throughout all negative preflight checks.
        assert!(try_reap_pid(pid).is_none());
        assert!(op.supervisor.stop("live").unwrap());
        assert!(try_reap_pid(pid).is_some());
        op.shutdown_and_join();
    }

    #[test]
    fn cold_restart_from_waiting_phase_auto_starts_cleanly_while_mid_cutover_and_orphan_pause_for_review() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("studio-data");
        let wt_waiting = dir.path().join("wt-waiting");
        let wt_handoff_exited = dir.path().join("wt-handoff-exited");
        let wt_draining = dir.path().join("wt-draining");
        let wt_switching = dir.path().join("wt-switching");
        let wt_orphan = dir.path().join("wt-orphan");
        for wt in [
            &wt_waiting,
            &wt_handoff_exited,
            &wt_draining,
            &wt_switching,
            &wt_orphan,
        ] {
            std::fs::create_dir_all(wt).unwrap();
            std::fs::write(wt.join("game.dme"), "// mock").unwrap();
        }
        let mock_bin = dir.path().join("mock-dmrun");
        write_mock_handoff_world_script(&mock_bin);

        let alloc_port = || {
            let s = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            s.local_addr().unwrap().port()
        };
        let p_waiting = alloc_port();
        let p_handoff_exited = alloc_port();
        let p_draining = alloc_port();
        let p_switching = alloc_port();
        let p_orphan = alloc_port();

        // Studio #1 sets up all five auto_start=true instances and persists their states.
        let orphan_lease_holder = {
            let op1 = OperatorManager::new(
                data_dir.clone(),
                Some(mock_bin.clone()),
                Arc::new(AtomicBool::new(false)),
                false,
            )
            .unwrap();
            for (id, wt, port) in [
                ("waiting-cold", &wt_waiting, p_waiting),
                ("waiting-handoff-exited", &wt_handoff_exited, p_handoff_exited),
                ("mid-draining", &wt_draining, p_draining),
                ("mid-switching", &wt_switching, p_switching),
                ("waiting-orphan", &wt_orphan, p_orphan),
            ] {
                op1.store
                    .create(CreateInstanceRequest {
                        id: Some(id.into()),
                        name: id.into(),
                        worktree_dir: Some(wt.display().to_string()),
                        dme_path: Some("game.dme".into()),
                        http_port: Some(port),
                        bind_addr: Some("127.0.0.1".into()),
                        auto_start: Some(true),
                        auto_restart: Some(true),
                        ..Default::default()
                    })
                    .unwrap();
            }

            // (1) Harmless `waiting` with NO handoff manifest (simulates cold restart after child stopped).
            op1.store
                .mutate_record("waiting-cold", true, |r| {
                    r.runtime.state = "running".into();
                    r.runtime.pending_deploy = true;
                    r.runtime.deployment.plan = Some(101);
                    r.runtime.deployment.candidate_sha256 = Some("deadbeef".into());
                    r.runtime.deployment.transition("waiting", Some("players"));
                })
                .unwrap();

            // (2) Harmless `waiting` WITH a handoff manifest whose PID already exited cleanly.
            op1.store
                .mutate_record("waiting-handoff-exited", true, |r| {
                    r.runtime.state = "running".into();
                    r.runtime.pending_deploy = true;
                    r.runtime.deployment.plan = Some(102);
                    r.runtime.deployment.candidate_sha256 = Some("deadbeef".into());
                    r.runtime.deployment.transition("waiting", Some("players"));
                })
                .unwrap();
            let inst_dir = op1.store.instance_dir("waiting-handoff-exited").unwrap();
            write_handoff_manifest(
                &op1.store.handoff_path("waiting-handoff-exited").unwrap(),
                &HandoffManifest {
                    version: HANDOFF_VERSION,
                    instance_id: "waiting-handoff-exited".into(),
                    pid: 999_999_999, // dead PID
                    ticket: "a".repeat(32),
                    socket_path: inst_dir.join("ctl-dead.sock"),
                    binary_path: mock_bin.clone(),
                    binary_sha256: "deadbeef".into(),
                    started_at_ms: 1,
                    stdout_log: inst_dir.join("console-stdout.log"),
                    stdout_offset: 0,
                    stderr_log: inst_dir.join("console-stderr.log"),
                    stderr_offset: 0,
                    pending_plan: None,
                    isolated_tmpdir: true,
                },
            )
            .unwrap();

            // (3) & (4) True mid-cutover phases (`draining` and `switching`).
            op1.store
                .mutate_record("mid-draining", true, |r| {
                    r.runtime.state = "deploying".into();
                    r.runtime.pending_deploy = true;
                    r.runtime.deployment.transition("draining", None);
                })
                .unwrap();
            op1.store
                .mutate_record("mid-switching", true, |r| {
                    r.runtime.state = "deploying".into();
                    r.runtime.pending_deploy = false;
                    r.runtime.deployment.transition("switching", None);
                })
                .unwrap();

            // (5) `waiting` with NO handoff manifest, BUT an orphaned process still holds `.world.lock`.
            op1.store
                .mutate_record("waiting-orphan", true, |r| {
                    r.runtime.state = "running".into();
                    r.runtime.pending_deploy = true;
                    r.runtime.deployment.transition("waiting", Some("players"));
                })
                .unwrap();
            let orphan_cfg = op1.store.get("waiting-orphan").unwrap().config;
            let ticket = "c".repeat(32);
            let lease_path = op1.store.reserve_world(&orphan_cfg, Some(&ticket)).unwrap();
            let holder = join_world(&lease_path, &ticket).unwrap();
            op1.shutdown_and_join();
            holder
        };

        // --- Studio #2 cold-boots ---
        let op2 = reopen_operator_with_retry(
            &data_dir,
            &mock_bin,
            Arc::new(AtomicBool::new(false)),
        );

        // (1) `waiting-cold` must be cleanly cleared to `cancelled`, NOT `interrupted`!
        let r_waiting = op2.store.get("waiting-cold").unwrap();
        assert_eq!(r_waiting.runtime.deployment.phase, "cancelled");
        assert_eq!(r_waiting.runtime.deployment.blocked, None);
        assert!(!r_waiting.runtime.pending_deploy);
        assert_eq!(r_waiting.runtime.deployment.plan, None);
        assert_eq!(r_waiting.runtime.deployment.candidate_sha256, None);

        // (3) & (4) True mid-cutover phases MUST remain paused in `interrupted` (`supervisor_changed`).
        for id in ["mid-draining", "mid-switching"] {
            let r = op2.store.get(id).unwrap();
            assert_eq!(
                r.runtime.deployment.phase, "interrupted",
                "{id} must stay interrupted"
            );
            assert_eq!(
                r.runtime.deployment.blocked.as_deref(),
                Some("supervisor_changed"),
                "{id} must record supervisor_changed"
            );
        }

        // (5) Orphaned world still holding `.world.lock` MUST remain `orphaned` + `interrupted`!
        let r_orphan = op2.store.get("waiting-orphan").unwrap();
        assert_eq!(r_orphan.runtime.state, "orphaned");
        assert_eq!(r_orphan.runtime.deployment.phase, "interrupted");
        assert_eq!(
            r_orphan.runtime.deployment.blocked.as_deref(),
            Some("world_lease_held")
        );

        // Run `adopt_handed_off_children()` then `start_auto_start_instances()` just like real boot!
        assert_eq!(op2.supervisor.adopt_handed_off_children(), 0);
        // (2) `waiting-handoff-exited` had a dead PID and free `.world.lock`: cleared to `cancelled`, NOT `interrupted`!
        let r_handoff_exited = op2.store.get("waiting-handoff-exited").unwrap();
        assert_eq!(r_handoff_exited.runtime.deployment.phase, "cancelled");
        assert_eq!(r_handoff_exited.runtime.deployment.blocked, None);
        assert!(!r_handoff_exited.runtime.pending_deploy);

        op2.supervisor.start_auto_start_instances();

        // Both harmless `waiting` instances MUST have auto-started cleanly!
        assert!(
            op2.is_running("waiting-cold"),
            "auto_start instance cleared from 'waiting' must boot cleanly on Studio restart"
        );
        assert!(
            op2.is_running("waiting-handoff-exited"),
            "auto_start instance whose handed-off child exited cleanly during 'waiting' must boot on Studio restart"
        );

        // All true mid-cutover and orphaned instances MUST remain stopped for operator review!
        for id in ["mid-draining", "mid-switching", "waiting-orphan"] {
            assert!(
                !op2.is_running(id),
                "interrupted instance '{id}' must NOT auto-start without operator review"
            );
            let logs = op2.supervisor.log_hub(id).snapshot(20, 0);
            assert!(
                logs.iter()
                    .any(|l| l.text.contains("auto-start skipped: deployment state 'interrupted'")),
                "expected auto-start skipped log for '{id}': {logs:?}"
            );
        }

        drop(orphan_lease_holder);
        op2.shutdown_and_join();
    }
}
