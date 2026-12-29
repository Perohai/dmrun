//! Real Studio child on loopback. In particular Windows must not leave the
//! second generation serving without a parent handle and control pipe.
use dmrun_studio::operator::{store::CreateInstanceRequest, OperatorManager};
use std::collections::HashSet;
use std::net::TcpListener;
use std::sync::{atomic::AtomicBool, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

fn alloc_unique_port() -> u16 {
    static USED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    let used = USED.get_or_init(|| Mutex::new(HashSet::new()));
    for _ in 0..64 {
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        if used.lock().unwrap().insert(port) {
            return port;
        }
    }
    panic!("failed to allocate unique loopback test port");
}

struct Shutdown(Arc<OperatorManager>);

impl Drop for Shutdown {
    fn drop(&mut self) {
        self.0.shutdown_and_join();
    }
}

fn fixture(root: &std::path::Path, program: &str) -> Shutdown {
    let world = root.join("game");
    std::fs::create_dir(&world).unwrap();
    std::fs::write(world.join("round.dme"), program).unwrap();
    let port = alloc_unique_port();
    let op = OperatorManager::new(
        root.join("studio"),
        Some(env!("CARGO_BIN_EXE_dmrun").into()),
        Arc::new(AtomicBool::new(false)),
        false,
    )
    .unwrap();
    op.store
        .create(CreateInstanceRequest {
            id: Some("game".into()),
            name: "Round".into(),
            worktree_dir: Some(world.to_str().unwrap().to_owned()),
            dme_path: Some("round.dme".into()),
            bind_addr: Some("127.0.0.1".into()),
            http_port: Some(port),
            extra_args: Some(vec!["--no-hub".into()]),
            no_cache: Some(true),
            auto_restart: Some(false),
            ..Default::default()
        })
        .unwrap();

    Shutdown(op)
}

#[test]
fn managed_round_reboot_keeps_supervision_without_crash_restart() {
    let root = tempfile::tempdir().unwrap();
    let world = root.path().join("game");
    let instance = fixture(
        root.path(),
        r#"/world
    fps = 20
/world/New()
    if(fexists("next"))
        text2file("started", "second")
        return
    spawn(1)
        while(!fexists("next"))
            sleep(1)
        world.Reboot()
"#,
    );
    let op = &instance.0;
    let wait = |previous| {
        let started = Instant::now();
        loop {
            op.supervisor.poll_telemetry_tick();
            let state = op.get_view("game").unwrap().runtime;
            if let Some(t) = state
                .telemetry
                .filter(|t| t.readiness_verified && t.epoch != previous)
            {
                assert_eq!(state.crash_count, 0);
                assert!(op.supervisor.is_running("game"));
                return (state.pid.unwrap(), t.epoch.unwrap());
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "no managed ready successor"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let initial = op.supervisor.start("game").unwrap();
    let (pid, epoch) = wait(None);
    assert_eq!(pid, initial);
    std::fs::write(world.join("next"), "go").unwrap();
    let (next, _) = wait(Some(epoch));
    assert!(world.join("second").exists());
    if cfg!(unix) {
        assert_eq!(next, initial);
    }
    assert!(op.supervisor.stop("game").unwrap());
    assert!(!op.supervisor.is_running("game"));
}

#[test]
fn armed_round_end_drain_hands_off_on_world_reboot_with_players_online() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let root = tempfile::tempdir().unwrap();
    let world = root.path().join("game");
    let instance = fixture(
        root.path(),
        r#"/world
    fps = 20
/world/New()
    if(fexists("next"))
        text2file("started", "second")
        return
    spawn(1)
        while(!fexists("next"))
            sleep(1)
        world.Reboot()
"#,
    );
    let op = &instance.0;
    let port = op.get_view("game").unwrap().config.http_port;
    let initial = op.supervisor.start("game").unwrap();
    let started = Instant::now();
    let first_epoch = loop {
        op.supervisor.poll_telemetry_tick();
        if let Some(t) = op
            .get_view("game")
            .unwrap()
            .runtime
            .telemetry
            .filter(|t| t.readiness_verified && t.epoch.is_some())
        {
            break t.epoch.unwrap();
        }
        assert!(started.elapsed() < Duration::from_secs(20), "initial boot timeout");
        std::thread::sleep(Duration::from_millis(100));
    };

    // Connect a real WebSocket client so `players > 0` blocks immediate zero-player drain.
    let mut ws = TcpStream::connect(("127.0.0.1", port)).unwrap();
    ws.set_read_timeout(Some(Duration::from_millis(500))).ok();
    write!(
        ws,
        "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .unwrap();
    let mut resp = [0u8; 256];
    let n = ws.read(&mut resp).unwrap_or(0);
    assert!(
        std::str::from_utf8(&resp[..n]).unwrap_or("").contains("101"),
        "expected WebSocket upgrade"
    );

    // Wait until Studio telemetry observes players > 0.
    let started = Instant::now();
    loop {
        op.supervisor.poll_telemetry_tick();
        if op
            .get_view("game")
            .unwrap()
            .runtime
            .telemetry
            .is_some_and(|t| t.players > 0)
        {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "player not observed");
        std::thread::sleep(Duration::from_millis(100));
    }

    // Prewarm & arm an engine-only upgrade while a player is connected.
    let deploy = op.deploy_instance("game", Some("round_end")).unwrap();
    assert!(deploy.arm_upgrade.as_ref().is_some_and(|a| a.pending_deploy));

    // Poll Studio: it must NOT kill or drain mid-round, keeps `blocked == "players"`
    // for compatibility, and arms the zero-disruption round-end handoff on the world.
    let started = Instant::now();
    loop {
        op.supervisor.poll_telemetry_tick();
        let rt = op.get_view("game").unwrap().runtime;
        assert_eq!(rt.pid, Some(initial), "must not disrupt live player mid-round");
        let logs = op.supervisor.log_hub("game").snapshot(50, 0);
        if rt.deployment.blocked.as_deref() == Some("players")
            && logs
                .iter()
                .any(|l| l.text.contains("armed for zero-disruption round-end swap"))
            && rt
                .telemetry
                .as_ref()
                .and_then(|t| t.last_drain_result.as_ref())
                .is_some_and(|(_, result)| result == "armed_round_end")
        {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "round_end not armed: {:?}", rt.deployment);
        std::thread::sleep(Duration::from_millis(100));
    }

    // Trigger natural `world.Reboot()`: the server must hand off (`DRAINED`) to Studio,
    // which spawns and verifies a brand-new successor PID (`!= initial`) with zero crashes!
    std::fs::write(world.join("next"), "go").unwrap();
    let started = Instant::now();
    let second_pid = loop {
        op.supervisor.poll_telemetry_tick();
        let rt = op.get_view("game").unwrap().runtime;
        if let Some(t) = rt.telemetry.as_ref().filter(|t| {
            t.readiness_verified
                && t.epoch.is_some_and(|e| e != first_epoch)
                && rt.pid.is_some_and(|p| p != initial)
        }) {
            assert_eq!(rt.crash_count, 0);
            assert!(!rt.pending_deploy);
            let _ = t;
            break rt.pid.unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(25),
            "round-end handoff successor not ready: {:?}",
            rt
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_ne!(second_pid, initial);
    assert!(world.join("second").exists());
    drop(ws);
    assert!(op.supervisor.stop("game").unwrap());
}

#[test]
fn round_swap_handoff_defers_next_round_launch_for_studio_self_replacement() {
    use dmrun_studio::operator::supervisor::RoundSwapHandoffHook;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestHandoff {
        triggered: AtomicUsize,
    }
    impl RoundSwapHandoffHook for TestHandoff {
        fn can_handoff(&self, _exiting_id: &str) -> bool {
            true
        }
        fn trigger_handoff(&self, _exiting_id: &str) {
            self.triggered.fetch_add(1, Ordering::AcqRel);
        }
    }

    let root = tempfile::tempdir().unwrap();
    let world = root.path().join("game");
    let instance = fixture(
        root.path(),
        r#"/world
    fps = 20
/world/New()
    if(fexists("next"))
        text2file("started", "second")
        return
    spawn(1)
        while(!fexists("next"))
            sleep(1)
        world.Reboot()
"#,
    );
    let op = &instance.0;
    // Enable auto_start just like production `tianguan13-splurt` so Studio knows the
    // restarted Studio process will launch the next round cleanly once.
    op.store
        .mutate_record("game", true, |r| {
            r.config.auto_start = true;
        })
        .unwrap();
    let handoff = Arc::new(TestHandoff {
        triggered: AtomicUsize::new(0),
    });
    op.set_handoff_hook(handoff.clone());

    let port = op.get_view("game").unwrap().config.http_port;
    let initial = op.supervisor.start("game").unwrap();
    let started = Instant::now();
    loop {
        op.supervisor.poll_telemetry_tick();
        if op
            .get_view("game")
            .unwrap()
            .runtime
            .telemetry
            .is_some_and(|t| t.readiness_verified && t.epoch.is_some())
        {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "initial boot timeout");
        std::thread::sleep(Duration::from_millis(100));
    }

    let mut ws = TcpStream::connect(("127.0.0.1", port)).unwrap();
    ws.set_read_timeout(Some(Duration::from_millis(500))).ok();
    write!(
        ws,
        "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .unwrap();
    let mut resp = [0u8; 256];
    let n = ws.read(&mut resp).unwrap_or(0);
    assert!(std::str::from_utf8(&resp[..n]).unwrap_or("").contains("101"));

    let started = Instant::now();
    loop {
        op.supervisor.poll_telemetry_tick();
        if op
            .get_view("game")
            .unwrap()
            .runtime
            .telemetry
            .is_some_and(|t| t.players > 0)
        {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "player not observed");
        std::thread::sleep(Duration::from_millis(100));
    }

    let deploy = op.deploy_instance("game", Some("round_end")).unwrap();
    assert!(deploy.arm_upgrade.as_ref().is_some_and(|a| a.pending_deploy));

    let started = Instant::now();
    loop {
        op.supervisor.poll_telemetry_tick();
        let rt = op.get_view("game").unwrap().runtime;
        if rt
            .telemetry
            .as_ref()
            .and_then(|t| t.last_drain_result.as_ref())
            .is_some_and(|(_, result)| result == "armed_round_end")
        {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "round_end not armed");
        std::thread::sleep(Duration::from_millis(100));
    }

    // Trigger natural world.Reboot(): Studio must defer launching the next round to
    // the restarted Studio process instead of spawning a doomed child under old Studio.
    std::fs::write(world.join("next"), "go").unwrap();
    let started = Instant::now();
    loop {
        if handoff.triggered.load(Ordering::Acquire) > 0 {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(15), "handoff never triggered");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(handoff.triggered.load(Ordering::Acquire), 1);
    assert!(!op.supervisor.is_running("game"), "old Studio must NOT spawn a doomed successor");
    assert!(!world.join("second").exists(), "second round must not have booted under old Studio");
    let rt = op.get_view("game").unwrap().runtime;
    assert_eq!(rt.state, "stopped");
    assert!(!rt.pending_deploy);
    assert_eq!(rt.deployment.phase, "active");
    assert_eq!(rt.deployment.blocked, None);
    assert_eq!(rt.pid, None);
    let _ = initial;
    drop(ws);
}

#[cfg(unix)]
#[test]
fn arm_staged_engine_upgrades_refreshes_pending_plan_to_latest_staged_binary() {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let world = root.path().join("game");
    std::fs::create_dir(&world).unwrap();
    std::fs::write(
        world.join("round.dme"),
        r#"/world
    fps = 20
/world/New()
    if(fexists("next"))
        text2file("started", "second")
        return
    spawn(1)
        while(!fexists("next"))
            sleep(1)
        world.Reboot()
"#,
    )
    .unwrap();

    // Create 3 distinct wrapper executables pointing to the real dmrun binary so each
    // staged release has a unique SHA-256 and supports the real control protocol.
    let real_dmrun = env!("CARGO_BIN_EXE_dmrun");
    let make_wrapper = |name: &str| {
        let dir = root.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dmrun");
        std::fs::write(&path, format!("#!/bin/sh\n# release {name}\nexec \"{real_dmrun}\" \"$@\"\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    };
    let v1_dir = make_wrapper("v1");
    let v2_dir = make_wrapper("v2");
    let v3_dir = make_wrapper("v3");
    let active_link = root.path().join("game-active");
    std::os::unix::fs::symlink(&v1_dir, &active_link).unwrap();
    let flip = |target: &std::path::Path| {
        let tmp = root.path().join("game-active.new");
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(target, &tmp).unwrap();
        std::fs::rename(&tmp, &active_link).unwrap();
    };

    let port = alloc_unique_port();
    let op = OperatorManager::new(
        root.path().join("studio"),
        Some(active_link.join("dmrun")),
        Arc::new(AtomicBool::new(false)),
        false,
    )
    .unwrap();
    let _guard = Shutdown(Arc::clone(&op));
    op.store
        .create(CreateInstanceRequest {
            id: Some("game".into()),
            name: "Round".into(),
            worktree_dir: Some(world.to_str().unwrap().to_owned()),
            dme_path: Some("round.dme".into()),
            bind_addr: Some("127.0.0.1".into()),
            http_port: Some(port),
            auto_deploy_mode: Some("hot_reload".into()),
            extra_args: Some(vec!["--no-hub".into()]),
            no_cache: Some(true),
            auto_restart: Some(true),
            ..Default::default()
        })
        .unwrap();

    let initial = op.supervisor.start("game").unwrap();
    let started = Instant::now();
    let first_epoch = loop {
        op.supervisor.poll_telemetry_tick();
        if let Some(t) = op
            .get_view("game")
            .unwrap()
            .runtime
            .telemetry
            .filter(|t| t.readiness_verified && t.epoch.is_some())
        {
            break t.epoch.unwrap();
        }
        assert!(started.elapsed() < Duration::from_secs(20), "initial boot timeout");
        std::thread::sleep(Duration::from_millis(100));
    };

    let mut ws = TcpStream::connect(("127.0.0.1", port)).unwrap();
    ws.set_read_timeout(Some(Duration::from_millis(500))).ok();
    write!(
        ws,
        "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .unwrap();
    let mut resp = [0u8; 256];
    let n = ws.read(&mut resp).unwrap_or(0);
    assert!(std::str::from_utf8(&resp[..n]).unwrap_or("").contains("101"));

    let started = Instant::now();
    loop {
        op.supervisor.poll_telemetry_tick();
        if op
            .get_view("game")
            .unwrap()
            .runtime
            .telemetry
            .is_some_and(|t| t.players > 0)
        {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "player not observed");
        std::thread::sleep(Duration::from_millis(100));
    }

    // 1. Stage v2 and auto-arm round-end upgrade -> waits for round end.
    flip(&v2_dir);
    let armed_v2 = op.arm_staged_engine_upgrades();
    assert_eq!(armed_v2, vec!["game".to_string()]);
    let v2_sha = op
        .get_view("game")
        .unwrap()
        .runtime
        .deployment
        .candidate_sha256
        .clone()
        .unwrap();

    let started = Instant::now();
    loop {
        op.supervisor.poll_telemetry_tick();
        let rt = op.get_view("game").unwrap().runtime;
        if rt
            .telemetry
            .as_ref()
            .and_then(|t| t.last_drain_result.as_ref())
            .is_some_and(|(_, result)| result == "armed_round_end")
        {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "round_end not armed");
        std::thread::sleep(Duration::from_millis(100));
    }

    // 2. Stage v3 during the SAME round -> MUST refresh the queued target from v2 to v3!
    flip(&v3_dir);
    let armed_v3 = op.arm_staged_engine_upgrades();
    assert_eq!(armed_v3, vec!["game".to_string()]);
    let v3_sha = op
        .get_view("game")
        .unwrap()
        .runtime
        .deployment
        .candidate_sha256
        .clone()
        .unwrap();
    assert_ne!(v3_sha, v2_sha, "candidate_sha256 must refresh to latest v3 binary");

    // 3. Trigger natural world.Reboot() -> successor MUST activate directly on v3 (not stale v2)!
    std::fs::write(world.join("next"), "go").unwrap();
    let started = Instant::now();
    loop {
        op.supervisor.poll_telemetry_tick();
        let rt = op.get_view("game").unwrap().runtime;
        if rt.telemetry.as_ref().is_some_and(|t| {
            t.readiness_verified
                && t.epoch.is_some_and(|e| e != first_epoch)
                && rt.pid.is_some_and(|p| p != initial)
        }) {
            assert_eq!(rt.deployment.active_sha256.as_deref(), Some(v3_sha.as_str()));
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(25), "v3 successor not ready: {:?}", rt);
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(ws);
    assert!(op.supervisor.stop("game").unwrap());
}

#[cfg(windows)]
#[test]
fn held_reboot_cannot_launch_an_untracked_replacement() {
    let root = tempfile::tempdir().unwrap();
    let instance = fixture(
        root.path(),
        r#"/world/New()
    if(!fexists("once"))
        text2file("started", "once")
        spawn(1)
            world.Reboot()
"#,
    );
    let op = &instance.0;
    assert!(op.deploy_instance("game", Some("immediate")).is_err());
    assert!(root.path().join("game/once").exists());
    assert!(!op.supervisor.is_running("game"));
    let state = op.get_view("game").unwrap().runtime;
    assert!(state.deployment.retry_held);
    assert_eq!(state.deployment.blocked.as_deref(), Some("startup_failed"));
}
