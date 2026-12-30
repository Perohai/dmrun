use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read};
use std::path::PathBuf;

use dmrun_lsp::atelier_rpc::{
    create_dmi_file, dmm_scene_file, dmm_search_file, dmm_summary_file, dmm_tile_file,
    inspect_dmi_full, load_dmi_bundles_batch, resolve_gags_sprites_batch, save_dmi_file,
};
use dmrun_lsp::lsp::{LspConfig, LspServer};
use dmrun_lsp::mcp::{McpConfig, McpServer};
use dmrun_lsp::workspace::{parse_define_arg, WorkspaceIndex};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut config = LspConfig::default();
    let mut benchmark_dme: Option<PathBuf> = None;
    let mut json_output = false;
    let mut mcp_mode = false;
    let mut mcp_workspace: Option<PathBuf> = None;
    let mut mcp_dmrun_bin: Option<PathBuf> = None;
    let mut mcp_dap_bin: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mcp" => mcp_mode = true,
            "--workspace" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --workspace requires a directory path");
                    std::process::exit(2);
                };
                mcp_workspace = Some(PathBuf::from(val));
            }
            "--dmrun-bin" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --dmrun-bin requires a path");
                    std::process::exit(2);
                };
                mcp_dmrun_bin = Some(PathBuf::from(val));
            }
            "--dap-bin" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --dap-bin requires a path");
                    std::process::exit(2);
                };
                mcp_dap_bin = Some(PathBuf::from(val));
            }
            "--dme" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --dme requires a path");
                    std::process::exit(2);
                };
                config.dme_path = Some(PathBuf::from(val));
            }
            "-D" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: -D requires NAME[=VALUE]");
                    std::process::exit(2);
                };
                config.defines.push(parse_define_arg(&val));
            }
            "--benchmark" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --benchmark requires a .dme path");
                    std::process::exit(2);
                };
                benchmark_dme = Some(PathBuf::from(val));
            }
            "--dmi-inspect" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --dmi-inspect requires a .dmi path");
                    std::process::exit(2);
                };
                match inspect_dmi_full(&PathBuf::from(val)) {
                    Ok(v) => {
                        println!("{}", serde_json::to_string(&v).expect("serialize"));
                        std::process::exit(0);
                    }
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmi-inspect failed: {err:#}");
                        std::process::exit(1);
                    }
                }
            }
            "--dmi-save" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --dmi-save requires a .dmi path");
                    std::process::exit(2);
                };
                let mut input = String::new();
                if let Err(err) = io::stdin().read_to_string(&mut input) {
                    eprintln!("dmrun-lsp --dmi-save stdin error: {err}");
                    std::process::exit(1);
                }
                let payload: serde_json::Value = match serde_json::from_str(&input) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmi-save invalid JSON: {err}");
                        std::process::exit(2);
                    }
                };
                let width = payload.get("width").and_then(|v| v.as_u64()).unwrap_or(32) as u32;
                let height = payload.get("height").and_then(|v| v.as_u64()).unwrap_or(32) as u32;
                let states: Vec<dmrun_atelier::DmiStateDto> = match payload
                    .get("states")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing states"))
                    .and_then(|s| Ok(serde_json::from_value(s)?))
                {
                    Ok(s) => s,
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmi-save invalid states: {err}");
                        std::process::exit(2);
                    }
                };
                let png_base64 = payload
                    .get("png_base64")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match save_dmi_file(&PathBuf::from(val), width, height, &states, png_base64) {
                    Ok(res) => {
                        println!("{}", serde_json::to_string(&res).expect("serialize"));
                        std::process::exit(0);
                    }
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmi-save failed: {err:#}");
                        std::process::exit(1);
                    }
                }
            }
            "--dmi-create" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --dmi-create requires a .dmi path");
                    std::process::exit(2);
                };
                let mut input = String::new();
                let _ = io::stdin().read_to_string(&mut input);
                let payload: serde_json::Value =
                    serde_json::from_str(&input).unwrap_or_else(|_| serde_json::json!({}));
                let width = payload.get("width").and_then(|v| v.as_u64()).unwrap_or(32) as u32;
                let height = payload.get("height").and_then(|v| v.as_u64()).unwrap_or(32) as u32;
                let initial_state = payload
                    .get("initial_state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("idle");
                let dirs = payload.get("dirs").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                let frames = payload.get("frames").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                match create_dmi_file(
                    &PathBuf::from(val),
                    width,
                    height,
                    initial_state,
                    dirs,
                    frames,
                ) {
                    Ok(res) => {
                        println!("{}", serde_json::to_string(&res).expect("serialize"));
                        std::process::exit(0);
                    }
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmi-create failed: {err:#}");
                        std::process::exit(1);
                    }
                }
            }
            "--dmm-summary" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --dmm-summary requires a .dmm path");
                    std::process::exit(2);
                };
                let z = args
                    .next()
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(1);
                match dmm_summary_file(&PathBuf::from(val), z) {
                    Ok(res) => {
                        println!("{}", serde_json::to_string(&res).expect("serialize"));
                        std::process::exit(0);
                    }
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmm-summary failed: {err:#}");
                        std::process::exit(1);
                    }
                }
            }
            "--dmm-tile" => {
                let (Some(val), Some(xs), Some(ys)) = (args.next(), args.next(), args.next())
                else {
                    eprintln!("dmrun-lsp: --dmm-tile requires <path> <x> <y> [z]");
                    std::process::exit(2);
                };
                let x = xs.parse::<i32>().unwrap_or(1);
                let y = ys.parse::<i32>().unwrap_or(1);
                let z = args
                    .next()
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(1);
                match dmm_tile_file(&PathBuf::from(val), x, y, z) {
                    Ok(res) => {
                        println!("{}", serde_json::to_string(&res).expect("serialize"));
                        std::process::exit(0);
                    }
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmm-tile failed: {err:#}");
                        std::process::exit(1);
                    }
                }
            }
            "--dmm-search" => {
                let (Some(val), Some(query)) = (args.next(), args.next()) else {
                    eprintln!("dmrun-lsp: --dmm-search requires <path> <query>");
                    std::process::exit(2);
                };
                match dmm_search_file(&PathBuf::from(val), &query, 300) {
                    Ok(res) => {
                        println!("{}", serde_json::to_string(&res).expect("serialize"));
                        std::process::exit(0);
                    }
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmm-search failed: {err:#}");
                        std::process::exit(1);
                    }
                }
            }
            "--dmm-scene" => {
                let Some(val) = args.next() else {
                    eprintln!("dmrun-lsp: --dmm-scene requires <path> [z]");
                    std::process::exit(2);
                };
                let z = args
                    .next()
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(1);
                match dmm_scene_file(&PathBuf::from(val), z, None, None) {
                    Ok(res) => {
                        println!("{}", serde_json::to_string(&res).expect("serialize"));
                        std::process::exit(0);
                    }
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmm-scene failed: {err:#}");
                        std::process::exit(1);
                    }
                }
            }
            "--dmi-bundles" => {
                let Some(root) = args.next() else {
                    eprintln!("dmrun-lsp: --dmi-bundles requires <asset_root>");
                    std::process::exit(2);
                };
                let mut input = String::new();
                if let Err(err) = io::stdin().read_to_string(&mut input) {
                    eprintln!("dmrun-lsp --dmi-bundles stdin error: {err}");
                    std::process::exit(1);
                }
                let payload: serde_json::Value = match serde_json::from_str(&input) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmi-bundles invalid JSON: {err}");
                        std::process::exit(2);
                    }
                };
                let paths: Vec<String> = payload
                    .get("paths")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                match load_dmi_bundles_batch(&PathBuf::from(root), &paths) {
                    Ok(res) => {
                        println!("{}", serde_json::to_string(&res).expect("serialize"));
                        std::process::exit(0);
                    }
                    Err(err) => {
                        eprintln!("dmrun-lsp --dmi-bundles failed: {err:#}");
                        std::process::exit(1);
                    }
                }
            }
            "--sprite-resolve" => {
                let Some(root) = args.next() else {
                    eprintln!("dmrun-lsp: --sprite-resolve requires <asset_root>");
                    std::process::exit(2);
                };
                let mut input = String::new();
                if let Err(err) = io::stdin().read_to_string(&mut input) {
                    eprintln!("dmrun-lsp --sprite-resolve stdin error: {err}");
                    std::process::exit(1);
                }
                let payload: serde_json::Value = match serde_json::from_str(&input) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("dmrun-lsp --sprite-resolve invalid JSON: {err}");
                        std::process::exit(2);
                    }
                };
                let items: Vec<dmrun_atelier::sprite_batch::SpriteResolveItemRequest> =
                    match serde_json::from_value(
                        payload
                            .get("items")
                            .cloned()
                            .unwrap_or_else(|| serde_json::Value::Array(Vec::new())),
                    ) {
                        Ok(v) => v,
                        Err(err) => {
                            eprintln!("dmrun-lsp --sprite-resolve invalid items: {err}");
                            std::process::exit(2);
                        }
                    };
                match resolve_gags_sprites_batch(&PathBuf::from(root), &items) {
                    Ok(res) => {
                        println!("{}", serde_json::to_string(&res).expect("serialize"));
                        std::process::exit(0);
                    }
                    Err(err) => {
                        eprintln!("dmrun-lsp --sprite-resolve failed: {err:#}");
                        std::process::exit(1);
                    }
                }
            }
            "--json" => json_output = true,
            "-V" | "--version" => {
                println!("dmrun-lsp {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-h" | "--help" => {
                eprintln!(
                    "Usage: dmrun-lsp [--version] [--mcp [--workspace <dir>] [--dmrun-bin <path>] [--dap-bin <path>]] [--dme <world.dme>] [-D NAME[=VAL]]... [--benchmark <world.dme> [--json]] [--dmi-inspect <file.dmi>] [--dmi-save <file.dmi>] [--dmi-create <file.dmi>] [--dmm-summary <file.dmm> [z]] [--dmm-tile <file.dmm> <x> <y> [z]] [--dmm-search <file.dmm> <query>]"
                );
                std::process::exit(0);
            }
            other if other.starts_with("-D") => {
                config.defines.push(parse_define_arg(&other[2..]));
            }
            other => {
                eprintln!("dmrun-lsp: unexpected argument {other:?}");
                std::process::exit(2);
            }
        }
    }

    if let Some(dme) = benchmark_dme {
        match WorkspaceIndex::build(&dme, &config.defines, &HashMap::new()) {
            Ok(index) => {
                if json_output {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&index.stats).expect("serialize stats")
                    );
                } else {
                    let s = &index.stats;
                    println!(
                        "Indexed {} in {:.2} ms: {} files, {} types, {} procs, {} vars, {} macros ({} user), {} symbols, {} diagnostics ({} errors, {} warnings)",
                        s.dme_path,
                        s.elapsed_ms,
                        s.files,
                        s.types,
                        s.procs,
                        s.vars,
                        s.macros,
                        s.user_macros,
                        s.symbols,
                        s.diagnostics,
                        s.errors,
                        s.warnings
                    );
                }
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("dmrun-lsp benchmark failed: {err:#}");
                std::process::exit(1);
            }
        }
    }

    if mcp_mode {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut reader = BufReader::new(stdin.lock());
        let mut writer = BufWriter::new(stdout);
        let mut server = McpServer::new(McpConfig {
            workspace_root: mcp_workspace,
            dme_path: config.dme_path,
            defines: config.defines,
            dmrun_bin: mcp_dmrun_bin,
            dap_bin: mcp_dap_bin,
            engine_source_path: config.engine_source_path,
        });
        if let Err(err) = server.run(&mut reader, &mut writer) {
            eprintln!("dmrun-lsp --mcp error: {err:#}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());

    let mut server = LspServer::new(config);
    match server.run(&mut reader, &mut writer) {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("dmrun-lsp error: {err:#}");
            std::process::exit(1);
        }
    }
}
