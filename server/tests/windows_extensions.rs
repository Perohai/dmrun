//! Windows extension tests using an operator-selected worker and test libraries.
#![cfg(windows)]

use std::fs;
use std::process::Command;

fn run(game: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dmrun"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("DMRUN_") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(game)
        .args(["run", "worker.dme", "--headless", "--fast", "--ticks", "4"]);
    cmd
}

#[test]
#[ignore = "requires an explicitly chosen trusted DreamLuau 0.1.2 DLL and Windows BYONDAPI host"]
fn dreamluau_executes_callbacks_and_coroutines() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("worker.dme"), r#"
#define LUA(func) call_ext("dreamluau.dll", "byond:" + #func)
/proc/_hascall(object, name)
    return hascall(object, name)

/proc/report(state, list/args_from_lua)
    world.log << "callback [state] [args_from_lua.Join(" ")]"

/proc/check_result(label, list/data)
    if(!islist(data))
        world.log << "diagnostic [label] [data]"
        return
    var/list/values = data["return_values"]
    world.log << "[label] [data["status"]] [values?.Join(",")] [data["message"]]"

/world/New()
    LUA(set_execution_limit_secs)(2)
    LUA(set_print_wrapper)("/proc/report")
    var/handle = load_ext("dreamluau", "byond:new_state")
    var/id = call_ext(handle)()
    world.log << "id [id]"
    check_result("compute", LUA(load)(id, "print('Привет', 'мир') function plus(a,b) return a+b end return 6*7", "test"))
    check_result("call", LUA(call_function)(id, list("plus"), list(19,23)))
    check_result("pause", LUA(load)(id, "sleep() return 7", "test"))
    check_result("awake", LUA(awaken)(id))
    check_result("pause2", LUA(load)(id, "return coroutine.yield(11)", "test"))
    check_result("resume", LUA(resume)(id, 0, list(17)))
    var/obj/device = new
    device.name = "Комета"
    LUA(set_usr)(device)
    check_result("read", LUA(load)(id, "return dm.usr.name", "test"))
    LUA(clear_ref_userdata)(device)
    check_result("invalid", LUA(load)(id, "return )", "test"))
    LUA(kill_state)(id)
    world.log << "complete"
"#).unwrap();
    let result = run(dir.path())
        .env(
            "DMRUN_EXTENSION_DIR",
            std::env::var_os("DMRUN_TEST_EXTENSION_DIR").unwrap(),
        )
        .env(
            "DMRUN_EXTENSION_HOST",
            std::env::var_os("DMRUN_TEST_EXTENSION_HOST").unwrap(),
        )
        .output()
        .unwrap();
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.status.success(), "{log}");
    for expected in [
        "id 0",
        "callback 0 Привет мир",
        "compute finished 42",
        "call finished 42",
        "pause sleep",
        "awake finished 7",
        "pause2 yield 11",
        "resume finished 17",
        "read finished Комета",
        "diagnostic invalid syntax error",
        "complete",
    ] {
        assert!(log.contains(expected), "missing {expected}: {log}");
    }
}

#[test]
#[ignore = "requires build-windows.ps1 -BuildTestExtension"]
fn classic_and_typed_calls_use_the_same_windows_worker() {
    let dir = tempfile::tempdir().unwrap();
    let host = std::path::PathBuf::from(std::env::var_os("DMRUN_TEST_EXTENSION_HOST").unwrap());
    fs::write(
        dir.path().join("worker.dme"),
        r#"
/world/New()
    var/msg = call_ext("callback_test.dll", "echo")("hello")
    var/handle = load_ext("callback_test", "byond:count_items")
    var/count = call_ext(handle)(list(1, 2, 3))
    var/bare = call_ext("libcallback_test", "echo")("bare")
    var/unix = call_ext("./libcallback_test.so", "echo")("unix")
    world.log << "worker [msg] [count] [bare] [unix]"
"#,
    )
    .unwrap();
    let result = run(dir.path())
        .env(
            "DMRUN_EXTENSION_DIR",
            host.parent().unwrap().join("test-extensions"),
        )
        .env("DMRUN_EXTENSION_HOST", host)
        .output()
        .unwrap();
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        result.status.success() && log.contains("worker hello 3 bare unix"),
        "{log}"
    );
}
