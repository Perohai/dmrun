use std::fs;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use dmrun_lsp::rpc::{read_message, write_message};
use dmrun_lsp::workspace::{normalize_path, path_to_uri, uri_to_path};
use serde_json::{json, Value};

struct LspClient {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
    notifications: Vec<Value>,
}

impl LspClient {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dmrun-lsp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn dmrun-lsp");
        let stdin = BufWriter::new(child.stdin.take().unwrap());
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            notifications: Vec::new(),
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        write_message(
            &mut self.stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params
            }),
        )
        .expect("write LSP request");
        loop {
            let msg = read_message(&mut self.stdout)
                .expect("read LSP message")
                .expect("unexpected EOF waiting for LSP response");
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                assert!(
                    msg.get("error").is_none(),
                    "LSP request {method} returned error: {msg}"
                );
                return msg.get("result").cloned().unwrap_or(Value::Null);
            }
            self.notifications.push(msg);
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        write_message(
            &mut self.stdin,
            &json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params
            }),
        )
        .expect("write LSP notification");
    }

    fn wait_for_diagnostics_for(&mut self, target_path: &Path) -> Vec<Value> {
        let target = normalize_path(target_path);
        if let Some(pos) = self.notifications.iter().position(|n| {
            n.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
                && n.pointer("/params/uri")
                    .and_then(Value::as_str)
                    .and_then(uri_to_path)
                    .is_some_and(|p| p == target)
        }) {
            let msg = self.notifications.remove(pos);
            return msg
                .pointer("/params/diagnostics")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
        }
        loop {
            let msg = read_message(&mut self.stdout)
                .expect("read LSP notification")
                .expect("unexpected EOF waiting for publishDiagnostics");
            if msg.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
                && msg
                    .pointer("/params/uri")
                    .and_then(Value::as_str)
                    .and_then(uri_to_path)
                    .is_some_and(|p| p == target)
            {
                return msg
                    .pointer("/params/diagnostics")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
            self.notifications.push(msg);
        }
    }

    fn shutdown_and_exit(mut self) {
        let res = self.request("shutdown", Value::Null);
        assert_eq!(res, Value::Null);
        self.notify("exit", Value::Null);
        let status = self.child.wait().expect("wait dmrun-lsp");
        assert!(status.success(), "dmrun-lsp exited with {status}");
    }
}

