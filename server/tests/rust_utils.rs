//! Exercise the same extension boundary as DM projects, without a native library.
use std::{fs, path::Path, process::Command, time::Duration};

fn run(dir: &Path, source: &str, ticks: &str) -> String {
    fs::write(dir.join("world.dme"), source).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dmrun"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("DMRUN_") {
            cmd.env_remove(key);
        }
    }
    let result = cmd
        .current_dir(dir)
        .args(["run", "world.dme", "--headless", "--ticks", ticks])
        .output()
        .unwrap();
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.status.success(), "{log}");
    log
}

#[test]
fn text_file_and_symbol_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let log = run(
        dir.path(),
        r##"
/world/New()
    var/lib = "librust_utils"
    var/replace = load_ext(lib, "regex_replace")
    world.log << "version=[call("./librust_utils.so", "get_version")()]"
    world.log << "replace=[call_ext(replace)("Кот и кот", "(кот)", "i", "<$1>")]"
    world.log << "lines=[call_ext(lib, "regex_replace")("a\nb\tc", "\[\n\t\]", "i", "#")]"
    world.log << "bad=[call_ext(lib, "regex_replace")("text", "(", "i", "")]"
    world.log << "latin=[call_ext(lib, "cyrillic_to_latin")("Съешь ещё щей!")]"
    world.log << "cyr=[call_ext(lib, "latin_to_cyrillic")("The quick brown fox jumps over the lazy dog!")]"
    world.log << "write=<[call_ext(lib, "file_write")("AP+A", "data/out.bin", "true")]>"

    var/error = call_ext(lib, "file_write")("???", "data/out.bin", "true")
    world.log << "invalid=[length(error) > 0]"
    call_ext("rust_g", "file_write")("AP+A", "raw.txt", "true")
    try
        load_ext(lib, "uuid_v4")
    catch(var/exception/e)
        world.log << "unrelated export rejected"
"##,
        "2",
    );
    for expected in [
        "version=0.2.0",
        "replace=<Кот> и <кот>",
        "lines=a#b#c",
        "bad=Words replace.",
        "latin=Sieesh' eshchyo shchei!",
        "cyr=Зэ куик броун фокс джумпс овер зэ лазы дог!",
        "write=<>",
        "invalid=1",
        "unrelated export rejected",
    ] {
        assert!(log.contains(expected), "missing {expected}: {log}");
    }
    assert_eq!(fs::read(dir.path().join("data/out.bin")).unwrap(), [0, 255, 128]);
    assert_eq!(fs::read(dir.path().join("raw.txt")).unwrap(), b"AP+A");
}

#[test]
fn http_lifecycle_and_status_codes() {
    let dir = tempfile::tempdir().unwrap();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr());
    let responder = std::thread::spawn(move || {
        for (path, status) in [("/missing", 404), ("/async", 200), ("/fire", 200)] {
            let mut req = server.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            assert_eq!(req.url(), path);
            if path == "/async" {
                let mut body = String::new();
                req.as_reader().read_to_string(&mut body).unwrap();
                assert_eq!(body, "payload");
                assert_eq!(req.method(), &tiny_http::Method::Post);
            }
            req.respond(tiny_http::Response::from_string("reply").with_status_code(status))
                .unwrap();
        }
    });
    let log = run(
        dir.path(),
        &r##"
/world/New()
    var/lib = "librust_utils"
    call_ext(lib, "start_http_client")()
    var/stop_client = load_ext(lib, "shutdown_http_client")
    var/list/missing = json_decode(call_ext(lib, "http_request_blocking")("get", "URL/missing", "", "", ""))
    world.log << "missing=[missing["status_code"]],[missing["body"]]"
    call_ext(stop_client)()
    var/error = call_ext(lib, "http_request_blocking")("get", "URL/off", "", "", "")
    world.log << "stopped=[error]"
    call_ext(lib, "start_http_client")()
    var/job = call_ext(lib, "http_request_async")("post", "URL/async", "payload", "{}", "{}")
    for(var/i in 1 to 30)
        var/result = call_ext(lib, "http_check_request")(job)
        if(result != "NO RESULTS YET")
            var/list/decoded = json_decode(result)
            world.log << "async=[decoded["status_code"]],[decoded["body"]]"
            break
        sleep(1)
    world.log << "fire=[call_ext(lib, "http_request_fire_and_forget")("get", "URL/fire", "", "", "")]"
"##
        .replace("URL", &url),
        "40",
    );
    for expected in [
        "missing=404,reply",
        "stopped=HTTP client is shut down",
        "async=200,reply",
        "fire=ok",
    ] {
        assert!(log.contains(expected), "missing {expected}: {log}");
    }
    responder.join().unwrap();
}
