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
    assert_eq!(tools.len(), 19);
    for expected in [
        "dm_workspace_info",
        "dm_diagnostics",
        "dm_type_info",
        "dm_symbol_search",
        "dm_inspect_position",
        "dm_signal_graph",
        "dm_references",
        "dm_rename",
        "dm_engine_source",
        "dm_dmm_lint",
        "dm_dmm_inspect",
        "dm_dmm_patch",
        "dm_dmi_inspect",
        "dm_gags_inspect",
        "dm_run_headless",
        "dm_hot_reload",
        "dm_live_world",
        "dm_inspect_artifact",
        "dm_debug_session",
    ] {
        let tool = tools
            .iter()
            .find(|t| t["name"] == expected)
            .unwrap_or_else(|| panic!("missing tool {expected}"));
        assert!(
            tool["annotations"].is_object(),
            "tool {expected} missing MCP annotations"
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

#[test]
fn mcp_prompts_auto_refresh_normalized_refs_overrides_rename_and_visual_pngs() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().to_path_buf();
    std::fs::write(
        ws.join("world.dme"),
        "#include \"code.dm\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("code.dm"),
        concat!(
            "/area/test\n",
            "/turf/floor\n",
            "/obj/machine\n",
            "\tvar/power_level = 10\n",
            "\tproc/pulse()\n",
            "\t\tpower_level += 1\n",
            "/obj/machine/generator\n",
            "\tpulse()\n",
            "\t\t..()\n",
            "\t\tpower_level += 5\n",
        ),
    )
    .unwrap();

    // 1. Test prompts/list, prompts/get, proc_overrides, normalized 1-based refs, visual DMI & DMM minimap, and dm_rename.
    let responses = run_mcp_exchange(
        McpConfig {
            workspace_root: Some(ws.clone()),
            ..Default::default()
        },
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "prompts/list", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "prompts/get", "params": { "name": "dm_lint_map", "arguments": { "path": "maps/demo.dmm", "z": "1" } } }),
            call_tool(
                3,
                "dm_type_info",
                json!({
                    "type_path": "/obj/machine",
                    "proc_overrides": "pulse",
                    "filter": "power"
                }),
            ),
            call_tool(
                4,
                "dm_references",
                json!({
                    "file": "code.dm",
                    "line": 4,
                    "column": 8
                }),
            ),
            call_tool(
                5,
                "dm_dmi_inspect",
                json!({
                    "action": "create",
                    "path": "icons/gen.dmi",
                    "width": 32,
                    "height": 32,
                    "initial_state": "on",
                    "dirs": 1,
                    "frames": 1
                }),
            ),
            call_tool(
                6,
                "dm_dmi_inspect",
                json!({
                    "action": "render",
                    "path": "icons/gen.dmi",
                    "state": "on",
                    "scale": 4
                }),
            ),
            call_tool(
                7,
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
                8,
                "dm_dmm_inspect",
                json!({
                    "action": "summary",
                    "path": "maps/demo.dmm",
                    "z": 1
                }),
            ),
            call_tool(
                9,
                "dm_rename",
                json!({
                    "file": "code.dm",
                    "line": 4,
                    "column": 8,
                    "new_name": "charge_level",
                    "dry_run": false
                }),
            ),
        ],
    );

    // Prompts
    let prompts = responses[0]["result"]["prompts"].as_array().unwrap();
    assert_eq!(prompts.len(), 4);
    assert!(responses[1]["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("maps/demo.dmm"));

    // proc_overrides & filter
    let ti = &responses[2]["result"]["structuredContent"];
    assert_eq!(ti["vars_count"], 1);
    assert_eq!(ti["proc_overrides_count"], 2);

    // 1-based normalized references with source preview
    let refs = responses[3]["result"]["structuredContent"]["references"]
        .as_array()
        .unwrap();
    assert!(
        refs.len() >= 2,
        "expected >=2 references, got response: {}",
        responses[3]
    );
    assert_eq!(refs[0]["file"], "code.dm");
    assert_eq!(refs[0]["line"], 4);
    assert!(refs[0]["preview"].as_str().unwrap().contains("power_level"));

    // DMI render returns native MCP image/png content block (upscaled 32x4 = 128)
    assert_eq!(responses[5]["result"]["isError"], false);
    let dmi_content = responses[5]["result"]["content"].as_array().unwrap();
    assert_eq!(dmi_content.len(), 2);
    assert_eq!(dmi_content[1]["type"], "image");
    assert_eq!(dmi_content[1]["mimeType"], "image/png");
    assert_eq!(responses[5]["result"]["structuredContent"]["output_width"], 128);

    // DMM summary strips base64 from text JSON and attaches native MCP image/png block
    assert_eq!(responses[7]["result"]["isError"], false);
    let dmm_content = responses[7]["result"]["content"].as_array().unwrap();
    assert_eq!(dmm_content.len(), 2);
    assert_eq!(dmm_content[1]["type"], "image");
    assert_eq!(dmm_content[1]["mimeType"], "image/png");
    assert!(responses[7]["result"]["structuredContent"].get("minimap_png_base64").is_none());
    assert_eq!(responses[7]["result"]["structuredContent"]["minimap_image_attached"], true);

    // dm_rename actually updated code.dm on disk
    assert_eq!(responses[8]["result"]["isError"], false);
    assert_eq!(responses[8]["result"]["structuredContent"]["applied"], true);
    let updated = std::fs::read_to_string(ws.join("code.dm")).unwrap();
    assert!(updated.contains("var/charge_level = 10"));
    assert!(updated.contains("charge_level += 5"));
    assert!(!updated.contains("power_level"));

    // 2. Test automatic file-mtime cache invalidation on a single persistent McpServer!
    let mut server = McpServer::new(McpConfig {
        workspace_root: Some(ws.clone()),
        ..Default::default()
    });
    let call_once = |srv: &mut McpServer, req: Value| -> Value {
        let mut inp = Cursor::new(format!("{req}\n").into_bytes());
        let mut out = Vec::new();
        srv.run(&mut inp, &mut out).unwrap();
        serde_json::from_slice(&out).unwrap()
    };

    let clean = call_once(&mut server, call_tool(10, "dm_diagnostics", json!({})));
    assert_eq!(clean["result"]["structuredContent"]["total_errors"], 0);

    // Edit file on disk (change length so stamp changes even within same filesystem tick)
    std::fs::write(ws.join("code.dm"), "/obj/broken\n\tproc/bad(\n\t\t\n").unwrap();
    // Call dm_diagnostics WITHOUT refresh=true -> must auto-detect disk edit!
    let dirty = call_once(&mut server, call_tool(11, "dm_diagnostics", json!({})));
    assert!(
        dirty["result"]["structuredContent"]["total_errors"]
            .as_u64()
            .unwrap()
            > 0,
        "expected auto-refresh to detect syntax error without explicit refresh=true"
    );
}

#[test]
fn mcp_live_world_dispatches_vv_and_profiler_endpoints() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let mut seen = Vec::new();
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let first_line = req.lines().next().unwrap_or("").to_owned();
            seen.push(first_line.clone());
            let body = if first_line.starts_with("GET /admin/vv/tile?x=10&y=20&z=1") {
                r#"{"ok":true,"turf":{"id":9,"type":"/turf/open"}}"#
            } else if first_line.starts_with("POST /admin/vv/set") {
                r#"{"ok":true,"updated":true}"#
            } else if first_line.starts_with("POST /admin/profile/stop?format=json") {
                r#"{"ok":true,"ticks":{"count":50,"mean_ms":1.8}}"#
            } else {
                r#"{"ok":false}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
        seen
    });

    let responses = run_mcp_exchange(
        McpConfig::default(),
        &[
            call_tool(
                1,
                "dm_live_world",
                json!({
                    "action": "vv_tile",
                    "url": format!("http://{addr}"),
                    "x": 10,
                    "y": 20,
                    "z": 1
                }),
            ),
            call_tool(
                2,
                "dm_live_world",
                json!({
                    "action": "vv_set",
                    "url": format!("http://{addr}"),
                    "id": 9,
                    "key": "health",
                    "value": "100"
                }),
            ),
            call_tool(
                3,
                "dm_live_world",
                json!({
                    "action": "profile_stop",
                    "url": format!("http://{addr}"),
                    "format": "json"
                }),
            ),
        ],
    );

    let seen = server_thread.join().unwrap();
    assert_eq!(seen.len(), 3);
    for (i, r) in responses.iter().enumerate() {
        assert_eq!(r["result"]["isError"], false, "call {i} failed: {r}");
        assert_eq!(r["result"]["structuredContent"]["status"], 200);
    }
    assert_eq!(
        responses[0]["result"]["structuredContent"]["result"]["turf"]["type"],
        "/turf/open"
    );
    assert_eq!(
        responses[2]["result"]["structuredContent"]["result"]["ticks"]["count"],
        50
    );
}