fn repo_root() -> PathBuf {
    normalize_path(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

#[test]
fn hello_world_lsp_end_to_end() {
    let hello_dir = repo_root().join("examples/hello");
    let world_dm = hello_dir.join("code/world.dm");
    let mobs_dm = hello_dir.join("code/mobs.dm");
    let objs_dm = hello_dir.join("code/objs.dm");
    let helpers_dm = hello_dir.join("code/helpers.dm");
    let hello_dme = hello_dir.join("hello.dme");

    let mut client = LspClient::spawn();

    // 1. initialize + initialized
    let init = client.request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": path_to_uri(&hello_dir).unwrap(),
            "capabilities": {}
        }),
    );
    assert_eq!(init.pointer("/capabilities/definitionProvider"), Some(&json!(true)));
    assert_eq!(init.pointer("/capabilities/hoverProvider"), Some(&json!(true)));
    assert_eq!(init.pointer("/capabilities/documentSymbolProvider"), Some(&json!(true)));
    assert_eq!(init.pointer("/capabilities/workspaceSymbolProvider"), Some(&json!(true)));
    client.notify("initialized", json!({}));

    // 2. didOpen -> publishDiagnostics with zero errors
    let world_text = fs::read_to_string(&world_dm).unwrap();
    let world_uri = path_to_uri(&world_dm).unwrap();
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": world_uri,
                "languageId": "dm",
                "version": 1,
                "text": world_text
            }
        }),
    );
    let diags = client.wait_for_diagnostics_for(&world_dm);
    assert!(diags.is_empty(), "expected clean diagnostics for hello/world.dm, got {diags:?}");

    // 3. Goto-definition: `/mob/player` in world.dm line 3 (0-based line 2: `\tmob = /mob/player`)
    let def_player = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": world_uri },
            "position": { "line": 2, "character": 14 }
        }),
    );
    let def_player_path = uri_to_path(def_player["uri"].as_str().unwrap()).unwrap();
    assert_eq!(def_player_path, normalize_path(&mobs_dm));
    assert_eq!(def_player.pointer("/range/start/line"), Some(&json!(4)));

    // 4. Goto-definition: `/obj/toy` in world.dm line 8 (0-based line 7)
    let world_line7 = world_text.lines().nth(7).unwrap();
    let toy_col = world_line7.find("/obj/toy").unwrap() + 5;
    let def_toy = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": world_uri },
            "position": { "line": 7, "character": toy_col }
        }),
    );
    assert_eq!(
        uri_to_path(def_toy["uri"].as_str().unwrap()).unwrap(),
        normalize_path(&objs_dm)
    );
    assert_eq!(def_toy.pointer("/range/start/line"), Some(&json!(0)));

    // 5. Goto-definition: `english_list` call in mobs.dm -> helpers.dm
    let mobs_text = fs::read_to_string(&mobs_dm).unwrap();
    let mobs_uri = path_to_uri(&mobs_dm).unwrap();
    let call_line_idx = mobs_text
        .lines()
        .position(|l| l.contains("english_list(seen)"))
        .unwrap();
    let call_col = mobs_text
        .lines()
        .nth(call_line_idx)
        .unwrap()
        .find("english_list")
        .unwrap()
        + 3;
    let def_helper = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": mobs_uri },
            "position": { "line": call_line_idx, "character": call_col }
        }),
    );
    assert_eq!(
        uri_to_path(def_helper["uri"].as_str().unwrap()).unwrap(),
        normalize_path(&helpers_dm)
    );
    assert_eq!(def_helper.pointer("/range/start/line"), Some(&json!(2)));

    // 6. Goto-definition on `#include "code/mobs.dm"` in hello.dme
    let dme_uri = path_to_uri(&hello_dme).unwrap();
    let def_inc = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": dme_uri },
            "position": { "line": 3, "character": 15 }
        }),
    );
    assert_eq!(
        uri_to_path(def_inc["uri"].as_str().unwrap()).unwrap(),
        normalize_path(&mobs_dm)
    );

    // 7. Hover on `/obj/toy` -> type path & parent hierarchy
    let hover_toy = client.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": world_uri },
            "position": { "line": 7, "character": toy_col }
        }),
    );
    let hover_toy_md = hover_toy.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(hover_toy_md.contains("/obj/toy"), "hover missing /obj/toy: {hover_toy_md}");
    assert!(hover_toy_md.contains("/atom/movable"), "hover missing hierarchy: {hover_toy_md}");

    // 8. Hover on `english_list` -> signature with params
    let hover_helper = client.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": mobs_uri },
            "position": { "line": call_line_idx, "character": call_col }
        }),
    );
    let hover_helper_md = hover_helper
        .pointer("/contents/value")
        .and_then(Value::as_str)
        .unwrap();
    assert!(
        hover_helper_md.contains("english_list") && hover_helper_md.contains("nothing_text"),
        "unexpected hover for english_list: {hover_helper_md}"
    );

    // 9. Hover on `world.name` inside mobs.dm
    let world_name_line = mobs_text
        .lines()
        .position(|l| l.contains("world.name"))
        .unwrap();
    let world_name_col = mobs_text
        .lines()
        .nth(world_name_line)
        .unwrap()
        .find("world.name")
        .unwrap()
        + 7;
    let hover_world_name = client.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": mobs_uri },
            "position": { "line": world_name_line, "character": world_name_col }
        }),
    );
    let hover_wn_md = hover_world_name
        .pointer("/contents/value")
        .and_then(Value::as_str)
        .unwrap();
    assert!(
        hover_wn_md.contains("Hello Station"),
        "expected constant value Hello Station in hover: {hover_wn_md}"
    );

    // 10. Completion: path children after `/obj/toy/` and member completion after `world.`
    let edited_world = format!("{world_text}\n/proc/_lsp_probe()\n\tvar/t = /obj/toy/\n\tvar/n = world.\n");
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": world_uri, "version": 2 },
            "contentChanges": [{ "text": edited_world }]
        }),
    );
    let probe_lines: Vec<&str> = edited_world.lines().collect();
    let path_comp_line = probe_lines.iter().position(|l| l.contains("/obj/toy/")).unwrap();
    let path_comp_col = probe_lines[path_comp_line].len();
    let path_comp_resp = client.request(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": world_uri },
            "position": { "line": path_comp_line, "character": path_comp_col }
        }),
    );
    let path_items = path_comp_resp["items"].as_array().cloned().unwrap();
    let path_labels: Vec<&str> = path_items
        .iter()
        .filter_map(|i| i["label"].as_str())
        .collect();
    assert!(
        path_labels.contains(&"mech") && path_labels.contains(&"nuke") && path_labels.contains(&"ai"),
        "expected toy subtypes in completion: {path_labels:?}"
    );

    let member_comp_line = probe_lines.iter().rposition(|l| l.contains("world.")).unwrap();
    let member_comp_col = probe_lines[member_comp_line].len();
    let member_comp_resp = client.request(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": world_uri },
            "position": { "line": member_comp_line, "character": member_comp_col }
        }),
    );
    let member_items = member_comp_resp["items"].as_array().cloned().unwrap();
    let member_labels: Vec<&str> = member_items
        .iter()
        .filter_map(|i| i["label"].as_str())
        .collect();
    assert!(
        member_labels.contains(&"name")
            && member_labels.contains(&"maxx")
            && member_labels.contains(&"New")
            && !member_labels.contains(&"ANIMATION_CONTINUE"),
        "expected pure world members in completion: {member_labels:?}"
    );

    // General identifier completion inside a proc with prefix `eng` -> `english_list`
    let edited_ident = format!("{world_text}\n/proc/_lsp_probe2()\n\teng\n");
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": world_uri, "version": 3 },
            "contentChanges": [{ "text": edited_ident }]
        }),
    );
    let ident_lines: Vec<&str> = edited_ident.lines().collect();
    let ident_line = ident_lines.len() - 1;
    let ident_comp_resp = client.request(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": world_uri },
            "position": { "line": ident_line, "character": ident_lines[ident_line].len() }
        }),
    );
    let ident_items = ident_comp_resp["items"].as_array().cloned().unwrap();
    let ident_labels: Vec<&str> = ident_items.iter().filter_map(|i| i["label"].as_str()).collect();
    assert!(
        ident_labels.contains(&"english_list"),
        "expected global proc english_list in completion: {ident_labels:?}"
    );

    // 11. documentSymbol on objs.dm
    let objs_uri = path_to_uri(&objs_dm).unwrap();
    let doc_syms = client
        .request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": objs_uri } }),
        )
        .as_array()
        .cloned()
        .unwrap();
    let doc_sym_names: Vec<&str> = doc_syms.iter().filter_map(|s| s["name"].as_str()).collect();
    assert!(
        doc_sym_names.contains(&"/obj/toy")
            && doc_sym_names.contains(&"/obj/toy/mech")
            && doc_sym_names.contains(&"Click"),
        "unexpected document symbols: {doc_sym_names:?}"
    );

    // 12. workspace/symbol search
    let ws_syms = client
        .request("workspace/symbol", json!({ "query": "runtime" }))
        .as_array()
        .cloned()
        .unwrap();
    assert!(
        ws_syms
            .iter()
            .any(|s| s["name"].as_str() == Some("/mob/cat/runtime")),
        "expected /mob/cat/runtime in workspace symbols: {ws_syms:?}"
    );

    client.shutdown_and_exit();
}

