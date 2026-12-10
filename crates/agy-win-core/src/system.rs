use crate::args::{
    arg_f64, arg_flag, arg_number, arg_text, has_prop, is_fully_qualified_windows_path,
    trim_ellipsis,
};
use crate::clipboard::{
    read_clipboard_files, read_clipboard_image, read_clipboard_text, restore_clipboard_snapshot,
    save_clipboard_snapshot, write_clipboard_files, write_clipboard_image_file,
    write_clipboard_text,
};
use crate::filters::{contains_ignore_case, eq_ignore_case, matches_loose};
use crate::native::{
    activate_start_menu_via_cmd_hwnd, choose_cdp_port, current_pid, cursor_and_clip_diagnostic,
    display_for_hwnd, dpi_awareness_diagnostic, enumerate_win32_top_windows, executable_path,
    extended_frame_bounds, fetch_loopback_json, find_window_by_class, foreground_owns,
    foreground_window, integrity_level, interactive_desktop, is_cloaked, is_descendant_process,
    is_elevated, is_iconic, is_topmost, is_window, is_window_visible, is_zoomed, job_ui_limits,
    key_chord, launch_application, list_displays, listening_port, os_build_version,
    os_version_string, post_close_message, process_name, process_started_ticks,
    require_input_privilege, root_ancestor, set_window_pos, show_window,
    terminate_process_generation, token_flags, window_class_name, window_rect, window_text,
    window_thread_pid, LaunchedProcess, WinRect,
};
use crate::notifications::{read_notification_center, try_read_winrt};
use crate::observe::{embedded_surface_kind, is_shell_host_active, surface_kind};
use crate::state::{CursorProfileMeta, DesktopEngine, WindowEntry, REF_LIFETIME};
use crate::uia::{UiaContext, UiaElem, CT_BUTTON};
use agy_protocol::{decode_png, AgyError, AgyResult, VisionHooks};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::UI::Accessibility::{
    TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_ClassNamePropertyId,
};

const PROTECTED_PROCESSES: &[&str] = &[
    "explorer",
    "sihost",
    "csrss",
    "winlogon",
    "dwm",
    "lsass",
    "services",
    "svchost",
    "startmenuexperiencehost",
    "shellexperiencehost",
    "shellhost",
    "searchhost",
];

#[derive(Clone)]
pub struct SurfaceDescriptor {
    pub key: String,
    pub kind: String,
    pub pid: u32,
    pub handle: isize,
    pub name: String,
    pub element: Option<UiaElem>,
}

pub fn shell_panel_type(ctx: &UiaContext, hwnd: isize) -> Option<&'static str> {
    let root = ctx.from_handle(hwnd).ok()?;
    if read_notification_center(ctx, &root).recognized {
        return Some("action_center");
    }
    if root.class_name().ok().as_deref() == Some("ControlCenterWindow")
        || root
            .find_subtree_first_by_auto_id(ctx, "ControlCenterRegion")
            .ok()
            .flatten()
            .is_some()
    {
        return Some("quick_settings");
    }
    None
}

pub fn read_surface_descriptors_raw(
    ctx: &UiaContext,
    selected: Option<&WindowEntry>,
    filter: Option<&str>,
    query: Option<&str>,
    cmd_hwnd_raw: isize,
) -> (Vec<SurfaceDescriptor>, bool) {
    let mut result: Vec<SurfaceDescriptor> = Vec::new();
    let mut complete = true;

    let try_add = |out: &mut Vec<SurfaceDescriptor>, item: SurfaceDescriptor| {
        let filter_ok = match filter {
            None => true,
            Some(f) => {
                item.kind == f
                    || (item.kind == "shell_panel" && shell_panel_type(ctx, item.handle) == Some(f))
            }
        };
        let query_ok = match query {
            None => true,
            Some(q) => contains_ignore_case(&item.name, q),
        };
        if filter_ok && query_ok {
            out.push(item);
        }
    };

    let mut all_hwnds = enumerate_win32_top_windows();
    let mut seen: HashSet<isize> = all_hwnds.iter().copied().collect();
    if let Ok(root) = ctx.root_element() {
        if let Ok(children) = root.find_all_children(ctx) {
            for child in children.into_iter().take(100) {
                if let Ok(h) = child.native_window_handle() {
                    if h != 0 && is_window(h) && seen.insert(h) {
                        all_hwnds.push(h);
                    }
                }
            }
        }
    }

    for hwnd in all_hwnds {
        if hwnd == cmd_hwnd_raw || !is_window_visible(hwnd) || is_cloaked(hwnd) {
            continue;
        }
        let (_, pid) = window_thread_pid(hwnd);
        if let Some(sel) = selected {
            if pid != sel.pid {
                continue;
            }
        }
        if let Some(kind) = surface_kind(ctx, hwnd, pid) {
            match process_started_ticks(pid) {
                Ok(started) => {
                    let text = window_text(hwnd);
                    try_add(
                        &mut result,
                        SurfaceDescriptor {
                            key: format!("{pid}:{started}:{hwnd}"),
                            kind: kind.to_string(),
                            pid,
                            handle: hwnd,
                            name: trim_ellipsis(&text, 200),
                            element: None,
                        },
                    );
                }
                Err(_) => complete = false,
            }
        }
        if result.len() >= 60 {
            complete = false;
            break;
        }
    }

    let Some(sel) = selected else {
        return (result, complete);
    };

    let clock = Instant::now();
    let mut visits = 0usize;
    let mut pending: VecDeque<(UiaElem, usize)> = VecDeque::new();
    match ctx.from_handle(sel.handle) {
        Ok(root) => {
            pending.push_back((root, 0));
            while let Some((element, depth)) = pending.pop_front() {
                if visits >= 500 || clock.elapsed() >= Duration::from_millis(1500) {
                    break;
                }
                visits += 1;
                if depth > 0 && !element.is_offscreen().unwrap_or(true) {
                    if let Some(kind) = embedded_surface_kind(&element) {
                        let nh = element.native_window_handle().unwrap_or(0);
                        if nh == 0 || nh == sel.handle {
                            let rid = element.runtime_id().unwrap_or_default();
                            let pid = element.process_id().unwrap_or(sel.pid);
                            let nm = element.name().unwrap_or_default();
                            try_add(
                                &mut result,
                                SurfaceDescriptor {
                                    key: rid,
                                    kind: kind.to_string(),
                                    pid,
                                    handle: sel.handle,
                                    name: trim_ellipsis(&nm, 200),
                                    element: Some(element.clone()),
                                },
                            );
                        }
                    }
                }
                let mut child_opt = match ctx.first_child(&element) {
                    Ok(c) => c,
                    Err(_) => {
                        complete = false;
                        continue;
                    }
                };
                if depth >= 12 {
                    if child_opt.is_some() {
                        complete = false;
                    }
                    continue;
                }
                while let Some(child) = child_opt {
                    if pending.len() >= 500 {
                        complete = false;
                        break;
                    }
                    pending.push_back((child.clone(), depth + 1));
                    child_opt = ctx.next_sibling(&child).ok().flatten();
                }
            }
            if !pending.is_empty() {
                complete = false;
            }
        }
        Err(_) => complete = false,
    }

    (result, complete)
}

pub fn window_info_value(window: &WindowEntry) -> AgyResult<Value> {
    let title = window_text(window.handle);
    let Some(rect) = window_rect(window.handle) else {
        return Err(AgyError::new(
            "WINDOW_NOT_FOUND",
            "Window disappeared while reading its geometry.",
        ));
    };
    Ok(json!({
        "id": window.id,
        "pid": window.pid,
        "title": trim_ellipsis(&title, 200),
        "bounds": {
            "x": rect.left,
            "y": rect.top,
            "width": rect.width(),
            "height": rect.height()
        },
        "minimized": is_iconic(window.handle),
        "maximized": is_zoomed(window.handle),
        "topmost": is_topmost(window.handle),
        "foreground": foreground_window() == window.handle
    }))
}