#[test]
fn mcp_agent_friction_regressions_interpolation_symbol_hint_and_dm_literal_coercion() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().to_path_buf();
    std::fs::write(ws.join("world.dme"), "#include \"door.dm\"\n").unwrap();
    std::fs::write(
        ws.join("door.dm"),
        concat!(
            "/obj/door\n",
            "\tvar/base_state = \"airlock\"\n",
            "\tproc/open_door()\n",
            "\t\ticon_state = \"[base_state]_open\"\n",
            "/obj/door/command\n",
            "\tbase_state = \"cmd\"\n",
        ),
    )
    .unwrap();

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();

    let responses = run_mcp_exchange(
        McpConfig {
            workspace_root: Some(ws.clone()),
            engine_source_path: Some(repo_root),
            ..Default::default()
        },
        &[
            // 1. Inspect `/obj/door/command` passing column=1 (leading `/`) -> must auto-snap to `command`!
            call_tool(1, "dm_inspect_position", json!({ "file": "door.dm", "line": 5, "column": 1 })),
            // 2. Inspect `var/base_state` declaration using `symbol` (no column!) -> must resolve hover!
            call_tool(2, "dm_inspect_position", json!({ "file": "door.dm", "line": 2, "symbol": "base_state" })),
            // 3. References to `base_state` must include string interpolation `"[base_state]_open"` on line 4!
            call_tool(3, "dm_references", json!({ "file": "door.dm", "line": 2, "symbol": "base_state" })),
            // 4. Rename `base_state` -> `prefix_state` must also update line 4 interpolation!
            call_tool(
                4,
                "dm_rename",
                json!({ "file": "door.dm", "line": 2, "symbol": "base_state", "new_name": "prefix_state", "dry_run": false }),
            ),
            // 5. Engine source lookup for `view` must not truncate at 4 lines of `parse_spatial_args`!
            call_tool(5, "dm_engine_source", json!({ "kind": "proc", "name": "view", "max_lines": 40 })),
        ],
    );

    for (i, r) in responses.iter().enumerate() {
        assert_eq!(r["result"]["isError"], false, "step {} failed: {}", i + 1, r);
    }
    assert!(
        responses[0]["result"]["structuredContent"]["hover"]
            .as_str()
            .unwrap_or("")
            .contains("/obj/door/command"),
        "leading `/` did not snap to leaf type: {}",
        responses[0]
    );
    assert!(
        responses[1]["result"]["structuredContent"]["hover"]
            .as_str()
            .unwrap_or("")
            .contains("base_state"),
        "var/ declaration inspect failed: {}",
        responses[1]
    );
    let ref_lines: Vec<u64> = responses[2]["result"]["structuredContent"]["references"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["line"].as_u64())
        .collect();
    assert!(
        ref_lines.contains(&2) && ref_lines.contains(&4) && ref_lines.contains(&6),
        "expected references on lines 2, 4 (interpolation), and 6; got {:?}",
        ref_lines
    );
    let updated = std::fs::read_to_string(ws.join("door.dm")).unwrap();
    assert!(
        updated.contains("\"[prefix_state]_open\""),
        "dm_rename missed string interpolation:\n{updated}"
    );
    let view_snippet = responses[4]["result"]["structuredContent"]["snippet"]
        .as_str()
        .unwrap_or("");
    assert!(
        view_snippet.lines().count() >= 6,
        "engine_source snippet unexpectedly truncated:\n{view_snippet}"
    );
}