#[test]
fn multi_file_fixture_macros_vars_and_live_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let dme = root.join("station.dme");
    let macros_dm = root.join("macros.dm");
    let items_dm = root.join("items.dm");
    let main_dm = root.join("main.dm");

    fs::write(
        &dme,
        "#include \"macros.dm\"\n#include \"items.dm\"\n#include \"main.dm\"\n",
    )
    .unwrap();
    fs::write(
        &macros_dm,
        "// Maximum battery capacity\n#define MAX_CHARGE 100\n#define SCALE_POWER(x) ((x) * 2)\n",
    )
    .unwrap();
    fs::write(
        &items_dm,
        "\
/obj/device
\tvar/const/POWER_LIMIT = 200
\tvar/charge = MAX_CHARGE
\t/// Drain energy from the device.
\tproc/drain(amount = 10)
\t\tcharge -= amount
\t\treturn charge

/obj/device/battery
\tname = \"power cell\"
\tdrain(amount = 10)
\t\treturn ..(SCALE_POWER(amount))
",
    )
    .unwrap();
    let main_initial = "\
/world/New()
\tvar/obj/device/battery/cell = new()
\tvar/rem = cell.drain(5)
\tvar/cap = MAX_CHARGE
\tvar/lim = cell.POWER_LIMIT
\tworld.log << \"[rem]/[cap]/[lim]\"
";
    fs::write(&main_dm, main_initial).unwrap();

    let mut client = LspClient::spawn();
    client.request(
        "initialize",
        json!({
            "rootUri": path_to_uri(root).unwrap(),
            "capabilities": {}
        }),
    );
    client.notify("initialized", json!({}));

    let main_uri = path_to_uri(&main_dm).unwrap();
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": main_uri,
                "languageId": "dm",
                "version": 1,
                "text": main_initial
            }
        }),
    );
    let clean = client.wait_for_diagnostics_for(&main_dm);
    assert!(clean.is_empty(), "expected clean fixture, got {clean:?}");

    // Macro goto-definition (`MAX_CHARGE` on line 3)
    let def_macro = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 3, "character": 15 }
        }),
    );
    assert_eq!(
        uri_to_path(def_macro["uri"].as_str().unwrap()).unwrap(),
        normalize_path(&macros_dm)
    );
    assert_eq!(def_macro.pointer("/range/start/line"), Some(&json!(1)));

    // Macro hover (`MAX_CHARGE`)
    let hover_macro = client.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 3, "character": 15 }
        }),
    );
    let macro_md = hover_macro.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        macro_md.contains("#define MAX_CHARGE") && macro_md.contains("100"),
        "unexpected macro hover: {macro_md}"
    );

    // Typed local variable member goto-def (`cell.drain` on line 2)
    let def_drain = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 2, "character": 18 }
        }),
    );
    assert_eq!(
        uri_to_path(def_drain["uri"].as_str().unwrap()).unwrap(),
        normalize_path(&items_dm)
    );

    // Hover on `cell.drain` shows override chain (`/obj/device/proc/drain`)
    let hover_drain = client.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 2, "character": 18 }
        }),
    );
    let drain_md = hover_drain.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        drain_md.contains("/obj/device/battery/proc/drain")
            && drain_md.contains("Overrides")
            && drain_md.contains("/obj/device/proc/drain"),
        "expected override chain in hover: {drain_md}"
    );

    // Hover on `cell.POWER_LIMIT` shows const value 200
    let hover_const = client.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 4, "character": 20 }
        }),
    );
    let const_md = hover_const.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        const_md.contains("const") && const_md.contains("200"),
        "expected const var value in hover: {const_md}"
    );

    // Live unsaved diagnostic via `didChange`
    let broken = format!("{main_initial}\n#error broken_live_overlay\n");
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": main_uri, "version": 2 },
            "contentChanges": [{ "text": broken }]
        }),
    );
    let err_diags = client.wait_for_diagnostics_for(&main_dm);
    assert!(
        err_diags.iter().any(|d| {
            d["severity"] == json!(1)
                && d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("broken_live_overlay"))
        }),
        "expected #error diagnostic from live didChange overlay, got {err_diags:?}"
    );

    // Fix via `didChange` -> diagnostics cleared back to empty!
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": main_uri, "version": 3 },
            "contentChanges": [{ "text": main_initial }]
        }),
    );
    let cleared = client.wait_for_diagnostics_for(&main_dm);
    assert!(
        cleared.is_empty(),
        "expected diagnostics to clear after fixing overlay, got {cleared:?}"
    );

    // didSave
    client.notify(
        "textDocument/didSave",
        json!({
            "textDocument": { "uri": main_uri },
            "text": main_initial
        }),
    );
    let saved = client.wait_for_diagnostics_for(&main_dm);
    assert!(saved.is_empty());

    client.shutdown_and_exit();
}

