use std::io::Cursor;
use std::path::PathBuf;

use dmrun_lsp::mcp::{McpConfig, McpServer};
use serde_json::{json, Value};

fn run_mcp_exchange(config: McpConfig, requests: &[Value]) -> Vec<Value> {
    let mut input = String::new();
    for req in requests {
        input.push_str(&serde_json::to_string(req).unwrap());
        input.push('\n');
    }
    let mut reader = Cursor::new(input.into_bytes());
    let mut out = Vec::new();
    let mut server = McpServer::new(config);
    server.run(&mut reader, &mut out).expect("mcp run");

    let text = String::from_utf8(out).expect("utf8 output");
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("valid json line"))
        .collect()
}

fn call_tool(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments
        }
    })
}

#[test]
fn mcp_initialize_list_and_semantic_atelier_engine_tools_work_end_to_end() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let hello_dir = repo_root.join("examples/hello");

    let responses = run_mcp_exchange(
        McpConfig {
            workspace_root: Some(hello_dir.clone()),
            engine_source_path: Some(repo_root.clone()),
            ..Default::default()
        },
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26", "capabilities": {} }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            }),
            call_tool(3, "dm_workspace_info", json!({})),
            call_tool(4, "dm_diagnostics", json!({})),
            call_tool(5, "dm_type_info", json!({ "type_path": "/mob" })),
            call_tool(6, "dm_symbol_search", json!({ "query": "world", "limit": 10 })),
            call_tool(7, "dm_engine_source", json!({ "kind": "proc", "name": "animate" })),
            call_tool(8, "dm_dmi_inspect", json!({ "action": "list" })),
            call_tool(9, "dm_dmm_inspect", json!({ "action": "list" })),
        ],
    );

    assert_eq!(responses.len(), 9, "notification must not emit a response");

    // 1. initialize
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "dmrun-mcp");
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");

    // 2. tools/list
    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 16);
    for expected in [
        "dm_workspace_info",
        "dm_diagnostics",
        "dm_type_info",
        "dm_symbol_search",
        "dm_inspect_position",
        "dm_references",
        "dm_engine_source",
        "dm_dmm_lint",
        "dm_dmm_inspect",
        "dm_dmm_patch",
        "dm_dmi_inspect",
        "dm_gags_inspect",
        "dm_run_headless",
        "dm_hot_reload",
        "dm_inspect_artifact",
        "dm_debug_session",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == expected),
            "missing tool {expected}"
        );
    }

    // 3. dm_workspace_info
    assert_eq!(responses[2]["result"]["isError"], false);
    let ws_info = &responses[2]["result"]["structuredContent"];
    assert!(ws_info["dme_path"].as_str().unwrap().ends_with("hello.dme"));
    assert!(ws_info["stats"]["types"].as_u64().unwrap() > 0);

    // 4. dm_diagnostics
    assert_eq!(responses[3]["result"]["isError"], false);
    assert_eq!(
        responses[3]["result"]["structuredContent"]["total_errors"],
        0
    );

    // 5. dm_type_info
    assert_eq!(responses[4]["result"]["isError"], false);
    assert_eq!(
        responses[4]["result"]["structuredContent"]["type_path"],
        "/mob"
    );

    // 6. dm_symbol_search
    assert_eq!(responses[5]["result"]["isError"], false);

    // 7. dm_engine_source
    assert_eq!(responses[6]["result"]["isError"], false);
    assert_eq!(responses[6]["result"]["structuredContent"]["found"], true);
    assert!(responses[6]["result"]["structuredContent"]["snippet"]
        .as_str()
        .unwrap()
        .len()
        > 10);

    // 8. dm_dmi_inspect list
    assert_eq!(responses[7]["result"]["isError"], false);
    assert!(
        responses[7]["result"]["structuredContent"]["total"]
            .as_u64()
            .unwrap()
            > 0
    );

    // 9. dm_dmm_inspect list
    assert_eq!(responses[8]["result"]["isError"], false);
}

#[test]
fn mcp_dmm_create_lint_inspect_and_dmi_create_in_temp_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().to_path_buf();
    std::fs::write(
        ws.join("world.dme"),
        concat!(
            "/area/test\n",
            "/turf/floor\n",
            "/obj/crate\n",
            "    var/label = \"box\"\n",
        ),
    )
    .unwrap();

    let responses = run_mcp_exchange(
        McpConfig {
            workspace_root: Some(ws.clone()),
            ..Default::default()
        },
        &[
            call_tool(
                1,
                "dm_dmi_inspect",
                json!({
                    "action": "create",
                    "path": "icons/box.dmi",
                    "width": 32,
                    "height": 32,
                    "initial_state": "closed",
                    "dirs": 4,
                    "frames": 1
                }),
            ),
            call_tool(
                2,
                "dm_dmi_inspect",
                json!({
                    "action": "inspect",
                    "path": "icons/box.dmi"
                }),
            ),
            call_tool(
                3,
                "dm_dmm_patch",
                json!({
                    "action": "create",
                    "path": "maps/demo.dmm",
                    "width": 4,
                    "height": 4,
                    "turf": "/turf/floor",
                    "area": "/area/test"
                }),
            ),
            call_tool(
                4,
                "dm_dmm_lint",
                json!({
                    "path": "maps/demo.dmm",
                    "z": 1,
                    "dme": "world.dme"
                }),
            ),
            call_tool(
                5,
                "dm_dmm_inspect",
                json!({
                    "action": "tile",
                    "path": "maps/demo.dmm",
                    "x": 2,
                    "y": 2,
                    "z": 1
                }),
            ),
        ],
    );

    for (idx, resp) in responses.iter().enumerate() {
        assert_eq!(
            resp["result"]["isError"], false,
            "step {} failed: {}",
            idx + 1,
            resp
        );
    }
    assert_eq!(
        responses[1]["result"]["structuredContent"]["states"][0]["name"],
        "closed"
    );
    assert_eq!(
        responses[1]["result"]["structuredContent"]["states"][0]["dirs"],
        4
    );
    assert_eq!(
        responses[3]["result"]["structuredContent"]["summary"]["errors"],
        0
    );
    assert!(
        responses[4]["result"]["structuredContent"]["prefabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["path"] == "/turf/floor")
    );
}

#[test]
fn mcp_hot_reload_posts_to_admin_endpoint_with_optional_token_and_path() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let n = stream.read(&mut buf).unwrap();
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let body = r#"{"ok":true,"procs_reloaded":2,"assets_reloaded":1,"reload_ms":3.5}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).unwrap();
        req
    });

    let responses = run_mcp_exchange(
        McpConfig::default(),
        &[call_tool(
            1,
            "dm_hot_reload",
            json!({
                "url": format!("http://{addr}"),
                "token": "secret-tok",
                "path": "code/door.dm"
            }),
        )],
    );

    let captured_req = server_thread.join().unwrap();
    assert!(captured_req.starts_with("POST /admin/reload?path=code/door.dm HTTP/1.1"));
    assert!(captured_req.contains("Authorization: Bearer secret-tok"));
    assert_eq!(responses[0]["result"]["isError"], false);
    assert_eq!(responses[0]["result"]["structuredContent"]["status"], 200);
    assert_eq!(
        responses[0]["result"]["structuredContent"]["report"]["procs_reloaded"],
        2
    );
}