#[test]
fn mcp_detects_same_file_duplicate_proc_and_scopes_implementations_to_subtree() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().to_path_buf();
    std::fs::write(ws.join("world.dme"), "#include \"doors.dm\"\n").unwrap();
    std::fs::write(
        ws.join("doors.dm"),
        concat!(
            "/atom/proc/Initialize(mapload)\n",
            "\treturn 1\n",
            "/obj/screen/Initialize(mapload)\n",
            "\treturn 1\n",
            "/obj/door/tram/Initialize(mapload)\n",
            "\treturn 1\n",
            "/obj/door/tram/Initialize(mapload, extra)\n",
            "\treturn 2\n",
            "/obj/door/tram/sub/Initialize(mapload)\n",
            "\treturn 3\n",
        ),
    )
    .unwrap();

    let responses = run_mcp_exchange(
        McpConfig {
            workspace_root: Some(ws.clone()),
            ..Default::default()
        },
        &[
            call_tool(1, "dm_diagnostics", json!({ "source": "dmrun-lang" })),
            call_tool(
                2,
                "dm_inspect_position",
                json!({ "file": "doors.dm", "line": 5, "symbol": "Initialize" }),
            ),
        ],
    );

    // 1. Same-file duplicate `/obj/door/tram/Initialize` must be flagged as a compiler warning!
    let diags = responses[0]["result"]["structuredContent"]["diagnostics"]
        .as_array()
        .unwrap();
    assert!(
        diags.iter().any(|d| d["severity"] == "warning"
            && d["message"]
                .as_str()
                .unwrap_or("")
                .contains("duplicate proc definition '/obj/door/tram/Initialize'")),
        "expected same-file duplicate proc warning, got: {:?}",
        diags
    );

    // 2. Implementations on `/obj/door/tram/Initialize` must stay scoped to `/obj/door/tram` subtree
    // and NOT include unrelated `/obj/screen/Initialize`!
    let impls = responses[1]["result"]["structuredContent"]["implementations"]
        .as_array()
        .unwrap();
    let impl_lines: Vec<u64> = impls.iter().filter_map(|i| i["line"].as_u64()).collect();
    assert!(
        impl_lines.contains(&5) && impl_lines.contains(&7) && impl_lines.contains(&9),
        "expected tram subtree implementations on lines 5, 7, 9; got {:?}",
        impl_lines
    );
    assert!(
        !impl_lines.contains(&3),
        "unrelated /obj/screen/Initialize leaked into tram implementations: {:?}",
        impl_lines
    );
}