#[test]
fn advanced_lsp_dmi_object_tree_and_dmm_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // 1. Create a real BYOND DMI file with 2 states ("wrench" and "crowbar") using dmrun-atelier.
    let icons_dir = root.join("icons");
    fs::create_dir_all(&icons_dir).unwrap();
    let tools_dmi = icons_dir.join("tools.dmi");
    let states = vec![
        dmrun_atelier::DmiStateDto {
            name: "wrench".to_owned(),
            dirs: 1,
            frames: 1,
            delays: vec![1.0],
            rewind: false,
            loop_count: 0,
            movement: false,
            hotspot: None,
            first_slot: 0,
        },
        dmrun_atelier::DmiStateDto {
            name: "crowbar".to_owned(),
            dirs: 4,
            frames: 1,
            delays: vec![1.0],
            rewind: false,
            loop_count: 0,
            movement: false,
            hotspot: None,
            first_slot: 1,
        },
    ];
    // 5 slots -> 3x2 sheet of 16x16 = 48x32 RGBA
    let mut rgba = vec![0u8; 48 * 32 * 4];
    for px in rgba.chunks_exact_mut(4) {
        px.copy_from_slice(&[245, 158, 11, 255]);
    }
    let dmi_bytes = dmrun_atelier::write_dmi_bytes(16, 16, &states, &rgba, 48, 32).unwrap();
    fs::write(&tools_dmi, dmi_bytes).unwrap();

    // 2. Create a minimal TGM `.dmm` map.
    let map_dmm = root.join("station.dmm");
    fs::write(
        &map_dmm,
        r#""a" = (
/obj/tool/wrench{name = "Golden Wrench"},
/turf/simulated/floor,
/area/station)
(1,1,1) = {"
aa
aa
"}
"#,
    )
    .unwrap();

    // 3. Create DM files exercising inheritance, overrides, signatures, DMI hover/validation, rename.
    let dme = root.join("test.dme");
    let main_dm = root.join("main.dm");
    fs::write(&dme, "#include \"main.dm\"\n").unwrap();
    let dm_src = r#"#define BONUS_DMG(x, y) ((x) + (y))

/obj/tool
	icon = 'icons/tools.dmi'
	icon_state = "wrench"
	var/power = 10
	proc/strike(target, amount = 5)
		return amount + power

/obj/tool/wrench
	icon_state = "wrench"
	strike(target, amount = 5)
		var/obj/tool/T = src
		return ..() + BONUS_DMG(T.power, amount)

/obj/tool/broken_sprite
	icon_state = "missing_state"

/proc/use_tool(var/obj/tool/W)
	return W.strike(null, 42)