impl DesktopEngine {
    pub fn system_operation(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let operation = arg_text(args, "operation", 60)?.unwrap_or_else(|| "status".to_string());

        match operation.as_str() {
            "control_status" => return hooks.control_request("control_status", args),
            "control_start" => return hooks.control_request("control_start", args),
            "control_end" => {
                self.readers.clear();
                return hooks.control_request("control_end", args);
            }
            "control_resume" => {
                hooks.clear_user_stopped();
                return hooks.control_request("control_resume", args);
            }
            "control_stop" => return hooks.control_request("control_stop", args),
            "status" | "permissions" | "version" => {
                return self.system_status(args, hooks);
            }
            "cursor_config" | "cursor_status" | "cursor_remove" => {
                return self.cursor_operation(args, &operation, hooks);
            }
            "list_displays" => {
                let displays: Vec<Value> = list_displays()
                    .into_iter()
                    .map(|d| {
                        json!({
                            "id": d.id,
                            "primary": d.primary,
                            "bounds": d.bounds.to_json(),
                            "work_area": d.work_area.to_json()
                        })
                    })
                    .collect();
                return Ok(json!({ "displays": displays }));
            }
            "list_apps" => {
                let _ = self.list_windows(&json!({ "limit": 60 }), hooks);
                let mut grouped: HashMap<u32, Vec<String>> = HashMap::new();
                let mut pid_order: Vec<u32> = Vec::new();
                let entries: Vec<WindowEntry> = self.windows.values().cloned().collect();
                for entry in entries {
                    if self.valid_window(&entry)
                        && is_window_visible(entry.handle)
                        && !is_cloaked(entry.handle)
                        && !self.owns_overlay_hwnd(entry.handle, hooks)
                    {
                        if !grouped.contains_key(&entry.pid) {
                            pid_order.push(entry.pid);
                        }
                        grouped.entry(entry.pid).or_default().push(entry.id);
                    }
                }
                let apps: Vec<Value> = pid_order
                    .into_iter()
                    .filter_map(|pid| {
                        let wins = grouped.remove(&pid)?;
                        Some(json!({
                            "pid": pid,
                            "app": process_name(pid),
                            "windows": wins
                        }))
                    })
                    .collect();
                return Ok(json!({
                    "apps": apps,
                    "scope": "running apps with visible top-level windows"
                }));
            }
            "launch" => return self.launch(args, hooks),
            "clipboard_get" => return self.clipboard_get(args),
            "clipboard_set" => return self.clipboard_set(args),
            "clipboard_clear" => {
                let seq = write_clipboard_text("", self.cmd_hwnd)?;
                return Ok(json!({
                    "delivery": "sent",
                    "empty": true,
                    "sequence": seq
                }));
            }
            "clipboard_save" => {
                if self.clipboard_snapshots.len() >= 3 {
                    return Err(AgyError::new(
                        "CACHE_LIMIT",
                        "Restore an earlier clipboard snapshot before saving another.",
                    ));
                }
                let snap = save_clipboard_snapshot()?;
                let seq = self.next_seq();
                let token = format!("clip-{}-{seq}", self.epoch);
                self.clipboard_snapshots.insert(token.clone(), snap);
                return Ok(json!({
                    "token": token,
                    "memory_only": true
                }));
            }
            "clipboard_restore" => {
                let token = arg_text(args, "token", 120)?.unwrap_or_default();
                let Some(snap) = self.clipboard_snapshots.remove(&token) else {
                    return Err(AgyError::new(
                        "STALE_TOKEN",
                        "Clipboard snapshot is unavailable in this session.",
                    ));
                };
                restore_clipboard_snapshot(&snap, self.cmd_hwnd)?;
                return Ok(json!({
                    "delivery": "sent",
                    "restored": true
                }));
            }
            "list_surfaces" => return self.list_surfaces(args, hooks),
            "open_surface" => return self.open_surface(args, hooks),
            "close_surface" => return self.close_surface(args, hooks),
            "list_notifications" => return self.notifications(args, "list", hooks),
            "dismiss_notification" => return self.notifications(args, "dismiss", hooks),
            "dismiss_all_notifications" => return self.notifications(args, "dismiss_all", hooks),
            "notification_action" => return self.notifications(args, "action", hooks),
            _ => {}
        }

        let window = self.get_window(arg_text(args, "window_id", 120)?.as_deref())?;
        match operation.as_str() {
            "window_info" => return window_info_value(&window),
            "focus_window" => {
                if !self.activate_hwnd(window.handle, hooks) {
                    let details = self.describe_window_blocker(&window, None, "not_sent", hooks);
                    return Err(AgyError::with_details(
                        "FOCUS_DENIED",
                        "Windows did not grant foreground focus.",
                        details,
                    ));
                }
            }
            "move" | "resize" => {
                let Some(rect) = window_rect(window.handle) else {
                    return Err(AgyError::new(
                        "WINDOW_NOT_FOUND",
                        "Window geometry is unavailable.",
                    ));
                };
                let x = if operation == "move" {
                    arg_number(args, "x", rect.left, -32768, 32767)?
                } else {
                    rect.left
                };
                let y = if operation == "move" {
                    arg_number(args, "y", rect.top, -32768, 32767)?
                } else {
                    rect.top
                };
                let width = if operation == "resize" {
                    arg_number(args, "width", rect.width(), 100, 8192)?
                } else {
                    rect.width()
                };
                let height = if operation == "resize" {
                    arg_number(args, "height", rect.height(), 80, 8192)?
                } else {
                    rect.height()
                };
                if operation == "move" {
                    let target_rect = WinRect::from_xywh(x, y, width, height);
                    let intersects_any = list_displays()
                        .iter()
                        .any(|d| d.work_area.intersects(&target_rect));
                    if !intersects_any {
                        return Err(AgyError::invalid_argument(
                            "The moved window must intersect a display work area.",
                        ));
                    }
                }
                if !set_window_pos(window.handle, 0, x, y, width, height, 0x0004 | 0x0010) {
                    return Err(AgyError::new(
                        "WINDOW_OPERATION_FAILED",
                        "Windows rejected the geometry change.",
                    ));
                }
            }
            "minimize" => {
                show_window(window.handle, 6);
            }
            "maximize" => {
                show_window(window.handle, 3);
            }
            "restore" => {
                show_window(window.handle, 9);
            }
            "snap_left" | "snap_right" | "center_window" => {
                self.snap_or_center_window(&window, &operation, args, hooks)?;
            }
            "set_topmost" => {
                let pname = process_name(window.pid).to_ascii_lowercase();
                if PROTECTED_PROCESSES.contains(&pname.as_str())
                    || matches!(
                        surface_kind(&self.uia, window.handle, window.pid),
                        Some("taskbar" | "start_menu")
                    )
                    || window.pid == current_pid()
                {
                    return Err(AgyError::new(
                        "PROTECTED_PROCESS",
                        "System shell windows cannot have their topmost state modified.",
                    ));
                }
                require_input_privilege(window.pid)?;
                let want_top = arg_flag(args, "topmost", false)?;
                let after = if want_top { -1isize } else { -2isize };
                if !set_window_pos(window.handle, after, 0, 0, 0, 0, 0x0001 | 0x0002 | 0x0010) {
                    return Err(AgyError::new(
                        "WINDOW_OPERATION_FAILED",
                        "Windows rejected the topmost state change.",
                    ));
                }
            }
            "close_window" | "close_app" => {
                let pname = process_name(window.pid).to_ascii_lowercase();
                if PROTECTED_PROCESSES.contains(&pname.as_str()) || window.pid == current_pid() {
                    return Err(AgyError::new(
                        "PROTECTED_PROCESS",
                        "This system process cannot be closed by the plugin.",
                    ));
                }
                if operation == "close_app" && arg_flag(args, "force", false)? {
                    require_input_privilege(window.pid)?;
                    let exited = terminate_process_generation(window.pid, window.started, 1500)?;
                    return Ok(json!({
                        "delivery": "sent",
                        "verification": if exited { "passed" } else { "failed" },
                        "pid": window.pid,
                        "forced": true,
                        "scope": "selected process generation only"
                    }));
                }
                if operation == "close_app" {
                    let _ = self.list_windows(&json!({ "limit": 60 }), hooks);
                }
                let targets: Vec<WindowEntry> = if operation == "close_app" {
                    self.windows
                        .values()
                        .filter(|e| e.pid == window.pid && self.valid_window(e))
                        .cloned()
                        .collect()
                } else {
                    vec![window.clone()]
                };
                for t in &targets {
                    self.get_window(Some(&t.id))?;
                }
                for t in &targets {
                    self.get_window(Some(&t.id))?;
                    if !post_close_message(t.handle) {
                        return Err(AgyError::new(
                            "WINDOW_OPERATION_FAILED",
                            "Close request could not be posted.",
                        ));
                    }
                }
                return Ok(json!({
                    "delivery": "sent",
                    "verification": "not_requested",
                    "note": "A polite close request was posted. Unsaved-document dialogs may keep the app open; inspect before proceeding."
                }));
            }
            _ => return Err(AgyError::invalid_argument("Unknown system operation.")),
        }

        self.delay_ms(50, hooks)?;
        Ok(json!({
            "delivery": "sent",
            "window": window_info_value(&window)?
        }))
    }

