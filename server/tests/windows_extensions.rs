//! End-to-end coverage of Windows extension selection and the optional x86 worker.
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
        .args(["run", "tgstation.dme", "--headless", "--fast", "--ticks", "4"]);
    cmd
}

#[test]
fn tg_uses_its_lua_switch_only_without_an_extension_root() {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path();
    fs::write(
        game.join("tgstation.dme"),
        r#"
/world/New()
#ifdef DISABLE_DREAMLUAU
    world.log << "lua switched off"
#else
    world.log << "lua available"
#endif
"#,
    )
    .unwrap();
    let helpers = game.join("code/__HELPERS");
    fs::create_dir_all(&helpers).unwrap();
    let check = |cmd: &mut Command, expected: &str| {
        let result = cmd.output().unwrap();
        let err = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{err}");
        assert!(String::from_utf8_lossy(&result.stdout).contains(expected), "{err}");
    };
    check(&mut run(game), "lua available");
    fs::write(helpers.join("_dreamluau.dm"), "").unwrap();
    check(&mut run(game), "lua switched off");
    check(run(game).env("DMRUN_EXTENSION_DIR", game), "lua available");
    check(run(game).env("DMRUN_EXTENSION_GAME_DIR", "1"), "lua available");
    check(
        run(game)
            .env("DMRUN_EXTENSION_DIR", game)
            .args(["-D", "DISABLE_DREAMLUAU"]),
        "lua switched off",
    );
    check(&mut run(game), "lua switched off");
}

#[test]
fn exists_sees_changes_after_the_async_writer_starts() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("tgstation.dme"),
        r#"
/world/New()
    text2file("data", "probe.log")
    world.log << "initial [fexists("other.txt")] [fexists("probe.log")]"
    fcopy("probe.log", "other.txt")
    world.log << "copied [fexists("other.txt")] [call_ext("rust_g", "file_exists")("other.txt")]"
    fdel("other.txt")
    world.log << "deleted [fexists("other.txt")] [call_ext("rust_g", "file_exists")("other.txt")]"
"#,
    )
    .unwrap();
    let result = run(dir.path()).output().unwrap();
    let log = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success() && log.contains("initial 0 1"), "{log}");
    assert!(
        log.contains("copied 1 true") && log.contains("deleted 0 false"),
        "{log}"
    );
}

#[test]
#[ignore = "requires an explicitly chosen trusted DreamLuau 0.1.2 DLL and Windows BYONDAPI host"]
fn dreamluau_executes_callbacks_and_coroutines() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("tgstation.dme"), r#"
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
fn typed_callbacks_preserve_pointers_named_arguments_and_nested_lists() {
    let dir = tempfile::tempdir().unwrap();
    let host = std::path::PathBuf::from(std::env::var_os("DMRUN_TEST_EXTENSION_HOST").unwrap());
    fs::write(dir.path().join("tgstation.dme"), r#"
/obj/probe
    var/mark
    New(loc, a, b)
        mark = a * 10 + b
/world/New()
    var/number = 6
    var/list/nested = list(17)
    var/list/items = list(nested, 17, "tail")
    var/obj/probe/p = call_ext("callback_test.dll", "byond:check_callbacks")(&number, /obj/probe, list(null, "b" = 2, "a" = 4), items, nested, "tail")
    if(!istype(p))
        world.log << "failure [p]"
        return
    world.log << "callbacks [number] [p.mark] [items.len] [items[1]]"
"#).unwrap();
    let result = run(dir.path())
        .env("DMRUN_EXTENSION_DIR", host.parent().unwrap().join("test-extensions"))
        .env("DMRUN_EXTENSION_HOST", host)
        .output()
        .unwrap();
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.status.success() && log.contains("callbacks 42 42 1 17"), "{log}");
}