#[test]
fn mcp_call_graph_dmm_placements_and_unit_tests_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().to_path_buf();
    std::fs::create_dir_all(ws.join("maps")).unwrap();
    std::fs::write(ws.join("world.dme"), "#include \"gen.dm\"\n").unwrap();
    std::fs::write(
        ws.join("gen.dm"),
        concat!(
            "/obj/machinery/generator/proc/boot()\n",
            "\treturn 1\n",
            "/obj/machinery/generator/proc/pulse()\n",
            "\treturn boot()\n",
            "/datum/unit_test/proc/Run()\n",
            "\treturn\n",
            "/datum/unit_test/gen_check/Run()\n",
            "\treturn\n",
        ),
    )
    .unwrap();
    std::fs::write(
        ws.join("maps/deck.dmm"),
        concat!(
            "\"aa\" = (\n/obj/machinery/generator,\n/turf/space,\n/area/space)\n",
            "\n(1,1,1) = {\"\naa\n\"}\n",
        ),
    )
    .unwrap();

    let responses = run_mcp_exchange(
        McpConfig {
            workspace_root: Some(ws.clone()),
            ..Default::default()
        },
        &[
            call_tool(1, "dm_workspace_info", json!({ "include_unit_tests": true })),
            call_tool(
                2,
                "dm_signal_graph",
                json!({ "action": "call_graph", "file": "gen.dm", "line": 1, "column": 31, "depth": 2 }),
            ),
            call_tool(
                3,
                "dm_dmm_inspect",
                json!({ "action": "placements", "type_path": "/obj/machinery/generator" }),
            ),
        ],
    );

    let ut = &responses[0]["result"]["structuredContent"]["unit_tests"];
    assert_eq!(ut["total"], json!(1), "expected 1 discovered unit test: {ut}");
    assert_eq!(ut["tests"][0]["type_path"], json!("/datum/unit_test/gen_check"));

    let cg = &responses[1]["result"]["structuredContent"];
    assert!(
        cg["nodes"].as_array().unwrap().len() >= 2 && !cg["edges"].as_array().unwrap().is_empty(),
        "expected populated MCP call_graph: {cg}"
    );

    let pl = &responses[2]["result"]["structuredContent"];
    assert_eq!(pl["total_maps_matched"], json!(1), "expected 1 matched map: {pl}");
    assert_eq!(pl["total_placements"], json!(1));
}
