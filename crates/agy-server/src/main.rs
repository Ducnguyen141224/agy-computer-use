use agy_browser::{
    ensure_extension_hub, ensure_native_messaging_host_registered,
    find_chrome_profiles_with_extension, read_alive_hub_state, reload_connected_extensions,
    run_extension_hub_daemon, run_native_host_stdio,
};
use agy_protocol::{tools, GUIDES};
use agy_server::cli::run_cli;
use agy_server::mcp_stdio::run_mcp_stdio_server;
use agy_server::pipe_daemon::{run_native_stdio_helper, run_pipe_client_stdio, run_pipe_daemon};
use agy_server::updater::{
    antigravity_plugin_dir, detect_install_layout, global_mcp_config_path, run_updater_cli,
    sync_antigravity_plugin_and_mcp,
};
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::path::Path;

fn set_per_monitor_dpi() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    // SAFETY: Sets Per-Monitor V2 DPI awareness before any Win32 window or DC is created.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn export_guides_json() -> i32 {
    let mut map = Map::with_capacity(GUIDES.len());
    for (topic, text) in GUIDES {
        map.insert(topic.to_string(), Value::String(text.to_string()));
    }
    println!(
        "{}",
        serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| "{}".to_string())
    );
    0
}

async fn setup_extension_bridge() -> i32 {
    let exe = env::current_exe().ok();
    let registered = ensure_native_messaging_host_registered(true, exe.as_deref());
    let hub_ok = ensure_extension_hub().await.is_ok();
    let profiles = find_chrome_profiles_with_extension(None);
    println!(
        "{}",
        serde_json::to_string(&json!({
            "ok": registered && hub_ok,
            "native_host_registered": registered,
            "extension_hub_ready": hub_ok,
            "installed_profiles": profiles
        }))
        .unwrap_or_default()
    );
    0
}