"#;
    fs::write(&main_dm, dm_src).unwrap();

    let mut client = LspClient::spawn();
    let init = client.request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": path_to_uri(root).unwrap(),
            "capabilities": {}
        }),
    );
    assert_eq!(init.pointer("/capabilities/referencesProvider"), Some(&json!(true)));
    assert_eq!(init.pointer("/capabilities/implementationProvider"), Some(&json!(true)));
    assert_eq!(init.pointer("/capabilities/typeDefinitionProvider"), Some(&json!(true)));
    assert!(init.pointer("/capabilities/signatureHelpProvider").is_some());
    assert!(init.pointer("/capabilities/renameProvider").is_some());
    assert!(init.pointer("/capabilities/semanticTokensProvider").is_some());
    assert!(init.pointer("/capabilities/codeLensProvider").is_some());
    assert!(init.pointer("/capabilities/documentLinkProvider").is_some());
    client.notify("initialized", json!({}));

    let main_uri = path_to_uri(&main_dm).unwrap();
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": main_uri,
                "languageId": "dm",
                "version": 1,
                "text": dm_src
            }
        }),
    );

    // DMI icon_state validation warning should catch `icon_state = "missing_state"`!
    let diags = client.wait_for_diagnostics_for(&main_dm);
    assert!(
        diags.iter().any(|d| {
            d["source"] == json!("dmrun-dmi")
                && d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("missing_state"))
        }),
        "expected dmrun-dmi warning for unknown icon_state, got {diags:?}"
    );

    // References on `strike`
    let refs = client.request(
        "textDocument/references",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 6, "character": 8 },
            "context": { "includeDeclaration": true }
        }),
    );
    assert!(
        refs.as_array().unwrap().len() >= 3,
        "expected >= 3 references to strike, got {refs}"
    );

    // Implementations (subtypes of `/obj/tool` and overrides of `strike`)
    let impl_types = client.request(
        "textDocument/implementation",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 2, "character": 6 }
        }),
    );
    assert!(
        impl_types.as_array().unwrap().len() >= 2,
        "expected >= 2 subtypes of /obj/tool, got {impl_types}"
    );

    // Signature help inside `W.strike(null, 42)` (at arg index 1)
    let call_line = dm_src.lines().position(|l| l.contains("W.strike(null, 42)")).unwrap();
    let call_col = dm_src.lines().nth(call_line).unwrap().find("42").unwrap();
    let sig = client.request(
        "textDocument/signatureHelp",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": call_line, "character": call_col }
        }),
    );
    assert_eq!(sig["activeParameter"], json!(1), "expected activeParameter=1: {sig}");
    assert!(
        sig["signatures"][0]["label"]
            .as_str()
            .unwrap()
            .contains("strike"),
        "expected strike signature: {sig}"
    );

    // Hover on `/obj/tool/wrench` should embed base64 PNG preview!
    let wrench_line = dm_src.lines().position(|l| l == "/obj/tool/wrench").unwrap();
    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": wrench_line, "character": 12 }
        }),
    );
    let hover_md = hover.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        hover_md.contains("data:image/png;base64,"),
        "expected inline DMI preview in hover markdown: {hover_md}"
    );

    // Completion inside `icon_state = "wr|` should suggest `wrench`!
    let icon_state_line = dm_src
        .lines()
        .position(|l| l.trim() == r#"icon_state = "wrench""#)
        .unwrap();
    let icon_state_col = dm_src.lines().nth(icon_state_line).unwrap().find("wrench").unwrap() + 2;
    let comp = client.request(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": icon_state_line, "character": icon_state_col }
        }),
    );
    assert!(
        comp["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["label"] == json!("wrench")),
        "expected icon_state completion 'wrench', got {comp}"
    );

    // Semantic tokens, CodeLens, DocumentLinks
    let sem = client.request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": main_uri } }),
    );
    assert!(sem["data"].as_array().unwrap().len() >= 15);

    let lenses = client.request(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": main_uri } }),
    );
    assert!(
        lenses
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l.pointer("/command/title").and_then(Value::as_str).is_some_and(|t| t.contains("subtype"))),
        "expected subtype CodeLens, got {lenses}"
    );

    let links = client.request(
        "textDocument/documentLink",
        json!({ "textDocument": { "uri": main_uri } }),
    );
    assert!(
        links
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["target"].as_str().is_some_and(|u| u.ends_with("tools.dmi"))),
        "expected documentLink to tools.dmi, got {links}"
    );

    // Rename `BONUS_DMG` -> `EXTRA_DMG`
    let rename_edit = client.request(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 0, "character": 10 },
            "newName": "EXTRA_DMG"
        }),
    );
    let edits = rename_edit["changes"][&main_uri].as_array().unwrap();
    assert_eq!(edits.len(), 2, "expected 2 rename edits for BONUS_DMG: {rename_edit}");

    // Object Tree RPC
    let tree_root = client.request(
        "dmrun/objectTree",
        json!({ "path": "", "includeBuiltins": false }),
    );
    assert!(
        tree_root
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["label"] == json!("obj") || n["label"] == json!("Macros (#define)")),
        "expected object tree root nodes, got {tree_root}"
    );
    let tool_children = client.request(
        "dmrun/objectTree",
        json!({ "path": "/obj/tool", "includeBuiltins": false }),
    );
    assert!(
        tool_children
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["label"] == json!("wrench") && n["kind"] == json!("type")),
        "expected /obj/tool/wrench in objectTree children, got {tool_children}"
    );

    // DMI inspect + create + save RPC
    let inspected = client.request(
        "dmrun/dmi/inspect",
        json!({ "path": tools_dmi.display().to_string() }),
    );
    assert_eq!(inspected["meta"]["width"], json!(16));
    assert_eq!(inspected["meta"]["states"].as_array().unwrap().len(), 2);
    assert!(!inspected["png_base64"].as_str().unwrap().is_empty());

    let new_dmi = icons_dir.join("created.dmi");
    let created = client.request(
        "dmrun/dmi/create",
        json!({
            "path": new_dmi.display().to_string(),
            "width": 32,
            "height": 32,
            "initial_state": "default",
            "dirs": 4,
            "frames": 2
        }),
    );
    assert_eq!(created["width"], json!(32));
    assert!(new_dmi.is_file());

    // DMM summary, tile, and search RPC
    let summary = client.request(
        "dmrun/dmm/summary",
        json!({ "path": map_dmm.display().to_string(), "z": 1 }),
    );
    assert_eq!(summary["width"], json!(2));
    assert_eq!(summary["height"], json!(2));
    assert!(!summary["minimap_png_base64"].as_str().unwrap().is_empty());

    let tile = client.request(
        "dmrun/dmm/tile",
        json!({ "path": map_dmm.display().to_string(), "x": 1, "y": 1, "z": 1 }),
    );
    assert!(tile["prefabs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["path"] == json!("/obj/tool/wrench")));

    let search = client.request(
        "dmrun/dmm/search",
        json!({ "path": map_dmm.display().to_string(), "query": "wrench" }),
    );
    assert_eq!(search["total_matches"], json!(4));

    client.shutdown_and_exit();
}

#[test]
fn engine_source_peek_hover_and_goto_definition() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dme = root.join("peek.dme");
    let main_dm = root.join("main.dm");
    fs::write(&dme, "#include \"main.dm\"\n").unwrap();
    let dm_src = r##"/proc/demo(var/atom/A, var/icon/I)
	animate(A, alpha = 128, time = 5)
	var/j = json_encode(list("a" = 1))
	var/v = view(7, A)
	I.Blend("#ff0000", ICON_ADD)
	world.Export("byond://127.0.0.1:1337")
	var/x = A.overlays
	call_ext("rust_g", "http_request_fire_and_forget")("GET", "https://example.com")
	var/matrix/M = matrix()
	return M
"##;
    fs::write(&main_dm, dm_src).unwrap();

    let mut client = LspClient::spawn();
    client.request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": path_to_uri(root).unwrap(),
            "initializationOptions": {
                "engineSourcePeek": "hoverAndGoto",
                "locale": "zh-cn"
            },
            "capabilities": {}
        }),
    );
    client.notify("initialized", json!({}));

    let uri = path_to_uri(&main_dm).unwrap();
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": uri,
                "languageId": "dm",
                "version": 1,
                "text": dm_src
            }
        }),
    );
    let _ = client.wait_for_diagnostics_for(&main_dm);

    // 1. Hover & F12 on `animate` -> should unwrap dispatch to `fn native_animate` in `appearance.rs`!
    let hover_anim = client.request(
        "textDocument/hover",
        json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 3 } }),
    );
    let anim_md = hover_anim.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        anim_md.contains("DMRun 引擎源码实现") && anim_md.contains("```rust") && anim_md.contains("native_animate"),
        "expected Rust native_animate preview in hover: {anim_md}"
    );
    let def_anim = client.request(
        "textDocument/definition",
        json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 3 } }),
    );
    assert!(
        def_anim["uri"].as_str().unwrap().ends_with("appearance.rs"),
        "expected F12 on animate to jump to appearance.rs, got {def_anim}"
    );

    // 2. Hover & F12 on `json_encode`
    let hover_json = client.request(
        "textDocument/hover",
        json!({ "textDocument": { "uri": uri }, "position": { "line": 2, "character": 12 } }),
    );
    let json_md = hover_json.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        json_md.contains("```rust") && json_md.contains("encoding.rs"),
        "expected Rust encoding.rs preview for json_encode: {json_md}"
    );

    // 3. Hover on `view` -> movement.rs
    let hover_view = client.request(
        "textDocument/hover",
        json!({ "textDocument": { "uri": uri }, "position": { "line": 3, "character": 11 } }),
    );
    let view_md = hover_view.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        view_md.contains("```rust") && view_md.contains("movement.rs"),
        "expected Rust movement.rs preview for view: {view_md}"
    );

    // 4. Hover on `world.Export` -> Rust world_export implementation!
    let hover_export = client.request(
        "textDocument/hover",
        json!({ "textDocument": { "uri": uri }, "position": { "line": 5, "character": 9 } }),
    );
    let export_md = hover_export.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        export_md.contains("```rust"),
        "expected Rust preview for world.Export: {export_md}"
    );

    // 5. Hover on `A.overlays` -> appearance.rs / objects.rs handler
    let hover_ov = client.request(
        "textDocument/hover",
        json!({ "textDocument": { "uri": uri }, "position": { "line": 6, "character": 13 } }),
    );
    let ov_md = hover_ov.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        ov_md.contains("```rust"),
        "expected Rust preview for A.overlays: {ov_md}"
    );

    // 6. Hover & F12 on `"http_request_fire_and_forget"` (rust_g!)
    let rustg_col = dm_src.lines().nth(7).unwrap().find("http_request_fire_and_forget").unwrap() + 4;
    let hover_rustg = client.request(
        "textDocument/hover",
        json!({ "textDocument": { "uri": uri }, "position": { "line": 7, "character": rustg_col } }),
    );
    let rustg_md = hover_rustg.pointer("/contents/value").and_then(Value::as_str).unwrap();
    assert!(
        rustg_md.contains("rust_g::http_request_fire_and_forget") && rustg_md.contains("```rust"),
        "expected rust_g preview for http_request_fire_and_forget: {rustg_md}"
    );
    let def_rustg = client.request(
        "textDocument/definition",
        json!({ "textDocument": { "uri": uri }, "position": { "line": 7, "character": rustg_col } }),
    );
    assert!(
        def_rustg["uri"].as_str().unwrap().contains("rust"),
        "expected F12 on http_request_fire_and_forget to jump to rust_g source, got {def_rustg}"
    );

    client.shutdown_and_exit();
}