    fn system_status(&self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let taskbar = find_window_by_class("Shell_TrayWnd");
        let (_, taskbar_pid) = window_thread_pid(taskbar);
        let (logical, physical, clip) = cursor_and_clip_diagnostic();
        let fg = foreground_window();
        let (_, fg_pid) = window_thread_pid(fg);
        let fg_class = window_class_name(fg);

        let caps = hooks
            .control_request("capabilities", &json!({ "operation": "capabilities" }))
            .ok();
        let ocr_langs: Vec<String> = caps
            .as_ref()
            .and_then(|c| c.get("ocr_languages"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let win_capture = caps
            .as_ref()
            .and_then(|c| c.get("window_capture"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let control_status = hooks
            .control_request("control_status", &json!({ "operation": "control_status" }))
            .unwrap_or_else(|_| json!({ "armed": false, "paused": false, "active": false }));

        let cur_pid = current_pid();
        let mut map = Map::new();
        map.insert("platform".to_string(), json!("windows"));
        map.insert("version".to_string(), json!(env!("CARGO_PKG_VERSION")));
        map.insert("os_build".to_string(), json!(os_version_string()));
        map.insert(
            "interactive_desktop".to_string(),
            json!(interactive_desktop()),
        );
        map.insert("elevated".to_string(), json!(is_elevated()));
        map.insert("integrity".to_string(), json!(integrity_level(cur_pid).0));
        map.insert("memory_only".to_string(), json!(true));
        map.insert("ocr_available".to_string(), json!(!ocr_langs.is_empty()));
        map.insert("ocr_languages".to_string(), json!(ocr_langs));
        map.insert("control".to_string(), control_status);
        map.insert("process_id".to_string(), json!(cur_pid));
        map.insert("coordinate_system".to_string(), json!("physical_pixels"));
        map.insert(
            "taskbar".to_string(),
            json!({
                "exists": taskbar != 0,
                "visible": taskbar != 0 && is_window_visible(taskbar),
                "cloaked": taskbar != 0 && is_cloaked(taskbar),
                "integrity": integrity_level(taskbar_pid).0
            }),
        );
        map.insert(
            "held_input".to_string(),
            json!("not_supported; every gesture releases its keys/buttons"),
        );
        map.insert("window_capture".to_string(), json!(win_capture));
        map.insert("screen_capture".to_string(), json!(true));
        map.insert("accessibility".to_string(), json!("UIA3 (CUIAutomation8)"));
        map.insert("session_id".to_string(), json!(self.current_session));

        if arg_flag(args, "diagnostic", false)? {
            map.insert(
                "diagnostic".to_string(),
                json!({
                    "dpi_awareness": dpi_awareness_diagnostic(),
                    "logical_cursor": { "x": logical.x, "y": logical.y },
                    "physical_cursor": { "x": physical.x, "y": physical.y },
                    "clip": clip.to_json(),
                    "foreground_app": process_name(fg_pid),
                    "foreground_class": fg_class,
                    "helper_token": token_flags(cur_pid),
                    "shell_token": token_flags(taskbar_pid),
                    "job_ui_limits": job_ui_limits()
                }),
            );
        }
        Ok(Value::Object(map))
    }

    fn cursor_operation(
        &mut self,
        args: &Value,
        operation: &str,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<Value> {
        let agent = arg_text(args, "agent", 80)?.unwrap_or_else(|| self.cursor_agent.clone());
        if operation == "cursor_status" {
            return hooks.control_request("cursor_status", args);
        }
        if operation == "cursor_remove" {
            self.cursor_profiles.remove(&agent);
            if self.cursor_profiles.is_empty() {
                self.cursor_require_agent = false;
            }
            if self.cursor_agent == agent {
                self.cursor_agent = self
                    .cursor_profiles
                    .keys()
                    .next()
                    .cloned()
                    .unwrap_or_else(|| "default".to_string());
            }
            return hooks.control_request("cursor_remove", args);
        }

        // cursor_config validation matching the strict protocol specification (merging onto `prior` profile)
        if !self.cursor_profiles.contains_key(&agent) && self.cursor_profiles.len() >= 8 {
            return Err(AgyError::new(
                "CACHE_LIMIT",
                "Remove an old cursor profile before creating another.",
            ));
        }
        let prior = self
            .cursor_profiles
            .get(&agent)
            .cloned()
            .unwrap_or_default();
        let options = args.get("cursor").cloned().unwrap_or_else(|| json!({}));
        for color_key in ["accent", "fill", "rim"] {
            if let Some(c) = arg_text(&options, color_key, 7)? {
                let is_hex6 = c.len() == 7
                    && c.starts_with('#')
                    && c.bytes().skip(1).all(|b| b.is_ascii_hexdigit());
                if !is_hex6 || c.eq_ignore_ascii_case("#FF00FF") {
                    return Err(AgyError::invalid_argument(
                        "Cursor colors use #RRGGBB; magenta is reserved for transparency.",
                    ));
                }
            }
        }
        let size = arg_number(&options, "size", prior.size, 12, 128)?;
        let travel_ms = arg_number(&options, "travel_ms", prior.travel_ms, 0, 2000)?;
        let _dwell_ms = arg_number(&options, "dwell_ms", 1500, 100, 10000)?;
        let hotspot_x = arg_number(&options, "hotspot_x", prior.hotspot_x, 0, 127)?;
        let hotspot_y = arg_number(&options, "hotspot_y", prior.hotspot_y, 0, 127)?;
        let ptr_hx = arg_number(
            &options,
            "pointer_hotspot_x",
            prior.pointer_hotspot_x,
            0,
            127,
        )?;
        let ptr_hy = arg_number(
            &options,
            "pointer_hotspot_y",
            prior.pointer_hotspot_y,
            0,
            127,
        )?;
        let pause_ms = arg_number(&options, "pause_ms", prior.pause_ms, 0, 300)?;
        let _ = arg_f64(&options, "bow", 0.0)?;
        let _ = arg_f64(&options, "overshoot", 0.0)?;
        let _ = arg_f64(&options, "tremor", 0.0)?;

        let mut travel_min_ms = if has_prop(&options, "travel_min_ms") {
            Some(arg_number(&options, "travel_min_ms", 0, 0, 2000)?)
        } else {
            prior.travel_min_ms
        };
        let mut travel_max_ms = if has_prop(&options, "travel_max_ms") {
            Some(arg_number(&options, "travel_max_ms", 0, 0, 2000)?)
        } else {
            prior.travel_max_ms
        };
        if has_prop(&options, "travel_ms") {
            travel_min_ms = None;
            travel_max_ms = None;
        }
        if travel_min_ms.is_some() != travel_max_ms.is_some()
            || matches!((travel_min_ms, travel_max_ms), (Some(mn), Some(mx)) if mn > mx)
        {
            return Err(AgyError::invalid_argument(
                "Cursor travel range needs both min and max with min <= max.",
            ));
        }
        let effective_max_travel = travel_max_ms.unwrap_or(travel_ms);
        if pause_ms > 0 && effective_max_travel + pause_ms > 700 {
            return Err(AgyError::invalid_argument(
                "Cursor travel plus pre-action pause cannot exceed 700 ms.",
            ));
        }
        if hotspot_x >= size || hotspot_y >= size || ptr_hx >= size || ptr_hy >= size {
            return Err(AgyError::invalid_argument(
                "Cursor hotspots must be within their displayed size.",
            ));
        }

        validate_cursor_png(
            arg_text(args, "image_path", 2048)?.as_deref(),
            arg_text(&options, "png_base64", 60000)?.as_deref(),
        )?;
        validate_cursor_png(
            arg_text(&options, "pointer_image_path", 2048)?.as_deref(),
            arg_text(&options, "pointer_png_base64", 60000)?.as_deref(),
        )?;

        let reply = hooks.control_request("cursor_config", args)?;
        self.cursor_profiles.insert(
            agent.clone(),
            CursorProfileMeta {
                size,
                hotspot_x,
                hotspot_y,
                pointer_hotspot_x: ptr_hx,
                pointer_hotspot_y: ptr_hy,
                travel_ms,
                travel_min_ms,
                travel_max_ms,
                pause_ms,
            },
        );
        self.cursor_agent = agent;
        if let Some(ma) = options.get("multi_agent").and_then(Value::as_bool) {
            self.cursor_require_agent = ma;
        }
        Ok(reply)
    }

    fn snap_or_center_window(
        &self,
        window: &WindowEntry,
        operation: &str,
        args: &Value,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        require_input_privilege(window.pid)?;
        let displays = list_displays();
        let target_disp = if let Some(disp_id) = arg_text(args, "display_id", 200)? {
            let Some(found) = displays
                .into_iter()
                .find(|d| eq_ignore_case(&d.id, &disp_id))
            else {
                return Err(AgyError::invalid_argument(format!(
                    "Unknown display_id '{disp_id}'. Use list_displays."
                )));
            };
            found
        } else {
            display_for_hwnd(window.handle)
                .or_else(|| displays.into_iter().next())
                .ok_or_else(|| {
                    AgyError::new("DISPLAY_NOT_FOUND", "No active display monitor found.")
                })?
        };
        let work = target_disp.work_area;

        if is_iconic(window.handle) || is_zoomed(window.handle) {
            show_window(window.handle, 9);
            self.delay_ms(35, hooks)?;
        }
        let Some(raw_rect) = window_rect(window.handle) else {
            return Err(AgyError::new(
                "WINDOW_NOT_FOUND",
                "Window geometry is unavailable.",
            ));
        };

        let ext_frame = extended_frame_bounds(window.handle).unwrap_or(raw_rect);
        let left_pad = (ext_frame.left - raw_rect.left).clamp(0, 32);
        let top_pad = (ext_frame.top - raw_rect.top).clamp(0, 32);
        let right_pad = (raw_rect.right - ext_frame.right).clamp(0, 32);
        let bottom_pad = (raw_rect.bottom - ext_frame.bottom).clamp(0, 32);

        let (target_vis_x, target_vis_y, target_vis_w, target_vis_h) = match operation {
            "snap_left" => (work.left, work.top, work.width() / 2, work.height()),
            "snap_right" => {
                let half_w = work.width() / 2;
                (
                    work.left + half_w,
                    work.top,
                    work.width() - half_w,
                    work.height(),
                )
            }
            _ => {
                let cur_vis_w = ext_frame.width().max(100);
                let cur_vis_h = ext_frame.height().max(80);
                let req_w = if has_prop(args, "width") {
                    arg_number(args, "width", cur_vis_w, 100, 8192)?
                } else {
                    cur_vis_w
                };
                let req_h = if has_prop(args, "height") {
                    arg_number(args, "height", cur_vis_h, 80, 8192)?
                } else {
                    cur_vis_h
                };
                let w = work.width().min(req_w);
                let h = work.height().min(req_h);
                let x = work.left + (work.width() - w) / 2;
                let y = work.top + (work.height() - h) / 2;
                (x, y, w, h)
            }
        };

        let final_x = target_vis_x - left_pad;
        let final_y = target_vis_y - top_pad;
        let final_w = target_vis_w + left_pad + right_pad;
        let final_h = target_vis_h + top_pad + bottom_pad;

        let _ = hooks.presentation_request(&json!({
            "operation": "focus_monitor",
            "x": work.left,
            "y": work.top,
            "width": work.width(),
            "height": work.height()
        }));

        if !set_window_pos(
            window.handle,
            0,
            final_x,
            final_y,
            final_w,
            final_h,
            0x0004 | 0x0010,
        ) {
            return Err(AgyError::new(
                "WINDOW_OPERATION_FAILED",
                "Windows rejected the snap/center geometry change.",
            ));
        }
        Ok(())
    }

    fn launch(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let Some(mut app) = arg_text(args, "app", 2048)? else {
            return Err(AgyError::invalid_argument(
                "launch needs an executable name or absolute .exe path.",
            ));
        };
        if !app.to_ascii_lowercase().ends_with(".exe") {
            app.push_str(".exe");
        }

        let executable: Option<String> = if is_fully_qualified_windows_path(&app) {
            Path::new(&app).is_file().then_some(app)
        } else if app.contains(['\\', '/']) {
            return Err(AgyError::invalid_argument(
                "Use a full executable path, not a relative path.",
            ));
        } else {
            let windir = std::env::var("SystemRoot")
                .or_else(|_| std::env::var("WINDIR"))
                .unwrap_or_else(|_| "C:\\Windows".to_string());
            let sys32 = format!("{}\\System32", windir.trim_end_matches('\\'));
            let path_env = std::env::var("PATH").unwrap_or_default();
            let mut search_dirs = vec![sys32, windir];
            for part in path_env.split(';') {
                let clean = part.trim().trim_matches('"');
                if !clean.is_empty() {
                    search_dirs.push(clean.to_string());
                }
            }
            search_dirs.into_iter().find_map(|dir| {
                let cand = Path::new(&dir).join(&app);
                cand.is_file().then(|| cand.to_string_lossy().to_string())
            })
        };

        let Some(executable) = executable else {
            return Err(AgyError::new(
                "APP_NOT_FOUND",
                "The executable was not found. Use an absolute .exe path.",
            ));
        };

        let stem = Path::new(&executable)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        if arg_flag(args, "attach", false)? {
            let _ = self.list_windows(&json!({ "query": stem, "limit": 60 }), hooks);
            let full_target = std::fs::canonicalize(&executable)
                .unwrap_or_else(|_| Path::new(&executable).to_path_buf());
            let running: Vec<WindowEntry> = self
                .windows
                .values()
                .filter(|entry| {
                    if !self.valid_window(entry)
                        || !is_window_visible(entry.handle)
                        || is_cloaked(entry.handle)
                    {
                        return false;
                    }
                    let Some(ep) = executable_path(entry.pid) else {
                        return false;
                    };
                    let ep_canon =
                        std::fs::canonicalize(&ep).unwrap_or_else(|_| Path::new(&ep).to_path_buf());
                    eq_ignore_case(&ep_canon.to_string_lossy(), &full_target.to_string_lossy())
                })
                .cloned()
                .collect();

            if running.len() > 1 {
                return Err(AgyError::new(
                    "AMBIGUOUS_TARGET",
                    "Several matching windows are already running. Choose a returned window_id explicitly.",
                ));
            }
            if running.len() == 1 {
                if arg_flag(args, "activate", false)?
                    && !self.activate_hwnd(running[0].handle, hooks)
                {
                    return Err(AgyError::new(
                        "FOCUS_DENIED",
                        "The existing app did not receive foreground focus.",
                    ));
                }
                return Ok(json!({
                    "delivery": "already_satisfied",
                    "pid": running[0].pid,
                    "attached": true,
                    "window": window_info_value(&running[0])?
                }));
            }
        }

        let cwd = arg_text(args, "cwd", 2048)?;
        let mut env_overrides: HashMap<String, String> = HashMap::new();
        if let Some(env_obj) = args.get("env").and_then(Value::as_object) {
            for (k, v) in env_obj {
                if let Some(s) = v.as_str() {
                    env_overrides.insert(k.clone(), s.to_string());
                }
            }
        }

        let mut launch_args: Vec<String> = Vec::new();
        if let Some(arr) = args.get("args").and_then(Value::as_array) {
            if arr.len() > 30 {
                return Err(AgyError::invalid_argument(
                    "args must be an array with at most 30 strings.",
                ));
            }
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(AgyError::invalid_argument("Invalid app argument."));
                };
                if s.len() > 2048 {
                    return Err(AgyError::invalid_argument("Invalid app argument."));
                }
                launch_args.push(s.to_string());
            }
        }

        let debug_port: Option<u16> = if arg_flag(args, "cdp", false)? {
            let req_port = arg_number(args, "cdp_port", 0, 0, 65535)? as u16;
            Some(choose_cdp_port(req_port)?)
        } else {
            None
        };

        if let Some(port) = debug_port {
            let profile = arg_text(args, "profile_dir", 2048)?.unwrap_or_default();
            let p = Path::new(&profile);
            if p.is_dir()
                && std::fs::read_dir(p)
                    .map(|mut it| it.next().is_some())
                    .unwrap_or(true)
            {
                return Err(AgyError::invalid_argument(
                    "The debug profile directory is no longer empty. No process was launched.",
                ));
            }
            launch_args.push("--remote-debugging-address=127.0.0.1".to_string());
            launch_args.push(format!("--remote-debugging-port={port}"));
            launch_args.push(format!("--user-data-dir={profile}"));
        }

        let activate = arg_flag(args, "activate", false)?;
        let pre_handles: Option<HashSet<isize>> = if activate && debug_port.is_none() {
            let _ = self.list_windows(&json!({ "limit": 60 }), hooks);
            Some(
                self.windows
                    .values()
                    .filter(|w| self.valid_window(w))
                    .map(|w| w.handle)
                    .collect(),
            )
        } else {
            None
        };

        let process = launch_application(
            &executable,
            &launch_args,
            cwd.as_deref(),
            (!env_overrides.is_empty()).then_some(&env_overrides),
        )?;

        if let Some(port) = debug_port {
            return self.verify_cdp(&process, port, args, hooks);
        }

        if activate {
            let timer = Instant::now();
            let budget = arg_number(args, "timeout_ms", 6000, 100, 8000)? as u64;
            let mut exited_at: Option<u64> = None;

            loop {
                let _ = self.list_windows(&json!({ "limit": 60 }), hooks);
                let direct_cand = self
                    .windows
                    .values()
                    .find(|entry| {
                        entry.pid == process.pid
                            && self.valid_window(entry)
                            && is_window_visible(entry.handle)
                    })
                    .cloned();

                if let Some(cand) = direct_cand {
                    if self.activate_hwnd(cand.handle, hooks) {
                        return Ok(json!({
                            "delivery": "sent",
                            "pid": process.pid,
                            "verification": "passed",
                            "window": window_info_value(&cand)?
                        }));
                    }
                }

                if process.has_exited() {
                    let now_ms = timer.elapsed().as_millis() as u64;
                    let ex_ms = *exited_at.get_or_insert(now_ms);
                    let delegated = self
                        .windows
                        .values()
                        .find(|entry| {
                            if pre_handles
                                .as_ref()
                                .is_some_and(|ph| ph.contains(&entry.handle))
                            {
                                return false;
                            }
                            if !self.valid_window(entry)
                                || !is_window_visible(entry.handle)
                                || is_cloaked(entry.handle)
                            {
                                return false;
                            }
                            let w_title = window_text(entry.handle);
                            let p_name = process_name(entry.pid);
                            matches_loose(&w_title, &stem)
                                || matches_loose(&p_name, &stem)
                                || (stem.eq_ignore_ascii_case("calc")
                                    && matches_loose(&w_title, "Calculator"))
                                || (stem.eq_ignore_ascii_case("mspaint")
                                    && matches_loose(&w_title, "Paint"))
                        })
                        .cloned();

                    if let Some(del) = delegated {
                        if self.activate_hwnd(del.handle, hooks) {
                            return Ok(json!({
                                "delivery": "sent",
                                "pid": process.pid,
                                "delegated_pid": del.pid,
                                "verification": "passed",
                                "window": window_info_value(&del)?
                            }));
                        }
                    }

                    if now_ms.saturating_sub(ex_ms) >= budget.min(1400) {
                        break;
                    }
                }

                if timer.elapsed() >= Duration::from_millis(budget) {
                    break;
                }
                self.delay_ms(60, hooks)?;
            }

            return Ok(json!({
                "delivery": "sent",
                "pid": process.pid,
                "verification": "failed",
                "reason": "A foreground window of the launched process was not observed. Inspect before launching again."
            }));
        }

        Ok(json!({
            "delivery": "sent",
            "pid": process.pid,
            "verification": "not_requested",
            "note": "Use desktop_windows or wait for a matching window. A launcher process can exit before its application opens."
        }))
    }

    fn verify_cdp(
        &mut self,
        process: &LaunchedProcess,
        port: u16,
        args: &Value,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<Value> {
        let timer = Instant::now();
        let budget = arg_number(args, "timeout_ms", 6000, 100, 8000)? as u64;
        let endpoint = format!("http://127.0.0.1:{port}");
        let profile_dir = arg_text(args, "profile_dir", 2048)?;
        let activate = arg_flag(args, "activate", false)?;

        loop {
            let listeners = listening_port(port)?;
            if listeners.iter().any(|l| !l.loopback) {
                return Ok(json!({
                    "delivery": "sent",
                    "pid": process.pid,
                    "verification": "failed",
                    "reason": "Debug endpoint was not loopback-only. No endpoint was returned."
                }));
            }
            if !listeners.is_empty()
                && listeners
                    .iter()
                    .all(|l| is_descendant_process(l.pid, process.pid))
            {
                let owner_started = process_started_ticks(listeners[0].pid).unwrap_or(0);
                if owner_started >= process.started_ticks {
                    if let Some(ver_json) = fetch_loopback_json(port, "/json/version") {
                        let ws_url = ver_json
                            .get("webSocketDebuggerUrl")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let product = ver_json
                            .get("Browser")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let valid_ws = (ws_url
                            .starts_with(&format!("ws://127.0.0.1:{port}/devtools/browser/"))
                            || ws_url
                                .starts_with(&format!("ws://localhost:{port}/devtools/browser/")))
                            && product.len() <= 256;

                        if valid_ws {
                            let mut activated_win: Option<Value> = None;
                            let mut activate_ready = true;
                            if activate {
                                let _ = self.list_windows(&json!({ "limit": 60 }), hooks);
                                let cands: Vec<WindowEntry> = self
                                    .windows
                                    .values()
                                    .filter(|e| {
                                        self.valid_window(e)
                                            && is_window_visible(e.handle)
                                            && is_descendant_process(e.pid, process.pid)
                                    })
                                    .cloned()
                                    .collect();
                                if cands.len() == 1 && self.activate_hwnd(cands[0].handle, hooks) {
                                    activated_win = window_info_value(&cands[0]).ok();
                                } else {
                                    activate_ready = false;
                                }
                            }
                            if activate_ready {
                                let mut map = Map::new();
                                map.insert("delivery".to_string(), json!("sent"));
                                map.insert("pid".to_string(), json!(process.pid));
                                map.insert("verification".to_string(), json!("passed"));
                                map.insert(
                                    "cdp".to_string(),
                                    json!({
                                        "http_endpoint": endpoint,
                                        "port": port,
                                        "product": product,
                                        "websocket_url": ws_url
                                    }),
                                );
                                if let Some(w) = activated_win {
                                    map.insert("window".to_string(), w);
                                }
                                if let Some(pd) = profile_dir {
                                    map.insert("profile_dir".to_string(), json!(pd));
                                }
                                map.insert(
                                    "note".to_string(),
                                    json!("Fresh profile and a loopback endpoint owned by the launched process tree were verified. The caller owns the profile directory and browser lifetime."),
                                );
                                return Ok(Value::Object(map));
                            }
                        }
                    }
                }
            }

            if process.has_exited() && listeners.is_empty() {
                break;
            }
            if timer.elapsed() >= Duration::from_millis(budget) {
                break;
            }
            self.delay_ms_unchecked(80);
        }

        Ok(json!({
            "delivery": "sent",
            "pid": process.pid,
            "verification": "failed",
            "reason": "No owned Chromium debug endpoint was verified before timeout. Inspect the launched process before retrying."
        }))
    }

    fn clipboard_get(&self, args: &Value) -> AgyResult<Value> {
        let limit = arg_number(args, "limit", 1000, 1, 12000)? as usize;
        let want_img = arg_flag(args, "image", false)?;
        let format = arg_text(args, "format", 40)?
            .unwrap_or_else(|| if want_img { "image" } else { "text" }.to_string());

        if format == "files" {
            return read_clipboard_files();
        }
        if format == "auto" {
            let files = read_clipboard_files()?;
            let has_paths = files
                .get("file_paths")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let files_complete = files
                .get("complete")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if has_paths || !files_complete {
                return Ok(files);
            }
            let meta = read_clipboard_text(limit)?;
            if meta.get("has_image").and_then(Value::as_bool) != Some(true) {
                return Ok(meta);
            }
        }
        if matches!(format.as_str(), "image" | "auto") {
            return read_clipboard_image();
        }
        read_clipboard_text(limit)
    }

    fn clipboard_set(&self, args: &Value) -> AgyResult<Value> {
        if let Some(files_arr) = args.get("file_paths").and_then(Value::as_array) {
            let mut paths = Vec::with_capacity(files_arr.len());
            for item in files_arr {
                let Some(fp) = item.as_str() else {
                    return Err(AgyError::invalid_argument(
                        "file_paths items must be strings.",
                    ));
                };
                let p = Path::new(fp);
                if fp.contains('\0')
                    || !is_fully_qualified_windows_path(fp)
                    || (!p.is_file() && !p.is_dir())
                {
                    return Err(AgyError::invalid_argument(
                        "Every file reference must be an existing absolute file or directory. Clipboard was not changed.",
                    ));
                }
                paths.push(fp.to_string());
            }
            let seq = write_clipboard_files(&paths, self.cmd_hwnd)?;
            return Ok(json!({
                "delivery": "sent",
                "verification": "passed",
                "format": "files",
                "count": paths.len(),
                "sequence": seq,
                "verification_scope": "locked file-reference readback; no file copied or moved"
            }));
        }

        let text = arg_text(args, "text", 60000)?;
        let path = arg_text(args, "image_path", 2048)?;
        if text.is_none() == path.is_none() {
            return Err(AgyError::invalid_argument(
                "Specify exactly one of text or image_path.",
            ));
        }
        if let Some(txt) = text {
            let seq = write_clipboard_text(&txt, self.cmd_hwnd)?;
            return Ok(json!({
                "delivery": "sent",
                "verification": "passed",
                "characters": txt.encode_utf16().count(),
                "sequence": seq,
                "verification_scope": "locked clipboard text readback"
            }));
        }
        match path {
            Some(img_path) => write_clipboard_image_file(&img_path, self.cmd_hwnd),
            None => Err(AgyError::invalid_argument(
                "Specify exactly one of text or image_path.",
            )),
        }
    }

    pub fn is_active_surface(&self, window: &WindowEntry) -> bool {
        if foreground_owns(window.handle) {
            return true;
        }
        if process_name(window.pid).eq_ignore_ascii_case("StartMenuExperienceHost")
            && is_shell_host_active(&self.uia, window.handle)
        {
            return true;
        }
        if let Ok(win_el) = self.uia.from_handle(window.handle) {
            if let Ok(root_id) = win_el.runtime_id() {
                let mut focused = self.uia.focused_element();
                for _ in 0..20 {
                    let Some(f) = focused else { break };
                    if f.runtime_id().ok().as_deref() == Some(root_id.as_str()) {
                        return true;
                    }
                    let nh = f.native_window_handle().unwrap_or(0);
                    if nh != 0 && root_ancestor(nh) == window.handle {
                        return true;
                    }
                    focused = self.uia.parent(&f);
                }
            }
        }
        false
    }

    fn click_shell_control(
        &mut self,
        window: &WindowEntry,
        target: &UiaElem,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        require_input_privilege(window.pid)?;
        if !self.activate_hwnd(window.handle, hooks) {
            return Err(AgyError::new(
                "FOCUS_DENIED",
                "Windows did not activate the selected shell surface.",
            ));
        }
        let rectangle = target
            .bounding_rect()
            .map_err(|e| e.into_agy_error("not_sent"))?;
        if rectangle.is_empty() {
            return Err(AgyError::new(
                "NOT_ACTIONABLE",
                "Shell control has no visible geometry.",
            ));
        }
        let Some(bounds) = window_rect(window.handle) else {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "Shell geometry is unavailable.",
            ));
        };
        let cap = self.capture(
            &json!({
                "window_id": window.id,
                "max_dimension": 200,
                "region": {
                    "x": (rectangle.x as i32) - bounds.left,
                    "y": (rectangle.y as i32) - bounds.top,
                    "width": rectangle.width as i32,
                    "height": rectangle.height as i32
                }
            }),
            hooks,
        )?;
        if target.bounding_rect().ok() != Some(rectangle) {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "Shell control moved during capture. Observe again.",
            ));
        }
        let cap_id = cap
            .get("capture_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let w = cap.get("width").and_then(Value::as_i64).unwrap_or(2) as i32;
        let h = cap.get("height").and_then(Value::as_i64).unwrap_or(2) as i32;
        let _ = self.act(
            &json!({
                "action": "click_point",
                "window_id": window.id,
                "capture_id": cap_id,
                "x": w / 2,
                "y": h / 2
            }),
            hooks,
        )?;
        Ok(())
    }

    pub fn list_surfaces(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let diagnostic = arg_flag(args, "diagnostic", false)?;
        if !diagnostic {
            return self.list_scoped_surfaces(args, hooks);
        }

        let selected = arg_text(args, "window_id", 120)?;
        let mut items = Vec::new();
        let fg = foreground_window();

        for hwnd in self.enumerate_all_windows(hooks) {
            let visible = is_window_visible(hwnd) && !is_cloaked(hwnd);
            if !visible {
                continue;
            }
            let Ok(entry) = self.register_window(hwnd) else {
                continue;
            };
            if let Some(ref sel) = selected {
                if &entry.id != sel {
                    continue;
                }
            }
            let app = process_name(entry.pid).to_ascii_lowercase();
            if matches!(
                app.as_str(),
                "explorer" | "startmenuexperiencehost" | "shellexperiencehost" | "shellhost"
            ) {
                let cls = window_class_name(hwnd);
                let rect = window_rect(hwnd).unwrap_or_default();
                let offscreen = self
                    .uia
                    .from_handle(hwnd)
                    .ok()
                    .and_then(|el| el.is_offscreen().ok());
                items.push(json!({
                    "kind": "diagnostic",
                    "app": app,
                    "class_name": cls,
                    "visible": visible,
                    "uia_offscreen": offscreen,
                    "width": rect.width(),
                    "height": rect.height(),
                    "foreground": fg == hwnd,
                    "window": { "id": entry.id, "pid": entry.pid }
                }));
            }
            if items.len() >= 60 {
                break;
            }
        }

        Ok(json!({
            "surfaces": items,
            "note": "Only currently visible top-level surfaces are listed. Menus/dialogs can be separate windows; inspect a returned window before acting."
        }))
    }

    fn list_scoped_surfaces(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let selected = match arg_text(args, "window_id", 120)? {
            Some(id) => Some(self.get_window(Some(&id))?),
            None => None,
        };
        let requested = arg_text(args, "surface", 40)?;

        if requested.as_deref() == Some("focused") {
            let owner = match selected {
                Some(s) => s,
                None => self.register_window(foreground_window())?,
            };
            let focus = self.query(
                &json!({ "operation": "focused", "window_id": owner.id }),
                hooks,
            )?;
            let r = focus
                .get("item")
                .and_then(|i| i.get("ref"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            return Ok(json!({
                "surfaces": [{
                    "kind": "focused",
                    "root_ref": r,
                    "window": window_info_value(&owner)?
                }],
                "complete": true
            }));
        }

        let text_q = arg_text(args, "text", 500)?;
        let (descs, mut complete) = read_surface_descriptors_raw(
            &self.uia,
            selected.as_ref(),
            requested.as_deref(),
            text_q.as_deref(),
            self.cmd_hwnd.0 as isize,
        );

        let mut items = Vec::new();
        for item in descs {
            if item.element.is_none() && self.owns_overlay_hwnd(item.handle, hooks) {
                continue;
            }
            let win_res = match item.element {
                None => self.register_window(item.handle),
                Some(_) => selected.clone().ok_or_else(|| {
                    AgyError::new(
                        "WINDOW_NOT_FOUND",
                        "Choose a window_id returned by desktop_windows in this server session.",
                    )
                }),
            };
            let Ok(win) = win_res else {
                complete = false;
                continue;
            };
            let subtype = if item.kind == "shell_panel" {
                shell_panel_type(&self.uia, item.handle)
            } else {
                None
            };
            let root_ref = match item.element {
                Some(ref el) => self.add_ref(&win, el).ok(),
                None => None,
            };
            let Ok(winfo) = window_info_value(&win) else {
                complete = false;
                continue;
            };
            let mut m = Map::new();
            m.insert("kind".to_string(), json!(item.kind));
            if let Some(st) = subtype {
                m.insert("surface".to_string(), json!(st));
            }
            m.insert("name".to_string(), json!(item.name));
            if let Some(rr) = root_ref {
                m.insert("root_ref".to_string(), json!(rr));
            }
            m.insert("window".to_string(), winfo);
            items.push(Value::Object(m));
        }

        let scope = if selected.is_none() {
            "visible top-level surfaces; choose window_id to include in-window menus, sheets and alerts"
        } else {
            "selected app top-level surfaces and a bounded subtree of the selected window"
        };

        Ok(json!({
            "surfaces": items,
            "complete": complete,
            "scope": scope
        }))
    }

    pub fn open_surface(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let Some(surface) = arg_text(args, "surface", 40)? else {
            return Err(AgyError::invalid_argument("surface is required."));
        };

        if matches!(
            surface.as_str(),
            "action_center" | "system_tray_overflow" | "quick_settings"
        ) {
            let visible = self.list_surfaces(&json!({}), hooks)?;
            if let Some(arr) = visible.get("surfaces").and_then(Value::as_array) {
                for item in arr {
                    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                    let matched = (surface == "system_tray_overflow"
                        && kind == "system_tray_overflow")
                        || (kind == "shell_panel"
                            && item
                                .get("window")
                                .and_then(|w| w.get("id"))
                                .and_then(Value::as_str)
                                .and_then(|wid| self.get_window(Some(wid)).ok())
                                .and_then(|w| shell_panel_type(&self.uia, w.handle))
                                == Some(surface.as_str()));
                    if matched {
                        return Ok(json!({
                            "delivery": "already_satisfied",
                            "verification": "passed",
                            "surface": item
                        }));
                    }
                }
            }
        }

        if surface == "start_menu" {
            let visible = self.list_surfaces(&json!({}), hooks)?;
            if let Some(existing) =
                visible
                    .get("surfaces")
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter()
                            .find(|it| it.get("kind").and_then(Value::as_str) == Some("start_menu"))
                    })
            {
                return Ok(json!({
                    "delivery": "already_satisfied",
                    "verification": "passed",
                    "surface": existing
                }));
            }
            let taskbar = find_window_by_class("Shell_TrayWnd");
            if taskbar == 0 {
                return Err(AgyError::new(
                    "SURFACE_NOT_FOUND",
                    "Taskbar window was not found.",
                ));
            }
            let (_, tb_pid) = window_thread_pid(taskbar);
            require_input_privilege(tb_pid)?;

            if activate_start_menu_via_cmd_hwnd(self.cmd_hwnd) {
                self.delay_ms(180, hooks)?;
                let surfaces = self.list_surfaces(&json!({}), hooks)?;
                return Ok(json!({
                    "delivery": "sent",
                    "verification": "not_requested",
                    "requested_surface": surface,
                    "mechanism": "DEF_WINDOW_PROC_SC_TASKLIST",
                    "surfaces": surfaces
                }));
            }

            let root = self
                .uia
                .from_handle(taskbar)
                .map_err(|e| e.into_agy_error("not_sent"))?;
            let buttons = root
                .find_descendants_by_automation_id(&self.uia, "StartButton")
                .unwrap_or_default();
            if buttons.len() == 1 {
                let entry = self.register_window(taskbar)?;
                if !buttons[0].invoke().unwrap_or(false) {
                    self.click_shell_control(&entry, &buttons[0], hooks)?;
                }
            } else {
                let mut check = || self.check_stop(hooks);
                key_chord("Win", false, &mut check, |ms| {
                    let _ = self.delay_ms(ms, hooks);
                })?;
            }
            self.delay_ms(180, hooks)?;
            let surfaces = self.list_surfaces(&json!({}), hooks)?;
            return Ok(json!({
                "delivery": "sent",
                "verification": "not_requested",
                "requested_surface": surface,
                "surfaces": surfaces
            }));
        }

        if surface == "taskbar" {
            let taskbar = find_window_by_class("Shell_TrayWnd");
            if taskbar == 0 {
                return Err(AgyError::new(
                    "SURFACE_NOT_FOUND",
                    "Taskbar window was not found.",
                ));
            }
            let mut check = || self.check_stop(hooks);
            key_chord("Win+T", false, &mut check, |ms| {
                let _ = self.delay_ms(ms, hooks);
            })?;
            let entry = self.register_window(taskbar)?;
            for _ in 0..15 {
                if self.is_active_surface(&entry) {
                    break;
                }
                self.delay_ms(20, hooks)?;
            }
            if !self.is_active_surface(&entry) && !self.activate_hwnd(taskbar, hooks) {
                return Err(AgyError::new(
                    "FOCUS_DENIED",
                    "Taskbar did not receive focus.",
                ));
            }
            return Ok(json!({
                "delivery": "sent",
                "window": window_info_value(&entry)?
            }));
        }

        if surface == "system_tray_overflow" {
            let taskbar = find_window_by_class("Shell_TrayWnd");
            if taskbar == 0 {
                return Err(AgyError::new(
                    "SURFACE_NOT_FOUND",
                    "Taskbar window was not found.",
                ));
            }
            let root = self
                .uia
                .from_handle(taskbar)
                .map_err(|e| e.into_agy_error("not_sent"))?;
            let mut matches = root
                .find_descendants_by_class(&self.uia, "SystemTray.ChevronIconView")
                .unwrap_or_default();
            if matches.is_empty() {
                if let (Ok(c1), Ok(c2)) = (
                    self.uia
                        .string_prop_condition(UIA_AutomationIdPropertyId, "SystemTrayIcon"),
                    self.uia
                        .string_prop_condition(UIA_ClassNamePropertyId, "SystemTray.NormalButton"),
                ) {
                    if let Ok(and_c) = self.uia.and_condition(&c1, &c2) {
                        matches = root
                            .find_all(TreeScope_Descendants, &and_c)
                            .unwrap_or_default();
                    }
                }
            }
            if matches.len() != 1 {
                return Err(AgyError::new(
                    "AMBIGUOUS_TARGET",
                    "Could not identify one overflow chevron. Observe the taskbar and choose its control explicitly.",
                ));
            }
            if !matches[0].invoke().unwrap_or(false) {
                let entry = self.register_window(taskbar)?;
                self.click_shell_control(&entry, &matches[0], hooks)?;
            }
        } else {
            let taskbar = find_window_by_class("Shell_TrayWnd");
            if taskbar == 0 || !self.activate_hwnd(taskbar, hooks) {
                return Err(AgyError::new(
                    "FOCUS_DENIED",
                    "Taskbar could not be activated for this shell shortcut.",
                ));
            }
            let (_, _, build) = os_build_version();
            let chord = match surface.as_str() {
                "system_tray" => "Win+B",
                "action_center" => {
                    if build >= 22000 {
                        "Win+N"
                    } else {
                        "Win+A"
                    }
                }
                "quick_settings" => {
                    if build >= 22000 {
                        "Win+A"
                    } else {
                        return Err(AgyError::new(
                            "SURFACE_NOT_SUPPORTED",
                            "This Windows version has no separate quick settings panel.",
                        ));
                    }
                }
                _ => return Err(AgyError::invalid_argument("Unknown system surface.")),
            };
            let mut check = || self.check_stop(hooks);
            key_chord(chord, false, &mut check, |ms| {
                let _ = self.delay_ms(ms, hooks);
            })?;
        }

        self.delay_ms(180, hooks)?;
        let fg = foreground_window();
        let fg_info = if fg != 0 {
            self.register_window(fg)
                .ok()
                .and_then(|w| window_info_value(&w).ok())
        } else {
            None
        };
        let surfaces = self.list_surfaces(&json!({}), hooks)?;
        let mut map = Map::new();
        map.insert("delivery".to_string(), json!("sent"));
        map.insert("verification".to_string(), json!("not_requested"));
        map.insert("requested_surface".to_string(), json!(surface));
        if let Some(fi) = fg_info {
            map.insert("foreground".to_string(), fi);
        }
        map.insert("surfaces".to_string(), surfaces);
        Ok(Value::Object(map))
    }

    fn close_surface(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let surface_window = self.get_window(arg_text(args, "window_id", 120)?.as_deref())?;
        if let Some(surface_ref) = arg_text(args, "ref", 120)? {
            let scoped = self.resolve_ref(Some(&surface_ref), true, "not_sent")?;
            if scoped.window.id != surface_window.id
                || embedded_surface_kind(&scoped.element).is_none()
            {
                return Err(AgyError::invalid_argument(
                    "Ref must identify a visible menu, sheet, dialog or alert in the selected window.",
                ));
            }
        } else if surface_kind(&self.uia, surface_window.handle, surface_window.pid).is_none() {
            return Err(AgyError::invalid_argument(
                "This window is not an observed system/menu/dialog surface. In-window surfaces need their root_ref as ref.",
            ));
        }

        if !self.is_active_surface(&surface_window)
            && !self.activate_hwnd(surface_window.handle, hooks)
        {
            return Err(AgyError::new(
                "WINDOW_NOT_FOREGROUND",
                "Selected surface is not active in the foreground input context.",
            ));
        }
        let mut check = || self.check_stop(hooks);
        key_chord("Escape", false, &mut check, |ms| {
            let _ = self.delay_ms(ms, hooks);
        })?;
        Ok(json!({
            "delivery": "sent",
            "verification": "not_requested"
        }))
    }

    fn notification_window(
        &mut self,
        id: Option<&str>,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<WindowEntry> {
        if let Some(win_id) = id {
            let window = self.get_window(Some(win_id))?;
            let is_panel =
                surface_kind(&self.uia, window.handle, window.pid) == Some("shell_panel");
            let recognized = self
                .uia
                .from_handle(window.handle)
                .map(|r| read_notification_center(&self.uia, &r).recognized)
                .unwrap_or(false);
            if !is_panel || !recognized {
                return Err(AgyError::new(
                    "SURFACE_NOT_FOUND",
                    "Open and observe the visible Windows notification center first.",
                ));
            }
            return Ok(window);
        }

        let mut candidates = Vec::new();
        let surfaces = self.list_surfaces(&json!({}), hooks)?;
        if let Some(arr) = surfaces.get("surfaces").and_then(Value::as_array) {
            for item in arr {
                if item.get("kind").and_then(Value::as_str) != Some("shell_panel") {
                    continue;
                }
                let Some(wid) = item
                    .get("window")
                    .and_then(|w| w.get("id"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                if let Ok(cand) = self.get_window(Some(wid)) {
                    if let Ok(root) = self.uia.from_handle(cand.handle) {
                        if read_notification_center(&self.uia, &root).recognized {
                            candidates.push(cand);
                        }
                    }
                }
            }
        }
        let mut iter = candidates.into_iter();
        let Some(only) = iter.next() else {
            return Err(AgyError::new(
                "SURFACE_NOT_FOUND",
                "Choose one visible notification center window from list_surfaces.",
            ));
        };
        if iter.next().is_some() {
            return Err(AgyError::new(
                "AMBIGUOUS_TARGET",
                "Choose one visible notification center window from list_surfaces.",
            ));
        }
        Ok(only)
    }

    pub fn notifications(
        &mut self,
        args: &Value,
        operation: &str,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<Value> {
        if arg_flag(args, "open", false)? {
            let _ = self.open_surface(&json!({ "surface": "action_center" }), hooks)?;
        }

        if operation == "list" {
            let req_win_id = arg_text(args, "window_id", 120)?;
            let app_filter = arg_text(args, "app", 2048)?;
            let text_filter = arg_text(args, "text", 12000)?;
            let limit = arg_number(args, "limit", 30, 1, 80)? as usize;

            let (winrt_status, winrt_items) = if req_win_id.is_none() {
                try_read_winrt()
            } else {
                ("skipped".to_string(), Vec::new())
            };

            if req_win_id.is_none() && winrt_status == "allowed" {
                let filtered: Vec<_> = winrt_items
                    .into_iter()
                    .filter(|card| {
                        let app_ok = app_filter
                            .as_deref()
                            .is_none_or(|a| contains_ignore_case(&card.app, a));
                        let txt_ok = text_filter.as_deref().is_none_or(|t| {
                            contains_ignore_case(&format!("{}\n{}", card.title, card.body), t)
                        });
                        app_ok && txt_ok
                    })
                    .collect();
                let complete = filtered.len() <= limit;
                let list: Vec<Value> = filtered
                    .into_iter()
                    .take(limit)
                    .map(|card| {
                        let mut m = Map::new();
                        m.insert("id".to_string(), json!(card.id));
                        m.insert("app".to_string(), json!(card.app));
                        m.insert("title".to_string(), json!(card.title));
                        if !card.body.is_empty() {
                            m.insert("body".to_string(), json!(card.body));
                        }
                        Value::Object(m)
                    })
                    .collect();
                return Ok(json!({
                    "source": "winrt_listener",
                    "winrt_status": winrt_status,
                    "notifications": list,
                    "count": list.len(),
                    "complete": complete
                }));
            }

            let window = self.notification_window(req_win_id.as_deref(), hooks)?;
            let root = self
                .uia
                .from_handle(window.handle)
                .map_err(|e| e.into_agy_error("not_sent"))?;
            let scan = read_notification_center(&self.uia, &root);
            if !scan.recognized {
                return Err(AgyError::new(
                    "SURFACE_NOT_SUPPORTED",
                    "The active shell panel does not expose the recognized notification list. Use desktop_observe for this Windows build.",
                ));
            }

            let now = Instant::now();
            self.notification_identities.retain(|k, _| {
                self.references
                    .get(k)
                    .is_some_and(|cached| cached.expires > now)
            });
            if self.notification_identities.len() > 160 {
                self.notification_identities.clear();
            }

            let filtered: Vec<_> = scan
                .cards
                .into_iter()
                .filter(|card| {
                    let app_ok = app_filter
                        .as_deref()
                        .is_none_or(|a| contains_ignore_case(&card.app, a));
                    let txt_ok = text_filter.as_deref().is_none_or(|t| {
                        contains_ignore_case(&format!("{}\n{}", card.title, card.body), t)
                    });
                    app_ok && txt_ok
                })
                .collect();

            let mut complete = scan.complete && filtered.len() <= limit;
            let mut result_cards: Vec<Value> = Vec::new();

            for card in filtered.into_iter().take(limit) {
                let mut generated: Vec<String> = Vec::new();
                let card_build: Result<Value, ()> = (|| {
                    let card_ref = self.add_ref(&window, &card.element).map_err(|_| ())?;
                    generated.push(card_ref.clone());
                    let expanded = card.element.try_expanded_str();
                    let mut action_vals = Vec::new();
                    for btn in &card.actions {
                        let aref = self.add_ref(&window, btn).map_err(|_| ())?;
                        generated.push(aref.clone());
                        let aname = btn.name().map_err(|_| ())?;
                        action_vals.push(json!({
                            "ref": aref,
                            "name": aname
                        }));
                    }
                    self.notification_identities
                        .insert(card_ref.clone(), card.identity());
                    let mut m = Map::new();
                    m.insert("ref".to_string(), json!(card_ref));
                    m.insert("app".to_string(), json!(card.app));
                    m.insert("title".to_string(), json!(card.title));
                    if !card.body.is_empty() {
                        m.insert("body".to_string(), json!(card.body));
                    }
                    m.insert("dismissible".to_string(), json!(card.dismiss.is_some()));
                    if let Some(exp) = expanded {
                        m.insert("expanded".to_string(), json!(exp));
                    }
                    m.insert("actions".to_string(), Value::Array(action_vals));
                    Ok(Value::Object(m))
                })();

                match card_build {
                    Ok(v) => result_cards.push(v),
                    Err(()) => {
                        complete = false;
                        for g in generated {
                            self.references.remove(&g);
                            self.notification_identities.remove(&g);
                        }
                    }
                }
            }

            let clear_btns = root
                .find_descendants_by_automation_id(&self.uia, "ClearAllButton")
                .unwrap_or_default();
            let dismiss_all_ref = if clear_btns.len() == 1 {
                self.add_ref(&window, &clear_btns[0]).ok()
            } else {
                None
            };

            let mut out = Map::new();
            out.insert("window_id".to_string(), json!(window.id));
            out.insert("winrt_status".to_string(), json!(winrt_status));
            out.insert("notifications".to_string(), json!(result_cards));
            out.insert("count".to_string(), json!(result_cards.len()));
            out.insert("complete".to_string(), json!(complete));
            if let Some(dar) = dismiss_all_ref {
                out.insert("dismiss_all_ref".to_string(), json!(dar));
            }
            out.insert(
                "scope".to_string(),
                json!("materialized notification cards in the active shell accessibility tree; collapsed/virtualized groups may require expansion"),
            );
            return Ok(Value::Object(out));
        }

        if operation == "dismiss_all" {
            if let Some(app_filter) = arg_text(args, "app", 2048)? {
                let req_win = arg_text(args, "window_id", 120)?;
                let window = self.notification_window(req_win.as_deref(), hooks)?;
                let root = self
                    .uia
                    .from_handle(window.handle)
                    .map_err(|e| e.into_agy_error("not_sent"))?;
                let scan = read_notification_center(&self.uia, &root);
                if !scan.recognized || !scan.complete {
                    return Err(AgyError::new(
                        "NOTIFICATION_SCAN_INCOMPLETE",
                        "App groups could not be completely identified. No dismissal was sent.",
                    ));
                }
                let groups: Vec<_> = scan
                    .groups
                    .iter()
                    .filter(|g| eq_ignore_case(&g.app, &app_filter))
                    .cloned()
                    .collect();
                if groups.is_empty()
                    && scan
                        .cards
                        .iter()
                        .any(|c| eq_ignore_case(&c.app, &app_filter))
                {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "This Windows provider has no guarded group-dismiss control. Dismiss the returned cards individually.",
                    ));
                }

                let mut results = Vec::new();
                let mut failed = false;
                let mut delivered = 0usize;
                for group in &groups {
                    let runtime = group.dismiss.runtime_id().unwrap_or_default();
                    let live_root = self
                        .uia
                        .from_handle(window.handle)
                        .map_err(|e| e.into_agy_error("not_sent"))?;
                    let live = read_notification_center(&self.uia, &live_root);
                    let still_valid = live.complete
                        && live.groups.iter().any(|it| {
                            it.app == group.app
                                && it.dismiss.runtime_id().ok().as_deref() == Some(runtime.as_str())
                        });
                    if !still_valid {
                        results.push(json!({
                            "app": group.app,
                            "delivery": "not_sent",
                            "verification": "failed"
                        }));
                        failed = true;
                        break;
                    }
                    require_input_privilege(window.pid)?;
                    let d_ref = self.add_ref(&window, &group.dismiss)?;
                    let _ = self.act(&json!({ "action": "click", "ref": d_ref }), hooks)?;
                    results.push(json!({
                        "app": group.app,
                        "delivery": "sent",
                        "verification": "not_requested"
                    }));
                    delivered += 1;
                }

                let delivery = if groups.is_empty() {
                    "already_satisfied"
                } else if delivered > 0 {
                    "sent"
                } else {
                    "not_sent"
                };
                let verification = if failed {
                    "failed"
                } else if groups.is_empty() {
                    "passed"
                } else {
                    "not_requested"
                };
                return Ok(json!({
                    "delivery": delivery,
                    "verification": verification,
                    "groups": results,
                    "note": "Only exact observed app-group dismiss controls were invoked. Re-list to verify; earlier group dismissals are not rolled back if a later group changes."
                }));
            }
        }

        let entry = self.resolve_ref(arg_text(args, "ref", 120)?.as_deref(), true, "not_sent")?;
        let _ = self.notification_window(Some(&entry.window.id), hooks)?;
        require_input_privilege(entry.window.pid)?;

        if operation == "dismiss_all" {
            let aid = entry.element.automation_id().unwrap_or_default();
            if aid != "ClearAllButton" || entry.control_type_id != CT_BUTTON {
                return Err(AgyError::invalid_argument(
                    "dismiss_all requires the fresh dismiss_all_ref returned by list_notifications.",
                ));
            }
            if arg_text(args, "app", 2048)?.is_some() || arg_text(args, "text", 12000)?.is_some() {
                return Err(AgyError::invalid_argument(
                    "Clear-all is unfiltered. Use the listed card refs to dismiss a filtered set individually.",
                ));
            }
            let _ = self.act(&json!({ "action": "click", "ref": entry.reference }), hooks)?;
            return Ok(json!({
                "delivery": "sent",
                "verification": "not_requested",
                "note": "Windows clear-all was invoked. Re-list the notification center to inspect the resulting state."
            }));
        }

        let Some(identity) = self.notification_identities.get(&entry.reference).cloned() else {
            return Err(AgyError::new(
                "NOTIFICATION_NOT_FOUND",
                "Use a card ref from a fresh list_notifications result, not a generic shell button.",
            ));
        };
        let root = self
            .uia
            .from_handle(entry.window.handle)
            .map_err(|e| e.into_agy_error("not_sent"))?;
        let scan_now = read_notification_center(&self.uia, &root);
        if !scan_now.recognized || !scan_now.complete {
            return Err(AgyError::new(
                "NOTIFICATION_SCAN_INCOMPLETE",
                "The notification identity could not be verified. No action was sent.",
            ));
        }
        let matching_cards: Vec<_> = scan_now
            .cards
            .into_iter()
            .filter(|c| {
                c.element.runtime_id().ok().as_deref() == Some(entry.runtime_id.as_str())
                    && c.identity() == identity
            })
            .collect();
        if matching_cards.len() != 1 {
            return Err(AgyError::new(
                "NOTIFICATION_NOT_FOUND",
                "The observed notification changed or disappeared. No action was sent.",
            ));
        }
        let selected = &matching_cards[0];
        if let Some(exp_app) = arg_text(args, "expected_app", 2000)? {
            if selected.app != exp_app {
                return Err(AgyError::new(
                    "NOTIFICATION_NOT_FOUND",
                    "Notification does not match the expected app/title. No action was sent.",
                ));
            }
        }
        if let Some(exp_title) = arg_text(args, "expected_title", 12000)? {
            if selected.title != exp_title {
                return Err(AgyError::new(
                    "NOTIFICATION_NOT_FOUND",
                    "Notification does not match the expected app/title. No action was sent.",
                ));
            }
        }

        let target_elem = if operation == "dismiss" {
            selected.dismiss.clone().ok_or_else(|| {
                AgyError::new(
                    "ACTION_UNSUPPORTED",
                    "No dismiss control is exposed for this notification.",
                )
            })?
        } else {
            let action_entry = self.resolve_ref(
                arg_text(args, "action_ref", 120)?.as_deref(),
                true,
                "not_sent",
            )?;
            let belongs = action_entry.window.id == entry.window.id
                && selected.actions.iter().any(|b| {
                    b.runtime_id().ok().as_deref() == Some(action_entry.runtime_id.as_str())
                });
            if !belongs {
                return Err(AgyError::invalid_argument(
                    "action_ref must belong to this exact notification card.",
                ));
            }
            action_entry.element
        };

        let target_ref = self.add_ref(&entry.window, &target_elem)?;
        let _ = self.act(&json!({ "action": "click", "ref": target_ref }), hooks)?;

        if operation != "dismiss" {
            return Ok(json!({
                "delivery": "sent",
                "verification": "not_requested",
                "note": "Verify the action effect in its application."
            }));
        }

        self.notification_identities.remove(&entry.reference);
        let timer = Instant::now();
        loop {
            if let Ok(after_root) = self.uia.from_handle(entry.window.handle) {
                let after = read_notification_center(&self.uia, &after_root);
                let gone = after.recognized
                    && after.complete
                    && !after.cards.iter().any(|c| {
                        c.element.runtime_id().ok().as_deref() == Some(entry.runtime_id.as_str())
                    });
                if gone {
                    return Ok(json!({
                        "delivery": "sent",
                        "verification": "passed"
                    }));
                }
            }
            if timer.elapsed() >= Duration::from_millis(1500) {
                break;
            }
            self.delay_ms(60, hooks)?;
        }

        let _ = REF_LIFETIME;
        Ok(json!({
            "delivery": "sent",
            "verification": "failed",
            "note": "Card disappearance was not verified. Inspect before retrying."
        }))
    }
}

fn validate_cursor_png(path: Option<&str>, encoded: Option<&str>) -> AgyResult<()> {
    if path.is_some() && encoded.is_some() {
        return Err(AgyError::invalid_argument(
            "Choose an image path or inline PNG, not both.",
        ));
    }
    let bytes = if let Some(p) = path {
        if !is_fully_qualified_windows_path(p) {
            return Err(AgyError::invalid_argument(
                "Custom cursor image needs an absolute PNG path.",
            ));
        }
        let meta = std::fs::metadata(p).map_err(|_| {
            AgyError::invalid_argument("Custom cursor PNG path could not be opened.")
        })?;
        if meta.len() > 2_097_152 {
            return Err(AgyError::invalid_argument(
                "Cursor PNG cannot exceed 2 MiB.",
            ));
        }
        std::fs::read(p)
            .map_err(|_| AgyError::invalid_argument("Custom cursor PNG path could not be read."))?
    } else if let Some(b64) = encoded {
        BASE64
            .decode(b64)
            .map_err(|_| AgyError::invalid_argument("Inline cursor PNG is not valid base64."))?
    } else {
        return Ok(());
    };

    let img = decode_png(&bytes).map_err(|_| {
        AgyError::invalid_argument("Custom cursor needs a PNG at most 1024 by 1024 pixels.")
    })?;
    if img.width > 1024 || img.height > 1024 {
        return Err(AgyError::invalid_argument(
            "Custom cursor needs a PNG at most 1024 by 1024 pixels.",
        ));
    }
    Ok(())
}
