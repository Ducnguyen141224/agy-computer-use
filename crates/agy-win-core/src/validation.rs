use crate::args::{arg_flag, arg_text, has_prop, is_fully_qualified_windows_path};
use crate::native::validate_chord;
use agy_protocol::{validate_call_by_name, AgyError, AgyResult};
use serde_json::{json, Value};
use std::path::Path;

/// Normalizes a single `batch` entry from either native `{ "method", "params" }`
/// or MCP `{ "tool": "desktop_<method>", "arguments" }` into `(method, params)`.
pub fn normalize_batch_entry(entry: &Value) -> AgyResult<(String, Value)> {
    let Some(obj) = entry.as_object() else {
        return Err(AgyError::invalid_argument(
            "Each batch command must be an object.",
        ));
    };
    if let Some(method_val) = obj.get("method") {
        let Some(method) = method_val.as_str() else {
            return Err(AgyError::invalid_argument(
                "batch command method must be a string.",
            ));
        };
        let Some(params) = obj.get("params") else {
            return Err(AgyError::invalid_argument(
                "batch command params is required.",
            ));
        };
        Ok((method.to_string(), params.clone()))
    } else if let Some(tool_val) = obj.get("tool") {
        let Some(tool) = tool_val.as_str() else {
            return Err(AgyError::invalid_argument(
                "batch command tool must be a string.",
            ));
        };
        let Some(method) = tool.strip_prefix("desktop_") else {
            return Err(AgyError::invalid_argument("This method cannot be batched."));
        };
        let Some(params) = obj.get("arguments") else {
            return Err(AgyError::invalid_argument(
                "batch command arguments is required.",
            ));
        };
        Ok((method.to_string(), params.clone()))
    } else {
        Err(AgyError::invalid_argument(
            "Batch command needs method/params or tool/arguments.",
        ))
    }
}

pub fn validate_command(method: &str, args: &Value) -> AgyResult<()> {
    if !args.is_object() {
        return Err(AgyError::invalid_argument(
            "Command arguments must be an object.",
        ));
    }

    if method == "batch" {
        let Some(commands) = args.get("commands").and_then(Value::as_array) else {
            return Err(AgyError::invalid_argument(
                "Batch needs 1-15 prevalidated commands.",
            ));
        };
        if commands.is_empty() || commands.len() > 15 {
            return Err(AgyError::invalid_argument(
                "Batch needs 1-15 prevalidated commands.",
            ));
        }
        // Check unknown top-level batch keys
        if let Some(obj) = args.as_object() {
            for k in obj.keys() {
                if !matches!(k.as_str(), "commands" | "stop_on_error" | "timeout_ms") {
                    return Err(AgyError::invalid_argument(format!(
                        "arguments.{k} is unknown."
                    )));
                }
            }
        }
        let _ = crate::args::arg_flag(args, "stop_on_error", true)?;
        let _ = crate::args::arg_number(args, "timeout_ms", 8000, 100, 10000)?;

        let mut capture_count = 0usize;
        for cmd in commands {
            let (sub_method, sub_params) = normalize_batch_entry(cmd)?;
            if !matches!(
                sub_method.as_str(),
                "windows" | "observe" | "find" | "act" | "query" | "system" | "capture" | "read"
            ) {
                return Err(AgyError::invalid_argument("This method cannot be batched."));
            }
            if sub_method == "capture" {
                capture_count += 1;
            }
            validate_command(&sub_method, &sub_params)?;
            if sub_method == "system" {
                if let Some(op) = arg_text(&sub_params, "operation", 80)? {
                    if matches!(
                        op.as_str(),
                        "control_resume" | "control_start" | "control_end"
                    ) {
                        return Err(AgyError::invalid_argument(
                            "Resume must be a direct user-requested operation, never a batch step.",
                        ));
                    }
                }
            }
        }
        if capture_count > 4 {
            return Err(AgyError::invalid_argument(
                "A batch can contain at most four captures.",
            ));
        }
        return Ok(());
    }

    // Preserve specific native error codes (`ACTION_UNSUPPORTED` / `SYSTEM_SHORTCUT`) on press_key before generic schema rejection
    if method == "act" && arg_text(args, "action", 80)?.as_deref() == Some("press_key") {
        if let Some(key) = arg_text(args, "key", 50)? {
            let force = arg_flag(args, "force", false)?;
            validate_chord(&key, force)?;
        }
    }

    let tool_name = match method {
        "windows" => "desktop_windows",
        "observe" => "desktop_observe",
        "find" => "desktop_find",
        "read" => "desktop_read",
        "act" => "desktop_act",
        "system" => "desktop_system",
        "query" => "desktop_query",
        "capture" => "desktop_capture",
        "session" => "desktop_session",
        _ => return Err(AgyError::invalid_argument("Unknown desktop operation.")),
    };

    // Note: internal `Observe` call from `WaitText` passes `text_any: true` on `find`; strip internal-only flag for schema check if present.
    if method == "find" && has_prop(args, "text_any") {
        let mut cleaned = args.clone();
        if let Some(obj) = cleaned.as_object_mut() {
            obj.remove("text_any");
        }
        validate_call_by_name(tool_name, &cleaned)?;
    } else {
        validate_call_by_name(tool_name, args)?;
    }

    // Native filesystem checks from `DesktopService.Validation.cs`
    if method == "system" && arg_text(args, "operation", 80)?.as_deref() == Some("launch") {
        if let Some(cwd) = arg_text(args, "cwd", 2048)? {
            if !is_fully_qualified_windows_path(&cwd) || !Path::new(&cwd).is_dir() {
                return Err(AgyError::invalid_argument(
                    "cwd must be an existing absolute directory.",
                ));
            }
        }
        if let Some(profile) = arg_text(args, "profile_dir", 2048)? {
            let p = Path::new(&profile);
            let non_empty_dir = p.is_dir()
                && std::fs::read_dir(p)
                    .map(|mut it| it.next().is_some())
                    .unwrap_or(true);
            if !is_fully_qualified_windows_path(&profile) || p.is_file() || non_empty_dir {
                return Err(AgyError::invalid_argument(
                    "CDP needs a new or empty absolute profile directory; the caller owns its lifetime.",
                ));
            }
        }
    }

    let _ = json!(null);
    Ok(())
}
