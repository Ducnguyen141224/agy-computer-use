use crate::pipe_daemon::pipe_request;
use agy_protocol::{find_tool, validate_call};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::env;
use std::io::{self, Read, Write};
use std::sync::OnceLock;

const CLI_HELP_TEXT: &str = "AGY computer use: windows/observe/find/read/act/query/system/batch/session/capture [--json JSON].\nUpdater & Diagnostics: --version, --self-test, --setup-extension, --reload-extension, --check-update [--json], --update [--force] [--json].\nAliases: snapshot, list-windows, click REF, set-value REF TEXT, press REF Ctrl+A, launch APP, clipboard-get, resize-window --window-id ID --width N --height N.\nCLI refs live in a current-user-only memory daemon (idle timeout 5 minutes). daemon-stop clears its state.\nCapture omits image bytes by default; --png writes PNG bytes to stdout, --include-image includes base64. Nothing is recorded to disk.\n";

fn action_alias(cmd: &str) -> Option<&'static str> {
    match cmd {
        "click" => Some("click"),
        "right-click" => Some("right_click"),
        "double-click" => Some("double_click"),
        "triple-click" => Some("triple_click"),
        "hover" => Some("hover"),
        "drag" => Some("drag"),
        "type" => Some("type_text"),
        "set-value" => Some("set_value"),
        "paste" => Some("paste"),
        "select-text" => Some("select_text"),
        "clear" => Some("clear"),
        "focus" => Some("focus"),
        "select" => Some("select"),
        "toggle" => Some("toggle"),
        "check" => Some("check"),
        "uncheck" => Some("uncheck"),
        "expand" => Some("expand"),
        "collapse" => Some("collapse"),
        "scroll" => Some("scroll"),
        "scroll-to" => Some("scroll_into_view"),
        "press" => Some("press_key"),
        "mouse-click" => Some("click_point"),
        "mouse-move" => Some("mouse_move"),
        "mouse-wheel" => Some("mouse_wheel"),
        "mouse-drag" => Some("drag_point"),
        "click-mark" => Some("click_mark"),
        "click-ocr" => Some("click_ocr"),
        _ => None,
    }
}

fn system_alias(cmd: &str) -> Option<&'static str> {
    match cmd {
        "status" => Some("status"),
        "permissions" => Some("permissions"),
        "version" => Some("version"),
        "launch" => Some("launch"),
        "close-app" => Some("close_app"),
        "close-window" => Some("close_window"),
        "window-info" => Some("window_info"),
        "list-apps" => Some("list_apps"),
        "list-displays" => Some("list_displays"),
        "focus-window" => Some("focus_window"),
        "resize-window" => Some("resize"),
        "move-window" => Some("move"),
        "minimize" => Some("minimize"),
        "maximize" => Some("maximize"),
        "restore" => Some("restore"),
        "snap-left" => Some("snap_left"),
        "snap-right" => Some("snap_right"),
        "center-window" => Some("center_window"),
        "set-topmost" => Some("set_topmost"),
        "clipboard-get" => Some("clipboard_get"),
        "clipboard-set" => Some("clipboard_set"),
        "clipboard-clear" => Some("clipboard_clear"),
        "clipboard-save" => Some("clipboard_save"),
        "clipboard-restore" => Some("clipboard_restore"),
        "list-surfaces" => Some("list_surfaces"),
        "open-system-surface" => Some("open_surface"),
        "close-surface" => Some("close_surface"),
        "list-notifications" => Some("list_notifications"),
        "dismiss-notification" => Some("dismiss_notification"),
        "dismiss-all-notifications" => Some("dismiss_all_notifications"),
        "notification-action" => Some("notification_action"),
        "cursor-config" => Some("cursor_config"),
        "cursor-status" => Some("cursor_status"),
        "cursor-remove" => Some("cursor_remove"),
        "control-status" => Some("control_status"),
        "control-start" => Some("control_start"),
        "control-end" => Some("control_end"),
        "control-stop" => Some("control_stop"),
        "control-resume" => Some("control_resume"),
        _ => None,
    }
}

fn number_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^-?\d+(?:\.\d+)?$").expect("valid CLI number regex"))
}

pub fn default_pipe_name() -> String {
    let username = env::var("USERNAME")
        .or_else(|_| env::var("USER"))
        .unwrap_or_else(|_| "user".to_string());
    let exe = env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "agy-computer-use.exe".to_string());
    let mut hasher = Sha256::new();
    hasher.update(format!("{username}|{exe}").as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("agy-cu-{hex}")
}