#[test]
fn dmm_full_icon_scene_and_dmi_bundles_end_to_end() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let hello_dir = repo_root.join("examples/hello");
    let dmm_path = hello_dir.join("maps/hello.dmm");
    assert!(dmm_path.is_file(), "missing {}", dmm_path.display());

    let mut client = LspClient::spawn();
    let root_uri = path_to_uri(&hello_dir).unwrap();
    let _init = client.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {}
        }),
    );
    client.notify("initialized", json!({}));

    let scene = client.request(
        "dmrun/dmm/scene",
        json!({ "path": dmm_path.to_string_lossy(), "z": 1 }),
    );
    let width = scene["width"].as_u64().unwrap();
    let height = scene["height"].as_u64().unwrap();
    assert!(width >= 1 && height >= 1, "invalid scene dims: {scene}");
    assert_eq!(
        scene["grid"].as_array().unwrap().len(),
        (width * height) as usize,
        "grid length must equal width * height"
    );
    let keys = scene["keys"].as_array().unwrap();
    assert!(!keys.is_empty(), "expected non-empty scene keys");
    let dmi_paths: Vec<String> = scene["dmi_paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    assert!(
        !dmi_paths.is_empty(),
        "expected resolved .dmi sprite paths from hello.dme ObjectTree, got: {scene}"
    );
    assert!(
        scene["resolved_types"].as_u64().unwrap() > 0,
        "expected resolved_types > 0, got: {scene}"
    );

    // Fetch DMI bundles via dmrun/dmi/bundles and verify PNG + metadata decoded cleanly.
    let bundles_res = client.request(
        "dmrun/dmi/bundles",
        json!({
            "assetRoot": scene["asset_root"].as_str().unwrap(),
            "paths": dmi_paths
        }),
    );
    let bundles = bundles_res["bundles"].as_array().unwrap();
    assert_eq!(bundles.len(), dmi_paths.len());
    assert!(
        bundles.iter().all(|b| b["ok"] == json!(true)
            && b["png_base64"].as_str().is_some_and(|s| s.len() > 20)
            && b["meta"]["states"].as_array().is_some_and(|st| !st.is_empty())),
        "expected all DMI bundles to load cleanly: {bundles_res}"
    );

    client.shutdown_and_exit();
}