async fn run_self_test() -> i32 {
    let exe_path = env::current_exe().ok();
    let mcp_tools_count = tools().len();
    let guides_count = GUIDES.len();

    let mcp_cfg_path = global_mcp_config_path();
    let mcp_cmd_str = fs::read_to_string(&mcp_cfg_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| {
            v.get("mcpServers")
                .and_then(|m| m.get("agy-computer-use"))
                .and_then(|s| s.get("command"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let mcp_config_registered = mcp_cmd_str
        .as_deref()
        .is_some_and(|cmd| Path::new(cmd).is_file());

    let plugin_dir = antigravity_plugin_dir();
    let plugin_version = fs::read_to_string(plugin_dir.join("plugin.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("version").and_then(Value::as_str).map(str::to_string));
    let plugin_installed = plugin_version.is_some();

    let hub_info = read_alive_hub_state().await;
    let hub_json = match hub_info {
        Some(info) => {
            let health = info.health.unwrap_or_else(|| json!({}));
            json!({
                "alive": true,
                "port": info.port,
                "hubVersion": health.get("hubVersion").cloned().unwrap_or(Value::Null),
                "extensionCount": health.get("extensionCount").cloned().unwrap_or(json!(0)),
                "profiles": health.get("profiles").cloned().unwrap_or(json!([]))
            })
        }
        None => json!({ "alive": false }),
    };

    let profiles = find_chrome_profiles_with_extension(None);
    let ok = mcp_tools_count == 20
        && guides_count == 11
        && mcp_config_registered
        && plugin_installed;

    println!(
        "{}",
        serde_json::to_string(&json!({
            "ok": ok,
            "version": env!("CARGO_PKG_VERSION"),
            "executable": exe_path.as_ref().map(|p| p.to_string_lossy().to_string()),
            "mcp_tools_count": mcp_tools_count,
            "guides_count": guides_count,
            "mcp_config_path": mcp_cfg_path.to_string_lossy(),
            "mcp_config_command": mcp_cmd_str,
            "mcp_config_registered": mcp_config_registered,
            "plugin_dir": plugin_dir.to_string_lossy(),
            "plugin_installed": plugin_installed,
            "plugin_version": plugin_version,
            "extension_hub": hub_json,
            "chrome_profiles_with_extension": profiles,
        }))
        .unwrap_or_default()
    );
    if ok { 0 } else { 1 }
}

async fn run_reload_extension() -> i32 {
    match reload_connected_extensions().await {
        Ok(mut res) => {
            let reloaded = res
                .get("reloadedCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let manual = res
                .get("manualRequiredCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if reloaded == 0 {
                if let Some(obj) = res.as_object_mut() {
                    obj.insert(
                        "hint".to_string(),
                        Value::String(
                            "Mo chrome://extensions -> bam nut Reload (↻) tren the AGY Computer Use (hoac bam nut 'Tai lai tien ich' trong popup v1.5.5+)."
                                .to_string(),
                        ),
                    );
                }
            }
            println!("{}", serde_json::to_string(&res).unwrap_or_default());
            if reloaded > 0 || manual == 0 { 0 } else { 1 }
        }
        Err(e) => {
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "ok": false,
                    "error": e.message,
                    "hint": "Mo chrome://extensions -> bam nut Reload (↻) tren the AGY Computer Use."
                }))
                .unwrap_or_default()
            );
            1
        }
    }
}

fn main() {
    set_per_monitor_dpi();

    let all_args: Vec<String> = env::args().collect();
    let exe_stem = all_args
        .first()
        .and_then(|p| Path::new(p).file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("agy-computer-use")
        .to_ascii_lowercase();
    let argv = if all_args.len() > 1 {
        &all_args[1..]
    } else {
        &[][..]
    };

    // 1. Utility flags for plugin packaging, self-updater & Chrome Extension bridge registration
    if argv.iter().any(|a| a == "--export-guides") {
        std::process::exit(export_guides_json());
    }
    if argv.first().is_some_and(|a| {
        matches!(
            a.as_str(),
            "--version" | "-V" | "--update" | "update" | "--check-update" | "check-update"
        )
    }) {
        std::process::exit(run_updater_cli(argv));
    }
    if argv.iter().any(|a| a == "--sync-plugin") {
        let install_dir = argv
            .windows(2)
            .find(|w| w[0] == "--install-dir")
            .map(|w| std::path::PathBuf::from(&w[1]));
        let code = match (env::current_exe(), detect_install_layout(install_dir.as_deref())) {
            (Ok(exe), Ok(layout)) => {
                match sync_antigravity_plugin_and_mcp(
                    &layout.root_dir,
                    &exe,
                    env!("CARGO_PKG_VERSION"),
                    None,
                    None,
                ) {
                    Ok(plugin_dir) => {
                        println!(
                            "{}",
                            serde_json::to_string(&json!({
                                "ok": true,
                                "version": env!("CARGO_PKG_VERSION"),
                                "executable": exe.to_string_lossy(),
                                "plugin_dir": plugin_dir.to_string_lossy(),
                            }))
                            .unwrap_or_default()
                        );
                        0
                    }
                    Err(e) => {
                        eprintln!("Plugin sync failed: {e}");
                        1
                    }
                }
            }
            (Err(e), _) => {
                eprintln!("Cannot resolve executable path: {e}");
                1
            }
            (_, Err(e)) => {
                eprintln!("Cannot detect install layout: {e}");
                1
            }
        };
        std::process::exit(code);
    }

    // 2. Named Pipe client (`--pipe-client <name>`)
    if let Some(pos) = argv.iter().position(|a| a == "--pipe-client") {
        let code = match argv.get(pos + 1) {
            Some(pipe_name) => run_pipe_client_stdio(pipe_name),
            None => 1,
        };
        std::process::exit(code);
    }

    // 3. Named Pipe daemon (`--daemon --pipe <name>`)
    if argv.iter().any(|a| a == "--daemon") {
        std::process::exit(run_pipe_daemon(argv));
    }

    // 4. Raw native JSON-line helper stdio (`--native-stdio`)
    if argv.iter().any(|a| a == "--native-stdio") {
        let paused = argv.iter().any(|a| a == "--control-paused");
        std::process::exit(run_native_stdio_helper(paused));
    }

    // 5. Async modes: Chrome Native Messaging Host (`--native-host`), Extension Relay Hub
    //    (`--extension-hub` / `--extension-hub-daemon`), `--setup-extension`, `--self-test`,
    //    `--reload-extension`, or default MCP stdio
    let is_native_host = argv.iter().any(|a| a == "--native-host");
    let is_ext_hub = argv
        .iter()
        .any(|a| a == "--extension-hub" || a == "--extension-hub-daemon");
    let is_setup_ext = argv.iter().any(|a| a == "--setup-extension");
    let is_self_test = argv.iter().any(|a| a == "--self-test" || a == "--doctor");
    let is_reload_ext = argv.iter().any(|a| a == "--reload-extension");
    let is_mcp_explicit = argv.iter().any(|a| a == "--mcp");

    if is_native_host
        || is_ext_hub
        || is_setup_ext
        || is_self_test
        || is_reload_ext
        || is_mcp_explicit
        || (argv.is_empty() && exe_stem != "agy-desktop")
    {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("Failed to initialize Tokio runtime: {e}");
                std::process::exit(1);
            }
        };

        let exit_code = rt.block_on(async move {
            if is_setup_ext {
                setup_extension_bridge().await
            } else if is_self_test {
                run_self_test().await
            } else if is_reload_ext {
                run_reload_extension().await
            } else if is_native_host {
                match run_native_host_stdio().await {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("Native messaging host error: {e}");
                        1
                    }
                }
            } else if is_ext_hub {
                match run_extension_hub_daemon().await {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("Extension hub daemon error: {e}");
                        1
                    }
                }
            } else {
                run_mcp_stdio_server().await
            }
        });
        std::process::exit(exit_code);
    }

    // 6. CLI subcommand mode (`agy-computer-use.exe <subcommand> ...` or `agy-desktop.exe ...`)
    std::process::exit(run_cli(argv));
}