fn omit_images_in_place(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if map.get("image").is_some_and(Value::is_string) {
                map.remove("image");
                map.insert("image_omitted".to_string(), Value::Bool(true));
            }
            for v in map.values_mut() {
                omit_images_in_place(v);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                omit_images_in_place(item);
            }
        }
        _ => {}
    }
}

fn emit_cli_error(message: &str) -> i32 {
    let payload = json!({
        "ok": false,
        "error": {
            "code": "CLI_ERROR",
            "message": message,
            "retry": "observe_first"
        }
    });
    println!("{}", serde_json::to_string(&payload).unwrap_or_default());
    1
}

/// Executes a CLI command (MCP wire contract).
pub fn run_cli(argv: &[String]) -> i32 {
    let command = argv.first().map(String::as_str).unwrap_or("help");

    if matches!(command, "help" | "--help" | "-h") {
        print!("{CLI_HELP_TEXT}");
        let _ = io::stdout().flush();
        return 0;
    }

    let rest = if argv.is_empty() { &[][..] } else { &argv[1..] };
    let mut options = Map::new();
    let mut positional: Vec<String> = Vec::new();
    let mut png = false;
    let mut include_image = false;

    let mut idx = 0usize;
    while idx < rest.len() {
        let val = &rest[idx];
        if val == "--png" {
            png = true;
            idx += 1;
            continue;
        }
        if val == "--include-image" {
            include_image = true;
            idx += 1;
            continue;
        }
        if !val.starts_with("--") {
            positional.push(val.clone());
            idx += 1;
            continue;
        }
        let key = val[2..].replace('-', "_");
        let next = rest.get(idx + 1);
        match next {
            None => {
                options.insert(key, Value::Bool(true));
                idx += 1;
            }
            Some(raw) if raw.starts_with("--") => {
                options.insert(key, Value::Bool(true));
                idx += 1;
            }
            Some(raw) => {
                idx += 2;
                let parsed_val = if raw == "true"
                    || raw == "false"
                    || number_regex().is_match(raw)
                    || raw.starts_with('[')
                    || raw.starts_with('{')
                {
                    serde_json::from_str::<Value>(raw)
                        .unwrap_or_else(|_| Value::String(raw.clone()))
                } else {
                    Value::String(raw.clone())
                };
                options.insert(key, parsed_val);
            }
        }
    }

    let pipe_name = options
        .get("pipe")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(default_pipe_name);

    if command == "daemon-stop" {
        let reply = pipe_request("shutdown", &json!({}), &pipe_name, false);
        println!("{}", serde_json::to_string(&reply).unwrap_or_default());
        return 0;
    }

    let use_stdin = options.get("stdin").and_then(Value::as_bool) == Some(true);

    let mut args_obj: Map<String, Value> = match options.get("json") {
        None => options.clone(),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(m)) => m,
            Ok(_) => return emit_cli_error("arguments has the wrong type."),
            Err(e) => return emit_cli_error(&format!("Invalid JSON in --json: {e}")),
        },
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return emit_cli_error("arguments has the wrong type."),
    };
    args_obj.remove("json");
    args_obj.remove("pipe");
    args_obj.remove("stdin");

    let mut method = command.to_string();
    if command == "list-windows" {
        method = "windows".to_string();
    } else if command == "snapshot" {
        method = "observe".to_string();
    } else if command == "screenshot" {
        method = "capture".to_string();
    } else if command == "ocr" {
        method = "read".to_string();
        args_obj
            .entry("operation".to_string())
            .or_insert_with(|| Value::String("ocr".to_string()));
        if let Some(p0) = positional.first() {
            args_obj
                .entry("window_id".to_string())
                .or_insert_with(|| Value::String(p0.clone()));
        }
    } else if let Some(act_name) = action_alias(command) {
        method = "act".to_string();
        args_obj.insert("action".to_string(), Value::String(act_name.to_string()));
        if command == "click-ocr" {
            if let Some(p0) = positional.first() {
                args_obj
                    .entry("window_id".to_string())
                    .or_insert_with(|| Value::String(p0.clone()));
            }
            if let Some(p1) = positional.get(1) {
                args_obj
                    .entry("text".to_string())
                    .or_insert_with(|| Value::String(p1.clone()));
            }
        } else {
            if let Some(p0) = positional.first() {
                args_obj.insert("ref".to_string(), Value::String(p0.clone()));
            }
            if matches!(command, "type" | "set-value" | "paste" | "select-text") {
                if let Some(p1) = positional.get(1) {
                    args_obj.insert("text".to_string(), Value::String(p1.clone()));
                }
            } else if command == "select" {
                if let Some(p1) = positional.get(1) {
                    args_obj.insert("option".to_string(), Value::String(p1.clone()));
                }
            } else if command == "press" {
                if let Some(p1) = positional.get(1) {
                    args_obj.insert("key".to_string(), Value::String(p1.clone()));
                }
            } else if command == "drag" {
                if let Some(p1) = positional.get(1) {
                    args_obj.insert("to_ref".to_string(), Value::String(p1.clone()));
                }
            }
        }
    } else if let Some(sys_op) = system_alias(command) {
        method = "system".to_string();
        args_obj.insert("operation".to_string(), Value::String(sys_op.to_string()));
        if command == "launch" {
            if let Some(p0) = positional.first() {
                args_obj.insert("app".to_string(), Value::String(p0.clone()));
            }
        } else if command == "clipboard-set" {
            if let Some(p0) = positional.first() {
                args_obj.insert("text".to_string(), Value::String(p0.clone()));
            }
        } else if matches!(
            command,
            "snap-left"
                | "snap-right"
                | "center-window"
                | "focus-window"
                | "window-info"
                | "minimize"
                | "maximize"
                | "restore"
                | "close-window"
                | "close-app"
        ) {
            if let Some(p0) = positional.first() {
                args_obj
                    .entry("window_id".to_string())
                    .or_insert_with(|| Value::String(p0.clone()));
            }
        }
    } else if matches!(command, "get" | "is" | "wait") {
        method = "query".to_string();
        args_obj.insert("operation".to_string(), Value::String(command.to_string()));
        if let Some(p0) = positional.first() {
            args_obj.insert("ref".to_string(), Value::String(p0.clone()));
        }
    } else if command == "session" {
        if !args_obj.contains_key("operation") {
            let op = positional.first().map(String::as_str).unwrap_or("info");
            args_obj.insert("operation".to_string(), Value::String(op.to_string()));
        }
        if let Some(p1) = positional.get(1) {
            args_obj.insert("session_id".to_string(), Value::String(p1.clone()));
        }
    }

    if use_stdin {
        let mut buf = String::new();
        if let Err(e) = io::stdin().read_to_string(&mut buf) {
            return emit_cli_error(&format!("Failed reading stdin: {e}"));
        }
        args_obj.insert("text".to_string(), Value::String(buf));
    }

    let tool_name = format!("desktop_{method}");
    let Some(tool) = find_tool(&tool_name) else {
        return emit_cli_error("Unknown CLI command. Run with help.");
    };
    if matches!(method.as_str(), "run" | "context" | "help") {
        return emit_cli_error(
            "The persistent JavaScript runtime and task context require the MCP server. Native CLI commands remain available.",
        );
    }

    let args_val = Value::Object(args_obj);
    if let Err(err) = validate_call(tool, &args_val) {
        return emit_cli_error(&err.message);
    }

    let native_args = if method == "batch" {
        let mut cloned = args_val.clone();
        if let Some(obj) = cloned.as_object_mut() {
            if let Some(cmds) = obj.get("commands").and_then(Value::as_array) {
                let mapped: Vec<Value> = cmds
                    .iter()
                    .map(|entry| {
                        let sub_tool = entry
                            .get("tool")
                            .and_then(Value::as_str)
                            .unwrap_or("desktop_system");
                        let sub_method = sub_tool.strip_prefix("desktop_").unwrap_or(sub_tool);
                        let sub_params = entry.get("arguments").cloned().unwrap_or(json!({}));
                        json!({
                            "method": sub_method,
                            "params": sub_params
                        })
                    })
                    .collect();
                obj.insert("commands".to_string(), Value::Array(mapped));
            }
        }
        cloned
    } else {
        args_val
    };

    let mut reply = pipe_request(&method, &native_args, &pipe_name, true);
    let ok = reply.get("ok").and_then(Value::as_bool) == Some(true);

    if png && ok {
        if let Some(b64) = reply
            .get("data")
            .and_then(|d| d.get("image"))
            .and_then(Value::as_str)
        {
            if let Ok(bytes) = BASE64.decode(b64) {
                let mut out = io::stdout().lock();
                let _ = out.write_all(&bytes);
                let _ = out.flush();
                return 0;
            }
        }
    }

    if !include_image {
        if let Some(data) = reply.get_mut("data") {
            omit_images_in_place(data);
        }
    }

    println!("{}", serde_json::to_string(&reply).unwrap_or_default());

    let verif_failed = reply
        .get("data")
        .and_then(|d| d.get("verification"))
        .and_then(Value::as_str)
        == Some("failed");
    let batch_failed = reply
        .get("data")
        .and_then(|d| d.get("results"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|r| r.get("ok").and_then(Value::as_bool) != Some(true))
        });

    if !ok || verif_failed || batch_failed {
        1
    } else {
        0
    }
}