#[test]
fn ide_formatting_code_actions_call_hierarchy_tests_and_dmm_placements_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    std::fs::create_dir_all(ws.join("icons")).unwrap();
    std::fs::create_dir_all(ws.join("maps")).unwrap();
    std::fs::create_dir_all(ws.join("code/modules/unit_tests")).unwrap();

    // Real DMI with state "active"
    let png = dmrun_atelier::create_blank_dmi(
        ws,
        &dmrun_atelier::DmiCreateRequest {
            path: "icons/items.dmi".to_owned(),
            width: 32,
            height: 32,
            initial_state: "active".to_owned(),
            dirs: 1,
            frames: 1,
        },
    )
    .unwrap();
    assert!(png.bytes_written > 0);

    // Real DMM with /obj/machinery/generator placed at two coordinates: (2, 2, 1) and (2, 1, 1)
    let dmm_path = ws.join("maps/station.dmm");
    std::fs::write(
        &dmm_path,
        concat!(
            "\"aa\" = (\n",
            "/turf/space,\n",
            "/area/space)\n",
            "\"ab\" = (\n",
            "/obj/machinery/generator,\n",
            "/turf/space,\n",
            "/area/space)\n",
            "\n",
            "(1,1,1) = {\"\n",
            "aaabaa\n",
            "aaabaa\n",
            "\"}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        ws.join("world.dme"),
        "#include \"main.dm\"\n#include \"code/modules/unit_tests/gen_test.dm\"\n",
    )
    .unwrap();

    let main_dm = ws.join("main.dm");
    let main_src = concat!(
        "#define SHOULD_CALL_PARENT(X) set __dm_should_call_parent = X\n",
        "/obj/machinery/generator\n",
        "    icon = 'icons/items.dmi'\n",
        "    icon_state = \"actve\"\n",
        "\n",
        "/obj/machinery/generator/proc/boot()\n",
        "    SHOULD_CALL_PARENT(TRUE)\n",
        "    var/x=1+2\n",
        "    return x\n",
        "\n",
        "/obj/machinery/generator/proc/pulse()\n",
        "    return boot()\n",
        "\n",
        "/obj/machinery/generator/sub/boot()\n",
        "    return 42\n",
    );
    std::fs::write(&main_dm, main_src).unwrap();

    let test_dm = ws.join("code/modules/unit_tests/gen_test.dm");
    std::fs::write(
        &test_dm,
        concat!(
            "/datum/unit_test\n",
            "\tproc/Run()\n",
            "\t\treturn\n",
            "\n",
            "/datum/unit_test/generator_boot/Run()\n",
            "\tvar/obj/machinery/generator/G = new()\n",
            "\tG.pulse()\n",
        ),
    )
    .unwrap();

    let mut client = LspClient::spawn();
    let root_uri = path_to_uri(ws).unwrap();
    let main_uri = path_to_uri(&main_dm).unwrap();

    let init = client.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {}
        }),
    );
    assert_eq!(init["capabilities"]["documentFormattingProvider"], json!(true));
    assert_eq!(init["capabilities"]["documentRangeFormattingProvider"], json!(true));
    assert_eq!(init["capabilities"]["callHierarchyProvider"], json!(true));
    assert!(init["capabilities"]["codeActionProvider"].is_object());

    client.notify("initialized", json!({}));
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": main_uri,
                "languageId": "dm",
                "version": 1,
                "text": main_src
            }
        }),
    );

    // 1. Formatting & Range Formatting
    let fmt_edits = client.request(
        "textDocument/formatting",
        json!({
            "textDocument": { "uri": main_uri },
            "options": { "tabSize": 4, "insertSpaces": false }
        }),
    );
    assert!(
        !fmt_edits.as_array().unwrap().is_empty(),
        "expected formatting edits on spaces/unspaced ops: {fmt_edits}"
    );

    let range_edits = client.request(
        "textDocument/rangeFormatting",
        json!({
            "textDocument": { "uri": main_uri },
            "range": {
                "start": { "line": 7, "character": 0 },
                "end": { "line": 7, "character": 16 }
            },
            "options": { "tabSize": 4, "insertSpaces": false }
        }),
    );
    assert!(
        range_edits
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["newText"].as_str().unwrap_or("").starts_with("\tvar/x = ")),
        "expected rangeFormatting to normalize indent & `=` spacing on `var/x=1+2`, got: {range_edits}"
    );

    // 2. Code Actions: unknown-icon-state ("actve" -> "active"), missing-parent-call, refactor.extract
    let icon_actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": main_uri },
            "range": { "start": { "line": 3, "character": 18 }, "end": { "line": 3, "character": 24 } },
            "context": {
                "diagnostics": [{
                    "range": { "start": { "line": 3, "character": 18 }, "end": { "line": 3, "character": 24 } },
                    "severity": 2,
                    "source": "dmrun-dmi",
                    "code": "unknown-icon-state",
                    "message": "icon_state 'actve' not found in 'icons/items.dmi'"
                }]
            }
        }),
    );
    assert!(
        icon_actions
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["title"].as_str().unwrap_or("").contains("active")),
        "expected Quick Fix suggesting 'active', got: {icon_actions}"
    );

    let parent_actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": main_uri },
            "range": { "start": { "line": 13, "character": 0 }, "end": { "line": 13, "character": 35 } },
            "context": {
                "diagnostics": [{
                    "range": { "start": { "line": 13, "character": 0 }, "end": { "line": 13, "character": 35 } },
                    "severity": 2,
                    "source": "dmrun-check",
                    "code": "missing-parent-call",
                    "message": "override of /obj/machinery/generator/proc/boot does not call ..()"
                }]
            }
        }),
    );
    assert!(
        parent_actions
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["title"].as_str().unwrap_or("").contains("..()")),
        "expected Quick Fix inserting ..(), got: {parent_actions}"
    );

    let extract_actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": main_uri },
            "range": { "start": { "line": 7, "character": 10 }, "end": { "line": 7, "character": 13 } },
            "context": { "diagnostics": [] }
        }),
    );
    assert!(
        extract_actions
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["kind"] == json!("refactor.extract")),
        "expected refactor.extract action for `1+2`, got: {extract_actions}"
    );

    // 3. Call Hierarchy + dmrun/callGraph
    let boot_col = main_src.lines().nth(5).unwrap().find("boot").unwrap();
    let prepared = client.request(
        "textDocument/prepareCallHierarchy",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 5, "character": boot_col }
        }),
    );
    let item = prepared.as_array().unwrap().first().unwrap().clone();
    assert_eq!(item["name"], json!("boot"));

    let incoming = client.request("callHierarchy/incomingCalls", json!({ "item": item }));
    assert!(
        incoming
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["from"]["name"] == json!("pulse")),
        "expected `pulse` in incomingCalls for `boot`, got: {incoming}"
    );

    let pulse_col = main_src.lines().nth(10).unwrap().find("pulse").unwrap();
    let prepared_pulse = client.request(
        "textDocument/prepareCallHierarchy",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 10, "character": pulse_col }
        }),
    );
    let pulse_item = prepared_pulse.as_array().unwrap().first().unwrap().clone();
    let outgoing = client.request("callHierarchy/outgoingCalls", json!({ "item": pulse_item }));
    assert!(
        outgoing
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["to"]["name"] == json!("boot")),
        "expected `boot` in outgoingCalls for `pulse`, got: {outgoing}"
    );

    let graph = client.request(
        "dmrun/callGraph",
        json!({
            "textDocument": { "uri": main_uri },
            "position": { "line": 5, "character": boot_col },
            "depth": 2
        }),
    );
    assert!(
        graph["nodes"].as_array().unwrap().len() >= 2
            && !graph["edges"].as_array().unwrap().is_empty(),
        "expected populated callGraph, got: {graph}"
    );

    // 4. Unit Test Discovery (`dmrun/unitTests`)
    let tests = client.request("dmrun/unitTests", json!({}));
    assert_eq!(tests["total"], json!(1), "expected 1 unit test: {tests}");
    assert_eq!(
        tests["tests"][0]["type_path"],
        json!("/datum/unit_test/generator_boot")
    );

    // 5. CodeLens `"Find in .dmm"` + `dmrun/dmm/findPlacements` + `dmrun/dmm/region` + `dmrun/dmm/save`
    let lenses = client.request(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": main_uri } }),
    );
    assert!(
        lenses.as_array().unwrap().iter().any(|l| {
            l.pointer("/command/command") == Some(&json!("dmrun.findDmmPlacements"))
                && l.pointer("/command/arguments/0") == Some(&json!("/obj/machinery/generator"))
        }),
        "expected 'Find in .dmm' CodeLens for /obj/machinery/generator, got: {lenses}"
    );

    let placements = client.request(
        "dmrun/dmm/findPlacements",
        json!({ "typePath": "/obj/machinery/generator", "includeSubtypes": true, "limit": 50 }),
    );
    assert_eq!(placements["total_maps_matched"], json!(1));
    assert_eq!(placements["total_placements"], json!(2));

    let region = client.request(
        "dmrun/dmm/region",
        json!({
            "path": dmm_path.to_string_lossy(),
            "x": 2,
            "y": 1,
            "z": 1,
            "width": 1,
            "height": 1
        }),
    );
    let sha = region["sha256"].as_str().unwrap().to_owned();
    assert!(!sha.is_empty(), "expected sha256 from dmrun/dmm/region: {region}");

    let saved = client.request(
        "dmrun/dmm/save",
        json!({
            "path": dmm_path.to_string_lossy(),
            "sha256": sha,
            "prune_unused_keys": false,
            "edits": [{
                "x": 2,
                "y": 1,
                "z": 1,
                "stack": [
                    { "path": "/obj/machinery/generator/sub", "vars": [] },
                    { "path": "/turf/space", "vars": [] },
                    { "path": "/area/space", "vars": [] }
                ]
            }]
        }),
    );
    assert_eq!(saved["ok"], json!(true), "expected dmrun/dmm/save ok: {saved}");
    assert_eq!(saved["edited_tiles"], json!(1));
    assert_ne!(saved["sha256"].as_str().unwrap(), sha);

    client.shutdown_and_exit();
}
