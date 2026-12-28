use crate::args::{arg_flag, arg_number, arg_text, has_prop, trim_ellipsis, utf16_len};
use crate::clipboard::paste_with_saved_clipboard;
use crate::filters::{contains_ignore_case, match_ocr_targets, read_element_value, OcrTargetMatch};
use crate::native::{
    activate_window, caret_rectangle, click_at, drag_between, foreground_owns, foreground_window,
    get_owned_window, is_cloaked, is_iconic, is_owned_by_window, is_window, is_window_enabled,
    is_window_visible, key_chord, list_displays, position_pointer, process_name,
    process_started_ticks, require_input_privilege, root_ancestor, send_em_setsel, show_window,
    type_text, wheel_at, window_class_name, window_from_point, window_rect, window_text,
    window_thread_pid, with_pointer_modifiers, FloatRect, WinPoint, WinRect,
};
use crate::observe::embedded_surface_kind;
use crate::read::parse_ocr_cache_from_value;
use crate::state::{CaptureEntry, DesktopEngine, ElementEntry, MarkEntry, WindowEntry};
use crate::uia::{
    legacy_default_action_at_point, toggle_state_is_off, toggle_state_is_on, UiaElem, CT_BUTTON,
    CT_COMBOBOX, CT_HYPERLINK, CT_LIST, CT_MENU, CT_MENUITEM, CT_TREE,
};
use agy_protocol::{AgyError, AgyResult, VisionHooks};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement,
    ScrollAmount_NoAmount, ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement,
    ToggleState_Off, ToggleState_On,
};

#[derive(Debug, Clone)]
struct Expectation {
    reference: Option<String>,
    property: String,
    expected: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct UiPulse {
    foreground: isize,
    title: String,
    focused_id: String,
    target_stamp: String,
}

impl UiPulse {
    // A focus change alone often precedes the real asynchronous update.
    fn has_visible_change(&self, before: &Self) -> bool {
        self.foreground != before.foreground
            || self.title != before.title
            || (self.target_stamp != "unavailable"
                && before.target_stamp != "unavailable"
                && self.target_stamp != before.target_stamp)
    }
}

fn action_verb(action: &str) -> &'static str {
    match action {
        "click" | "click_point" | "click_mark" | "click_ocr" => "đang bấm",
        "right_click" => "đang chuột phải",
        "double_click" => "đang nháy đúp",
        "triple_click" => "đang nháy ba",
        "hover" | "mouse_move" => "đang di chuột",
        "drag" | "drag_point" => "đang kéo thả",
        "set_value" | "type_text" => "đang nhập liệu",
        "paste" => "đang dán nội dung",
        "select_text" => "đang chọn văn bản",
        "clear" => "đang xóa nội dung",
        "check" | "uncheck" | "toggle" => "đang bật/tắt",
        "select" => "đang chọn",
        "expand" | "collapse" => "đang mở/đóng",
        "scroll" | "scroll_into_view" | "mouse_wheel" => "đang cuộn",
        "press_key" => "đang nhấn phím",
        "focus" | "focus_window" => "đang chuyển tiêu điểm",
        _ => "đang thao tác",
    }
}

fn format_action_caption(verb: &str, target: Option<&str>) -> String {
    match target {
        Some(t) if !t.trim().is_empty() => format!("{verb} · {}", trim_ellipsis(t.trim(), 48)),
        _ => verb.to_string(),
    }
}

impl DesktopEngine {
    pub fn ensure_foreground(
        &mut self,
        window: &WindowEntry,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        if !foreground_owns(window.handle) {
            let blocker = self.describe_window_blocker(window, None, "not_sent", hooks);
            return Err(AgyError::with_details(
                "WINDOW_NOT_FOREGROUND",
                "Use focus_window explicitly before physical input or capture.",
                blocker,
            ));
        }
        Ok(())
    }

    pub fn activate_hwnd(&self, hwnd: isize, hooks: &dyn VisionHooks) -> bool {
        activate_window(
            hwnd,
            |h| {
                if let Ok(el) = self.uia.from_handle(h) {
                    let _ = el.set_focus();
                }
            },
            |ms| {
                let _ = self.delay_ms(ms, hooks);
            },
        )
    }

    pub fn describe_window_blocker(
        &mut self,
        target_window: &WindowEntry,
        covering_hwnd: Option<isize>,
        delivery: &str,
        hooks: &dyn VisionHooks,
    ) -> Value {
        let window_disabled = !is_window_enabled(target_window.handle);
        let modal_hwnd = self.find_active_modal_or_owned_popup(target_window, hooks);
        let fg = foreground_window();

        let modal_summary = if modal_hwnd != 0 {
            self.summarize_popup_window(modal_hwnd, Some(target_window), true, hooks)
        } else {
            None
        };
        let covering_summary = match covering_hwnd {
            Some(cov) if cov != 0 && cov != modal_hwnd => {
                let inc = is_owned_by_window(cov, target_window.handle);
                self.summarize_popup_window(cov, Some(target_window), inc, hooks)
            }
            _ => None,
        };
        let fg_summary = if fg != 0
            && fg != target_window.handle
            && fg != modal_hwnd
            && fg != covering_hwnd.unwrap_or(0)
        {
            self.summarize_popup_window(fg, Some(target_window), false, hooks)
        } else {
            None
        };

        let mut map = Map::new();
        map.insert("delivery".to_string(), json!(delivery));
        map.insert("target_window_id".to_string(), json!(target_window.id));
        map.insert("target_window_disabled".to_string(), json!(window_disabled));
        if let Some(m) = modal_summary {
            map.insert("modal_dialog".to_string(), m);
        }
        if let Some(c) = covering_summary {
            map.insert("covering_window".to_string(), c);
        }
        if let Some(f) = fg_summary {
            map.insert("foreground_window".to_string(), f);
        }
        Value::Object(map)
    }

    pub fn detect_spawned_surface(
        &mut self,
        target_window: &WindowEntry,
        previous_foreground: isize,
        hooks: &dyn VisionHooks,
    ) -> Option<Value> {
        let fg = foreground_window();
        if fg == 0
            || fg == target_window.handle
            || fg == previous_foreground
            || self.owns_overlay_hwnd(fg, hooks)
        {
            return None;
        }
        if !is_window_visible(fg) || is_cloaked(fg) {
            return None;
        }
        let (_, pid) = window_thread_pid(fg);
        if !is_owned_by_window(fg, target_window.handle) && pid != target_window.pid {
            return None;
        }
        self.summarize_popup_window(fg, Some(target_window), true, hooks)
    }

    pub fn describe_control_blocker(
        &mut self,
        window: &WindowEntry,
        raw_hit: Option<&UiaElem>,
        point: WinPoint,
    ) -> Value {
        let mut covering_control: Option<Value> = None;
        let mut blocking_surface: Option<Value> = None;

        if let Some(hit) = raw_hit {
            let pid = hit.process_id().unwrap_or(0);
            let is_pw = hit.is_password().unwrap_or(false);
            if pid == window.pid && !is_pw {
                if let (Ok(role), Ok(r)) = (hit.role(), self.add_ref(window, hit)) {
                    let nm = hit.name().unwrap_or_default();
                    let aid = hit.automation_id().unwrap_or_default();
                    let mut cc = Map::new();
                    cc.insert("ref".to_string(), json!(r));
                    cc.insert("role".to_string(), json!(role));
                    cc.insert("name".to_string(), json!(trim_ellipsis(&nm, 120)));
                    if !aid.is_empty() {
                        cc.insert("automation_id".to_string(), json!(aid));
                    }
                    covering_control = Some(Value::Object(cc));
                }
            }

            let mut anc = Some(hit.clone());
            for _ in 0..24 {
                let Some(a) = anc else { break };
                if let Some(kind) = embedded_surface_kind(&a) {
                    if let Ok(rr) = self.add_ref(window, &a) {
                        let nm = a.name().unwrap_or_default();
                        blocking_surface = Some(json!({
                            "kind": kind,
                            "name": trim_ellipsis(&nm, 120),
                            "root_ref": rr
                        }));
                        break;
                    }
                }
                if a.native_window_handle().unwrap_or(0) == window.handle {
                    break;
                }
                anc = self.uia.parent(&a);
            }
        }

        let mut map = Map::new();
        map.insert("delivery".to_string(), json!("not_sent"));
        map.insert("x".to_string(), json!(point.x));
        map.insert("y".to_string(), json!(point.y));
        map.insert("window_id".to_string(), json!(window.id));
        if let Some(cc) = covering_control {
            map.insert("covering_control".to_string(), cc);
        }
        if let Some(bs) = blocking_surface {
            map.insert("blocking_surface".to_string(), bs);
        }
        Value::Object(map)
    }

    pub fn check_point(
        &mut self,
        window: &WindowEntry,
        point: WinPoint,
        foreground: bool,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        if foreground {
            self.ensure_foreground(window, hooks)?;
        }
        let hit = root_ancestor(window_from_point(point));
        if hit != window.handle && !self.owns_overlay_hwnd(hit, hooks) {
            let (_, pid) = window_thread_pid(hit);
            let cls = window_class_name(hit);
            let modal_hwnd = self.find_active_modal_or_owned_popup(window, hooks);
            let cov_summary = self.summarize_popup_window(
                hit,
                Some(window),
                hit == modal_hwnd || pid == window.pid,
                hooks,
            );
            let modal_summary = if modal_hwnd != 0 && modal_hwnd != hit {
                self.summarize_popup_window(modal_hwnd, Some(window), true, hooks)
            } else {
                None
            };
            let mut details = Map::new();
            details.insert("x".to_string(), json!(point.x));
            details.insert("y".to_string(), json!(point.y));
            details.insert("covering_app".to_string(), json!(process_name(pid)));
            details.insert("covering_class".to_string(), json!(cls));
            if let Some(cs) = cov_summary {
                details.insert("covering_window".to_string(), cs);
            }
            if let Some(ms) = modal_summary {
                details.insert("modal_dialog".to_string(), ms);
            }
            details.insert("delivery".to_string(), json!("not_sent"));
            return Err(AgyError::with_details(
                "POINT_OBSCURED",
                "The input point is covered by a different window.",
                Value::Object(details),
            ));
        }
        Ok(())
    }

    pub fn element_point(
        &mut self,
        entry: &ElementEntry,
        foreground: bool,
        mint_blocker_refs: bool,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<WinPoint> {
        if foreground {
            self.ensure_foreground(&entry.window, hooks)?;
        }
        let bounds = entry
            .element
            .bounding_rect()
            .map_err(|e| e.into_agy_error("not_sent"))?;
        if bounds.is_empty() {
            return Err(AgyError::new(
                "NOT_ACTIONABLE",
                "Control has no visible bounding rectangle.",
            ));
        }
        let point = WinPoint::new(
            (bounds.x + bounds.width / 2.0) as i32,
            (bounds.y + bounds.height / 2.0) as i32,
        );
        self.check_point(&entry.window, point, foreground, hooks)?;

        let raw_hit = self.uia.from_point(point.x, point.y).ok();
        let mut hit = raw_hit.clone();
        let mut matches = false;
        for _ in 0..64 {
            let Some(h) = hit else { break };
            if h.runtime_id().ok().as_deref() == Some(entry.runtime_id.as_str()) {
                matches = true;
                break;
            }
            hit = self.uia.parent(&h);
        }
        if !matches {
            if mint_blocker_refs {
                let details = self.describe_control_blocker(&entry.window, raw_hit.as_ref(), point);
                return Err(AgyError::with_details(
                    "POINT_OBSCURED",
                    "Another accessibility control covers the ref's input point. Observe again or interact with covering_control / blocking_surface.",
                    details,
                ));
            }
            return Err(AgyError::new(
                "POINT_OBSCURED",
                "Another accessibility control covers the ref's input point. Observe again or interact with covering_control / blocking_surface.",
            ));
        }
        Ok(point)
    }

    fn select_cursor_agent(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<()> {
        let selected = arg_text(args, "agent", 80)?;
        let Some(agent) = selected else {
            if self.cursor_require_agent {
                return Err(AgyError::new(
                    "AGENT_REQUIRED",
                    "This cursor session requires an explicit agent profile on desktop actions.",
                ));
            }
            return Ok(());
        };
        if !self.cursor_profiles.contains_key(&agent) {
            return Err(AgyError::new(
                "AGENT_NOT_FOUND",
                "Configure this agent's cursor profile first.",
            ));
        }
        self.cursor_agent = agent.clone();
        let _ = hooks.presentation_request(&json!({
            "operation": "select_agent",
            "agent": agent
        }));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn request_desktop_highlight(
        &self,
        rect: FloatRect,
        pulse: bool,
        pressable: bool,
        caption: &str,
        wait_glide: bool,
        cue: &str,
        hooks: &dyn VisionHooks,
    ) -> bool {
        if rect.is_empty() {
            return false;
        }
        let box_rect = rect.to_win_rect_trunc();
        let cx = box_rect.left + box_rect.width() / 2;
        let cy = box_rect.top + box_rect.height() / 2;
        hooks
            .presentation_request(&json!({
                "operation": "glide",
                "x": cx,
                "y": cy,
                "bounds": box_rect.to_json(),
                "pulse": pulse,
                "pressable": pressable,
                "label": caption,
                "wait_glide": wait_glide,
                "cue": cue
            }))
            .ok()
            .and_then(|v| v.get("waited").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    pub fn act(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let Some(action) = arg_text(args, "action", 60)? else {
            return Err(AgyError::invalid_argument("action is required."));
        };
        self.select_cursor_agent(args, hooks)?;
        let timeout = arg_number(args, "timeout_ms", 1800, 0, 5000)? as u64;
        let expectation = match args.get("expect") {
            Some(exp_val) => Some(validate_expectation(exp_val)?),
            None => None,
        };

        let background = arg_flag(args, "background", false)?;
        let window_scoped_key = matches!(action.as_str(), "type_text" | "press_key" | "paste")
            && !has_prop(args, "ref");

        let (mut target, window) = if action == "focus_window"
            || matches!(
                action.as_str(),
                "click_point"
                    | "mouse_move"
                    | "mouse_wheel"
                    | "drag_point"
                    | "click_mark"
                    | "click_ocr"
            )
            || window_scoped_key
        {
            let w = self.get_window(arg_text(args, "window_id", 120)?.as_deref())?;
            (None, w)
        } else {
            let t = self.resolve_ref(arg_text(args, "ref", 120)?.as_deref(), true, "not_sent")?;
            if let Some(req_win) = arg_text(args, "window_id", 120)? {
                if req_win != t.window.id {
                    return Err(AgyError::invalid_argument("Ref belongs to another window."));
                }
            }
            let w = t.window.clone();
            (Some(t), w)
        };

        let destination_window = if matches!(action.as_str(), "drag" | "drag_point") {
            Some(self.drag_destination_window(args, &window)?)
        } else {
            None
        };

        if let Some(ref exp) = expectation {
            if let Some(ref exp_ref) = exp.reference {
                let verify_target = self.resolve_ref(Some(exp_ref), true, "not_sent")?;
                let matches_src = verify_target.window.id == window.id;
                let matches_dst = destination_window
                    .as_ref()
                    .is_some_and(|dw| verify_target.window.id == dw.id);
                if !matches_src && !matches_dst {
                    return Err(AgyError::invalid_argument(
                        "Verification target must belong to the action's source or drag destination window.",
                    ));
                }
            } else if target.is_none() && exp.property != "window_title" {
                return Err(AgyError::invalid_argument("This expectation needs a ref."));
            }
            // Preflight pattern check before sending input
            let _ = self.read_expectation(exp, target.as_ref(), &window, true)?;
        }

        let text = arg_text(args, "text", 10000)?;
        let html = arg_text(args, "html", 20000)?;
        let key = arg_text(args, "key", 50)?;
        if matches!(
            action.as_str(),
            "set_value" | "type_text" | "paste" | "select_text" | "click_ocr"
        ) && text.as_deref().unwrap_or("").is_empty()
            && (action != "set_value" || text.is_none())
        {
            return Err(AgyError::invalid_argument("text is required."));
        }
        if action == "press_key" && key.is_none() {
            return Err(AgyError::invalid_argument("key is required."));
        }

        if let Some(ref t) = target {
            if t.element.is_enabled().unwrap_or(false)
                && t.element.is_offscreen().unwrap_or(false)
                && action != "scroll_into_view"
                && arg_flag(args, "auto_scroll", true)?
                && t.element.scroll_into_view().unwrap_or(false)
            {
                self.delay_ms(80, hooks)?;
                let refreshed = self.resolve_ref(Some(&t.reference), true, "not_sent")?;
                target = Some(refreshed);
            }
        }

        if let Some(ref t) = target {
            let enabled = t.element.is_enabled().unwrap_or(false);
            let offscreen = t.element.is_offscreen().unwrap_or(true);
            if !enabled || (offscreen && action != "scroll_into_view") {
                let blocked_by_modal = !enabled
                    && (!is_window_enabled(window.handle)
                        || self.find_active_modal_or_owned_popup(&window, hooks) != 0);
                if blocked_by_modal {
                    let details = self.describe_window_blocker(&window, None, "not_sent", hooks);
                    return Err(AgyError::with_details(
                        "NOT_ACTIONABLE",
                        "Control is disabled or offscreen. Observe its current state.",
                        details,
                    ));
                }
                return Err(AgyError::new(
                    "NOT_ACTIONABLE",
                    "Control is disabled or offscreen. Observe its current state.",
                ));
            }
            if t.element.is_password().unwrap_or(false) {
                return Err(AgyError::new(
                    "PASSWORD_FIELD",
                    "Password fields are excluded from this plugin.",
                ));
            }
        }

        require_input_privilege(window.pid)?;
        if let Some(ref t) = target {
            if t.element_pid != window.pid {
                require_input_privilege(t.element_pid)?;
            }
        }

        let control_active = hooks
            .control_request("control_status", &json!({ "operation": "control_status" }))
            .ok()
            .and_then(|v| {
                v.get("active")
                    .and_then(Value::as_bool)
                    .or_else(|| v.get("armed").and_then(Value::as_bool))
            })
            .unwrap_or(false);

        if !background
            && control_active
            && (target.is_some()
                || window_scoped_key
                || matches!(action.as_str(), "click_ocr" | "click_mark"))
        {
            if is_iconic(window.handle) {
                show_window(window.handle, 9);
            }
            if !foreground_owns(window.handle) {
                let _ = self.activate_hwnd(window.handle, hooks);
            }
        }

        if !background {
            if let Some(wr) = window_rect(window.handle) {
                if !wr.is_empty() {
                    let _ = hooks.presentation_request(&json!({
                        "operation": "focus_monitor",
                        "x": wr.left,
                        "y": wr.top,
                        "width": wr.width(),
                        "height": wr.height()
                    }));
                }
            }
        }

        let scroll_dir = if action == "scroll" {
            arg_text(args, "direction", 40)?
        } else {
            None
        };
        let verb = if action == "scroll" {
            match scroll_dir.as_deref() {
                Some("up") => "đang cuộn lên",
                Some("down") => "đang cuộn xuống",
                Some("left") => "đang cuộn trái",
                Some("right") => "đang cuộn phải",
                _ => "đang cuộn",
            }
        } else {
            action_verb(&action)
        };
        let caption_target: Option<String> = if action == "press_key" {
            match target
                .as_ref()
                .map(|t| t.name.trim())
                .filter(|n| !n.is_empty())
            {
                Some(nm) => Some(format!("{} · {nm}", key.as_deref().unwrap_or(""))),
                None => key.clone(),
            }
        } else {
            target.as_ref().map(|t| t.name.clone())
        };
        let action_caption = format_action_caption(verb, caption_target.as_deref());
        let action_cue = match action.as_str() {
            "scroll" => match scroll_dir.as_deref() {
                Some("up") => "scroll_up",
                Some("down") => "scroll_down",
                Some("left") => "scroll_left",
                Some("right") => "scroll_right",
                _ => "none",
            },
            "type_text" | "set_value" | "clear" | "press_key" | "paste" => "type",
            _ => "none",
        };

        if !background {
            if let Some(ref t) = target {
                if action != "scroll_into_view" {
                    let should_pulse = matches!(
                        action.as_str(),
                        "click" | "check" | "uncheck" | "toggle" | "select" | "expand" | "collapse"
                    );
                    let is_pressable =
                        matches!(t.control_type_id, CT_BUTTON | CT_HYPERLINK | CT_MENUITEM);
                    if let Ok(br) = t.element.bounding_rect() {
                        let waited = self.request_desktop_highlight(
                            br,
                            should_pulse,
                            is_pressable,
                            &action_caption,
                            true,
                            action_cue,
                            hooks,
                        );
                        if waited {
                            let _ = self.resolve_ref(Some(&t.reference), true, "not_sent")?;
                        }
                    }
                }
            } else if matches!(
                action.as_str(),
                "focus_window" | "type_text" | "press_key" | "paste"
            ) {
                let _ = hooks.presentation_request(&json!({
                    "operation": "action_caption",
                    "label": action_caption
                }));
                if matches!(action.as_str(), "type_text" | "press_key" | "paste") {
                    if let Some(fr) = self.resolve_window_input_highlight(&window) {
                        let _ = self.request_desktop_highlight(
                            FloatRect {
                                x: fr.left as f64,
                                y: fr.top as f64,
                                width: fr.width() as f64,
                                height: fr.height() as f64,
                            },
                            false,
                            false,
                            &action_caption,
                            false,
                            "type",
                            hooks,
                        );
                    }
                }
            }
        }

        let observe_after =
            arg_text(args, "observe_after", 40)?.unwrap_or_else(|| "none".to_string());
        let pre_pulse = if matches!(observe_after.as_str(), "diff" | "snapshot")
            && !has_prop(args, "settle_ms")
        {
            self.capture_ui_pulse(&window, target.as_ref())
        } else {
            UiPulse {
                foreground: foreground_window(),
                ..Default::default()
            }
        };

        let mut delivery = "sent";
        let mut clipboard_restored: Option<bool> = None;
        self.check_stop(hooks)?;

        match action.as_str() {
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
            "click" => {
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?
                    .clone();
                let has_mods = args
                    .get("modifiers")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                let non_left = matches!(
                    arg_text(args, "button", 20)?.as_deref(),
                    Some("right" | "middle")
                );
                let multi_click = arg_number(args, "count", 1, 1, 3)? > 1;

                if background {
                    if t.element.invoke().unwrap_or(false)
                        || t.element.select_item().unwrap_or(false)
                    {
                        // Executed silent UIA Invoke or SelectionItem pattern
                    } else {
                        return Err(AgyError::new(
                            "ACTION_UNSUPPORTED",
                            "Control does not expose a background-safe InvokePattern or SelectionItemPattern. Omit background=true for physical click.",
                        ));
                    }
                } else if has_mods || non_left || multi_click {
                    self.physical_element_action(args, &t, "click", hooks)?;
                } else if control_active && self.try_physical_click_on_element(args, &t, hooks)? {
                    // Executed real OS mouse click at verified visible center
                } else if t.element.invoke().unwrap_or(false) {
                    // Semantic InvokePattern
                } else {
                    self.legacy_default_action(&t, hooks)?;
                }
            }
            "clear" | "set_value" => {
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?;
                let val_str = if action == "clear" {
                    ""
                } else {
                    text.as_deref().unwrap_or("")
                };
                if let Some(vp) = t.element.value_pattern() {
                    // SAFETY: Valid `IUIAutomationValuePattern`.
                    let is_ro = unsafe { vp.CurrentIsReadOnly() }
                        .map(|b| b.as_bool())
                        .unwrap_or(false);
                    if is_ro {
                        return Err(AgyError::new("READ_ONLY", "The field is read-only."));
                    }
                    let cur_val = unsafe { vp.CurrentValue() }
                        .map(|b| b.to_string())
                        .unwrap_or_default();
                    if cur_val == val_str {
                        delivery = "already_satisfied";
                    } else {
                        let bstr = windows::core::BSTR::from(val_str);
                        // SAFETY: Valid `IUIAutomationValuePattern::SetValue`.
                        unsafe { vp.SetValue(&bstr) }
                            .map_err(|e| crate::uia::UiaError::from(e).into_agy_error("unknown"))?;
                    }
                } else if let Some(rp) = t.element.range_value_pattern() {
                    // SAFETY: Valid `IUIAutomationRangeValuePattern` on STA thread.
                    let is_ro = unsafe { rp.CurrentIsReadOnly() }
                        .map(|b| b.as_bool())
                        .unwrap_or(false);
                    if is_ro {
                        return Err(AgyError::new("READ_ONLY", "Numeric control is read-only."));
                    }
                    let Ok(num) = val_str.parse::<f64>() else {
                        return Err(AgyError::invalid_argument(
                            "Numeric value must be finite and within the control's native range.",
                        ));
                    };
                    // SAFETY: Valid `IUIAutomationRangeValuePattern` min/max/value getters.
                    let (min_v, max_v, cur_v) = unsafe {
                        (
                            rp.CurrentMinimum().unwrap_or(f64::NEG_INFINITY),
                            rp.CurrentMaximum().unwrap_or(f64::INFINITY),
                            rp.CurrentValue().unwrap_or(f64::NAN),
                        )
                    };
                    if !num.is_finite() || num < min_v || num > max_v {
                        return Err(AgyError::invalid_argument(
                            "Numeric value must be finite and within the control's native range.",
                        ));
                    }
                    if (cur_v - num).abs() < f64::EPSILON {
                        delivery = "already_satisfied";
                    } else {
                        // SAFETY: Valid `SetValue` call.
                        unsafe { rp.SetValue(num) }
                            .map_err(|e| crate::uia::UiaError::from(e).into_agy_error("unknown"))?;
                    }
                } else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                }
            }
            "check" | "uncheck" | "toggle" => {
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?;
                let Some(cur_state) = t.element.try_toggle_state() else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                };
                if action == "toggle" {
                    let _ = t
                        .element
                        .toggle()
                        .map_err(|e| e.into_agy_error("unknown"))?;
                } else {
                    let desired = if action == "check" {
                        ToggleState_On
                    } else {
                        ToggleState_Off
                    };
                    if cur_state == desired {
                        delivery = "already_satisfied";
                    } else {
                        let mut seen = HashSet::new();
                        let mut state_now = cur_state;
                        while state_now != desired && seen.len() < 3 {
                            if !seen.insert(state_now.0) {
                                break;
                            }
                            self.check_stop(hooks)?;
                            let _ = t
                                .element
                                .toggle()
                                .map_err(|e| e.into_agy_error("unknown"))?;
                            let tr = Instant::now();
                            while t.element.try_toggle_state() == Some(state_now)
                                && tr.elapsed() < Duration::from_millis(500)
                            {
                                self.delay_ms(30, hooks)?;
                            }
                            let next_s = t.element.try_toggle_state().unwrap_or(state_now);
                            if next_s == state_now {
                                break;
                            }
                            state_now = next_s;
                        }
                        let reached = if action == "check" {
                            toggle_state_is_on(state_now)
                        } else {
                            toggle_state_is_off(state_now)
                        };
                        if !reached {
                            return Err(AgyError::with_details(
                                "STATE_UNVERIFIED",
                                "Toggle was sent but the requested state was not reached. Observe before another action.",
                                json!({ "delivery": "sent", "retry": "observe_first" }),
                            ));
                        }
                    }
                }
            }
            "select" => {
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?
                    .clone();
                if let Some(option) = arg_text(args, "option", 1000)? {
                    delivery = self.select_option(&t, &option, hooks)?;
                } else if t.element.select_item().unwrap_or(false) {
                    // SelectionItemPattern::Select
                } else if t.control_type_id == CT_MENUITEM && t.element.invoke().unwrap_or(false) {
                    // MenuItem InvokePattern
                } else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "Use an item ref, or pass option with a list/combobox container ref.",
                    ));
                }
            }
            "expand" => {
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?;
                if !t
                    .element
                    .expand()
                    .map_err(|e| e.into_agy_error("unknown"))?
                {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                }
            }
            "collapse" => {
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?;
                if !t
                    .element
                    .collapse()
                    .map_err(|e| e.into_agy_error("unknown"))?
                {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                }
            }
            "scroll_into_view" => {
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?;
                if !t
                    .element
                    .scroll_into_view()
                    .map_err(|e| e.into_agy_error("unknown"))?
                {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                }
                self.delay_ms(60, hooks)?;
                if !background {
                    if let Ok(sb) = t.element.bounding_rect() {
                        if !sb.is_empty() {
                            let _ = self.request_desktop_highlight(
                                sb,
                                false,
                                false,
                                &action_caption,
                                false,
                                "none",
                                hooks,
                            );
                        }
                    }
                }
            }
            "scroll" => {
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?
                    .clone();
                let direction = arg_text(args, "direction", 40)?.unwrap_or_default();
                let amount = arg_text(args, "amount", 40)?.unwrap_or_else(|| "small".to_string());
                if !matches!(direction.as_str(), "up" | "down" | "left" | "right")
                    || !matches!(amount.as_str(), "small" | "large")
                {
                    return Err(AgyError::invalid_argument(
                        "Scroll needs a supported direction and amount.",
                    ));
                }
                let steps_count = arg_number(args, "steps", 1, 1, 30)?;
                if t.element.scroll_pattern().is_some() {
                    let inc = if amount == "large" {
                        ScrollAmount_LargeIncrement
                    } else {
                        ScrollAmount_SmallIncrement
                    };
                    let dec = if amount == "large" {
                        ScrollAmount_LargeDecrement
                    } else {
                        ScrollAmount_SmallDecrement
                    };
                    for unit in 0..steps_count {
                        let _ = self.resolve_ref(
                            Some(&t.reference),
                            true,
                            if unit > 0 { "unknown" } else { "not_sent" },
                        )?;
                        self.check_stop(hooks)?;
                        let h = match direction.as_str() {
                            "right" => inc,
                            "left" => dec,
                            _ => ScrollAmount_NoAmount,
                        };
                        let v = match direction.as_str() {
                            "down" => inc,
                            "up" => dec,
                            _ => ScrollAmount_NoAmount,
                        };
                        let _ = t
                            .element
                            .scroll(h, v)
                            .map_err(|e| e.into_agy_error("unknown"))?;
                    }
                } else if background {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "Control does not expose ScrollPattern for background=true scroll.",
                    ));
                } else {
                    let wheel_pt = self.element_point(&t, true, true, hooks)?;
                    let step_notch = (if amount == "large" { 360 } else { 120 }) * steps_count;
                    let v_delta = match direction.as_str() {
                        "up" => step_notch,
                        "down" => -step_notch,
                        _ => 0,
                    };
                    let h_delta = match direction.as_str() {
                        "right" => step_notch,
                        "left" => -step_notch,
                        _ => 0,
                    };
                    let mut check = || self.check_stop(hooks);
                    wheel_at(wheel_pt.x, wheel_pt.y, v_delta, h_delta, &mut check)?;
                }
            }
            "focus" => {
                self.ensure_foreground(&window, hooks)?;
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?;
                t.element
                    .set_focus()
                    .map_err(|e| e.into_agy_error("unknown"))?;
            }
            "paste" => {
                self.ensure_foreground(&window, hooks)?;
                if let Some(ref t) = target {
                    if !self.is_self_or_descendant_focus(t) {
                        let _ = t.element.set_focus();
                        self.delay_ms(35, hooks)?;
                    }
                    if !self.is_self_or_descendant_focus(t)
                        && t.element.is_keyboard_focusable().unwrap_or(false)
                    {
                        return Err(AgyError::new(
                            "FOCUS_MISMATCH",
                            "Could not focus this ref before paste. Use focus or click first, or pass window_id without ref for custom/canvas UI.",
                        ));
                    }
                }
                let paste_txt = text.as_deref().unwrap_or("");
                let cmd_hwnd = self.cmd_hwnd;
                let (restored, _) =
                    paste_with_saved_clipboard(paste_txt, html.as_deref(), cmd_hwnd, || {
                        self.ensure_foreground(&window, hooks)?;
                        let mut check = || self.check_stop(hooks);
                        key_chord("Ctrl+V", false, &mut check, |ms| {
                            let _ = self.delay_ms(ms, hooks);
                        })?;
                        self.delay_ms(65, hooks)
                    })?;
                clipboard_restored = Some(restored);
            }
            "select_text" => {
                self.ensure_foreground(&window, hooks)?;
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?;
                let sel_txt = text.as_deref().unwrap_or("");
                let prefix = arg_text(args, "prefix", 500)?;
                let suffix = arg_text(args, "suffix", 500)?;
                select_text_in_element(t, sel_txt, prefix.as_deref(), suffix.as_deref())?;
            }
            "type_text" | "press_key" => {
                self.ensure_foreground(&window, hooks)?;
                if let Some(ref t) = target {
                    let focused_ok = self
                        .uia
                        .focused_element()
                        .and_then(|f| f.runtime_id().ok())
                        .is_some_and(|rid| rid == t.runtime_id);
                    if !focused_ok {
                        return Err(AgyError::new(
                            "FOCUS_MISMATCH",
                            "Focus is not on this ref. Use focus and verify before typing, or pass window_id without ref for custom/canvas UI.",
                        ));
                    }
                }

                if action == "type_text" && has_prop(args, "interval_ms") {
                    let interval = arg_number(args, "interval_ms", 1, 1, 2000)? as u64;
                    let mut last_flash = Instant::now();
                    let type_str = text.as_deref().unwrap_or("");
                    for ch in type_str.chars() {
                        self.ensure_foreground(&window, hooks)?;
                        if let Some(ref t) = target {
                            let still_focused = self
                                .uia
                                .focused_element()
                                .and_then(|f| f.runtime_id().ok())
                                .is_some_and(|rid| rid == t.runtime_id);
                            if !still_focused {
                                return Err(AgyError::with_details(
                                    "FOCUS_CHANGED",
                                    "Typing was interrupted after partial delivery because focus changed. Inspect text before continuing.",
                                    json!({ "delivery": "unknown" }),
                                ));
                            }
                        }
                        let mut buf = [0u8; 4];
                        let s = ch.encode_utf8(&mut buf);
                        let mut check = || self.check_stop(hooks);
                        type_text(s, &mut check)?;
                        if last_flash.elapsed() >= Duration::from_millis(260) {
                            last_flash = Instant::now();
                            if let Some(ref t) = target {
                                if let Ok(tb) = t.element.bounding_rect() {
                                    if !tb.is_empty() {
                                        let r = tb.to_win_rect_trunc();
                                        let _ = hooks.presentation_request(&json!({
                                            "operation": "trigger_cue",
                                            "cue": "type"
                                        }));
                                        let _ = hooks.presentation_request(&json!({
                                            "operation": "flash_highlight",
                                            "bounds": r.to_json()
                                        }));
                                    }
                                }
                            }
                        }
                        self.delay_ms(interval, hooks)?;
                    }
                } else if action == "type_text" {
                    let mut check = || self.check_stop(hooks);
                    type_text(text.as_deref().unwrap_or(""), &mut check)?;
                } else {
                    let force = arg_flag(args, "force", false)?;
                    let mut check = || self.check_stop(hooks);
                    key_chord(key.as_deref().unwrap_or(""), force, &mut check, |ms| {
                        let _ = self.delay_ms(ms, hooks);
                    })?;
                }
            }
            "right_click" | "double_click" | "triple_click" | "hover" | "drag" => {
                let t = target
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("ref is required."))?
                    .clone();
                self.physical_element_action(args, &t, &action, hooks)?;
            }
            "click_point" | "mouse_move" | "mouse_wheel" | "drag_point" => {
                self.point_action(args, &window, &action, hooks)?;
            }
            "click_mark" => {
                self.click_mark(args, &window, hooks)?;
            }
            "click_ocr" => {
                self.click_ocr(args, &window, hooks)?;
            }
            _ => return Err(AgyError::invalid_argument("Unsupported action.")),
        }

        if !background
            && matches!(
                action.as_str(),
                "focus" | "type_text" | "set_value" | "press_key" | "paste" | "select_text"
            )
        {
            if let Some(cr) = caret_rectangle(window.handle) {
                let _ = hooks.presentation_request(&json!({
                    "operation": "caret",
                    "bounds": {
                        "x": cr.x as i32,
                        "y": cr.y as i32,
                        "width": cr.width as i32,
                        "height": cr.height as i32
                    }
                }));
            }
        }

        let Some(exp) = expectation else {
            let (obs, obs_err) = self.observe_after_action(
                args,
                &window,
                target.as_ref(),
                &observe_after,
                &pre_pulse,
                false,
                delivery,
                hooks,
            );
            let spawned = self.detect_spawned_surface(&window, pre_pulse.foreground, hooks);
            return Ok(build_act_response(
                delivery,
                "not_requested",
                Some("observe_first"),
                &window.id,
                background,
                clipboard_restored,
                spawned,
                obs,
                obs_err,
                None,
                None,
                None,
            ));
        };

        let timer = Instant::now();
        let mut last_actual;
        loop {
            last_actual = self.read_expectation(&exp, target.as_ref(), &window, false)?;
            if last_actual == exp.expected {
                let waited = timer.elapsed() >= Duration::from_millis(20);
                let (obs, obs_err) = self.observe_after_action(
                    args,
                    &window,
                    target.as_ref(),
                    &observe_after,
                    &pre_pulse,
                    waited,
                    delivery,
                    hooks,
                );
                let spawned = self.detect_spawned_surface(&window, pre_pulse.foreground, hooks);
                return Ok(build_act_response(
                    delivery,
                    "passed",
                    None,
                    &window.id,
                    background,
                    clipboard_restored,
                    spawned,
                    obs,
                    obs_err,
                    Some(&exp.property),
                    Some(short_actual(last_actual)),
                    None,
                ));
            }
            if timer.elapsed() >= Duration::from_millis(timeout) {
                break;
            }
            self.delay_ms(70, hooks)?;
        }

        let (failed_obs, failed_obs_err) = self.observe_after_action(
            args,
            &window,
            target.as_ref(),
            &observe_after,
            &pre_pulse,
            true,
            delivery,
            hooks,
        );
        let failed_spawned = self.detect_spawned_surface(&window, pre_pulse.foreground, hooks);
        Ok(build_act_response(
            delivery,
            "failed",
            Some("observe_first"),
            &window.id,
            background,
            clipboard_restored,
            failed_spawned,
            failed_obs,
            failed_obs_err,
            Some(&exp.property),
            Some(short_actual(last_actual)),
            Some("Postcondition was not observed before timeout. Do not repeat input without reading current state."),
        ))
    }

    fn is_self_or_descendant_focus(&self, target: &ElementEntry) -> bool {
        let mut cur = self.uia.focused_element();
        for _ in 0..32 {
            let Some(c) = cur else { break };
            if c.runtime_id().ok().as_deref() == Some(target.runtime_id.as_str()) {
                return true;
            }
            if c.native_window_handle().unwrap_or(0) == target.window.handle {
                break;
            }
            cur = self.uia.parent(&c);
        }
        false
    }

    fn resolve_window_input_highlight(&self, window: &WindowEntry) -> Option<WinRect> {
        if let Some(caret) = caret_rectangle(window.handle) {
            if caret.width >= 0.0 && caret.height > 0.0 {
                return Some(WinRect::from_xywh(
                    (caret.x as i32) - 8,
                    (caret.y as i32) - 4,
                    ((caret.width as i32) + 16).max(24),
                    ((caret.height as i32) + 8).max(22),
                ));
            }
        }
        if let Some(focused) = self.uia.focused_element() {
            if focused.process_id().ok() == Some(window.pid) {
                let b = focused.bounding_rect().unwrap_or_default();
                if !b.is_empty() && b.width > 4.0 && b.height > 4.0 {
                    if let Some(wr) = window_rect(window.handle) {
                        if (b.width as i32) < wr.width() - 16
                            || (b.height as i32) < wr.height() - 16
                        {
                            return Some(b.to_win_rect_trunc());
                        }
                    }
                }
            }
        }
        None
    }

    fn capture_ui_pulse(&self, window: &WindowEntry, target: Option<&ElementEntry>) -> UiPulse {
        let fg = foreground_window();
        let title = if is_window(window.handle) {
            window_text(window.handle)
        } else {
            String::new()
        };
        let focused_id = self
            .uia
            .focused_element()
            .and_then(|f| f.runtime_id().ok())
            .unwrap_or_default();
        let target_stamp = if let Some(t) = target {
            match (t.element.name(), t.element.is_enabled()) {
                (Ok(nm), Ok(en)) => {
                    let is_pw = t.element.is_password().unwrap_or(false);
                    let val = if !is_pw {
                        t.element
                            .try_read_value_str()
                            .map(|v| trim_ellipsis(&v, 80))
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let tog = t
                        .element
                        .try_toggle_state()
                        .map(|s| s.0.to_string())
                        .unwrap_or_default();
                    let exp = t.element.try_expanded_str().unwrap_or("");
                    format!("{nm}|{en}|{val}|{tog}|{exp}")
                }
                _ => "unavailable".to_string(),
            }
        } else {
            String::new()
        };
        UiPulse {
            foreground: fg,
            title,
            focused_id,
            target_stamp,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn wait_for_ui_settle(
        &self,
        window: &WindowEntry,
        target: Option<&ElementEntry>,
        pre_pulse: &UiPulse,
        settle_ms: u64,
        expectation_waited: bool,
        explicit_settle: bool,
        delivery: &str,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        if settle_ms == 0 {
            return Ok(());
        }
        if explicit_settle {
            return self.delay_ms(settle_ms, hooks);
        }
        if delivery == "already_satisfied" {
            return self.check_stop(hooks);
        }
        if expectation_waited {
            return self.delay_ms(settle_ms.min(25), hooks);
        }

        let sw = Instant::now();
        let mut previous = self.capture_ui_pulse(window, target);
        let mut quiet_slices = 0usize;
        while (sw.elapsed().as_millis() as u64) < settle_ms {
            let rem = settle_ms.saturating_sub(sw.elapsed().as_millis() as u64);
            let slice = rem.min(if previous.has_visible_change(pre_pulse) {
                16
            } else {
                25
            });
            if slice == 0 {
                break;
            }
            self.delay_ms(slice, hooks)?;
            let current = self.capture_ui_pulse(window, target);
            if current == previous && current.has_visible_change(pre_pulse) {
                quiet_slices += 1;
                if quiet_slices >= 2 {
                    break;
                }
            } else {
                quiet_slices = 0;
            }
            previous = current;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_after_action(
        &mut self,
        args: &Value,
        window: &WindowEntry,
        target: Option<&ElementEntry>,
        observe_after: &str,
        pre_pulse: &UiPulse,
        expectation_waited: bool,
        delivery: &str,
        hooks: &dyn VisionHooks,
    ) -> (Option<Value>, Option<String>) {
        if !matches!(observe_after, "diff" | "snapshot") {
            return (None, None);
        }
        let explicit_settle = has_prop(args, "settle_ms");
        let settle = arg_number(args, "settle_ms", 120, 0, 1500).unwrap_or(120) as u64;
        if settle > 0 {
            let _ = self.wait_for_ui_settle(
                window,
                target,
                pre_pulse,
                settle,
                expectation_waited,
                explicit_settle,
                delivery,
                hooks,
            );
        }

        let mut baseline_key: Option<String> = None;
        let mut depth = 5i32;
        let mut limit = 40i32;
        let mut interactive_only = true;
        let mut include_bounds = false;

        if observe_after == "diff" {
            let best = self
                .observations
                .iter()
                .filter(|(_, obs)| {
                    if obs.window_id != window.id
                        || !obs.complete
                        || !obs.scope.starts_with("observe|window|")
                    {
                        return false;
                    }
                    let p: Vec<&str> = obs.scope.split('|').collect();
                    p.len() == 9 && p[4].is_empty() && p[5].is_empty() && p[6] == "True"
                })
                .max_by_key(|(_, obs)| obs.created);

            if let Some((k, obs)) = best {
                let parts: Vec<&str> = obs.scope.split('|').collect();
                if let (Ok(d), Ok(l)) = (parts[2].parse::<i32>(), parts[3].parse::<i32>()) {
                    baseline_key = Some(k.clone());
                    depth = d;
                    limit = l;
                    interactive_only = parts[7] == "True";
                    include_bounds = parts[8] == "True";
                }
            }
        }

        let obs_args = match baseline_key {
            Some(since) => json!({
                "window_id": window.id,
                "depth": depth,
                "limit": limit,
                "interactive_only": interactive_only,
                "include_bounds": include_bounds,
                "since": since
            }),
            None => json!({
                "window_id": window.id,
                "depth": depth,
                "limit": limit,
                "interactive_only": interactive_only,
                "include_bounds": include_bounds
            }),
        };

        match self.observe(&obs_args, false, hooks) {
            Ok(v) => (Some(v), None),
            Err(e)
                if matches!(
                    e.code.as_str(),
                    "WINDOW_NOT_FOUND" | "WINDOW_MINIMIZED" | "WINDOW_CHANGED"
                ) =>
            {
                (None, Some(e.code))
            }
            Err(_) => (None, None),
        }
    }

    fn read_expectation(
        &mut self,
        expect: &Expectation,
        default_target: Option<&ElementEntry>,
        window: &WindowEntry,
        preflight: bool,
    ) -> AgyResult<Value> {
        if expect.property == "exists" {
            let ref_key = expect
                .reference
                .as_deref()
                .or_else(|| default_target.map(|t| t.reference.as_str()))
                .unwrap_or("");
            return match self.element_exists(ref_key) {
                Ok(b) => Ok(json!(b)),
                Err(e) if preflight => Err(e),
                Err(_) => Ok(Value::Null),
            };
        }
        if expect.property == "window_title" {
            let target_win = if let Some(ref r) = expect.reference {
                match self.resolve_ref(Some(r), false, "not_sent") {
                    Ok(e) => e.window,
                    Err(e) if preflight => return Err(e),
                    Err(_) => return Ok(Value::Null),
                }
            } else {
                window.clone()
            };
            if !is_window(target_win.handle) {
                return Ok(Value::Null);
            }
            return Ok(json!(window_text(target_win.handle)));
        }

        let ref_key = expect
            .reference
            .as_deref()
            .or_else(|| default_target.map(|t| t.reference.as_str()));
        let target = match self.resolve_ref(ref_key, false, "not_sent") {
            Ok(e) => e,
            Err(e) if preflight => return Err(e),
            Err(_) => return Ok(Value::Null),
        };

        match expect.property.as_str() {
            "focused" => {
                let is_foc = self
                    .uia
                    .focused_element()
                    .and_then(|f| f.runtime_id().ok())
                    .is_some_and(|rid| rid == target.runtime_id);
                Ok(json!(is_foc))
            }
            "name" => Ok(target
                .element
                .name()
                .map(|n| json!(n))
                .unwrap_or(Value::Null)),
            "value" => {
                if target.element.is_password().unwrap_or(false) {
                    return Ok(Value::Null);
                }
                match read_element_value(&target.element) {
                    Ok(v) => Ok(json!(v)),
                    Err(e) if preflight => Err(e),
                    Err(_) => Ok(Value::Null),
                }
            }
            "checked" => match target.element.try_checked_bool() {
                Some(b) => Ok(json!(b)),
                None if preflight => Err(AgyError::new(
                    "ACTION_UNSUPPORTED",
                    "The control does not support this semantic action.",
                )),
                None => Ok(Value::Null),
            },
            "selected" => match target.element.try_selected_bool() {
                Some(b) => Ok(json!(b)),
                None if preflight => Err(AgyError::new(
                    "ACTION_UNSUPPORTED",
                    "The control does not support this semantic action.",
                )),
                None => Ok(Value::Null),
            },
            "expanded" => match target.element.try_expanded_str() {
                Some(s) => Ok(json!(s)),
                None if preflight => Err(AgyError::new(
                    "ACTION_UNSUPPORTED",
                    "The control does not support this semantic action.",
                )),
                None => Ok(Value::Null),
            },
            _ => Ok(Value::Null),
        }
    }

    fn legacy_default_action(
        &self,
        target: &ElementEntry,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        let area = target
            .element
            .bounding_rect()
            .map_err(|e| e.into_agy_error("not_sent"))?;
        if area.is_empty() {
            return Err(AgyError::new(
                "ACTION_UNSUPPORTED",
                "Control has neither InvokePattern nor usable legacy geometry.",
            ));
        }
        let pt = WinPoint::new(
            (area.x + area.width / 2.0) as i32,
            (area.y + area.height / 2.0) as i32,
        );
        let under = self.uia.from_point(pt.x, pt.y).map_err(|_| {
            AgyError::new(
                "ACTION_UNSUPPORTED",
                "Legacy fallback could not prove the target at its visible point. Observe before choosing physical input.",
            )
        })?;
        let top_hit = root_ancestor(window_from_point(pt));
        if under.runtime_id().ok().as_deref() != Some(target.runtime_id.as_str())
            || (top_hit != target.window.handle && !self.owns_overlay_hwnd(top_hit, hooks))
        {
            return Err(AgyError::new(
                "ACTION_UNSUPPORTED",
                "Legacy fallback could not prove the target at its visible point. Observe before choosing physical input.",
            ));
        }
        let expected_name = target.element.name().unwrap_or_default();
        legacy_default_action_at_point(pt.x, pt.y, &expected_name)
    }

    fn send_click(
        &self,
        window: &WindowEntry,
        point: WinPoint,
        button: &str,
        count: i32,
        check: &mut impl FnMut() -> AgyResult<()>,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        check()?;
        hooks.presentation_request(&json!({
            "operation": "pointer",
            "x": point.x,
            "y": point.y,
            "pulse": true,
            "handoff": true
        }))?;
        // The foreground or hit target can change during handoff or between clicks.
        let mut checked = || {
            check()?;
            let hit = root_ancestor(window_from_point(point));
            if !foreground_owns(window.handle)
                || (hit != window.handle && !self.owns_overlay_hwnd(hit, hooks))
            {
                return Err(AgyError::new(
                    "NOT_ACTIONABLE",
                    "Click target lost focus or became covered. Observe again.",
                ));
            }
            Ok(())
        };
        click_at(point.x, point.y, button, count, &mut checked, |ms| {
            self.delay_ms(ms, hooks)
        })
    }

    fn try_physical_click_on_element(
        &self,
        args: &Value,
        target: &ElementEntry,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<bool> {
        let Ok(bounds) = target.element.bounding_rect() else {
            return Ok(false);
        };
        if bounds.is_empty() || bounds.width < 2.0 || bounds.height < 2.0 {
            return Ok(false);
        }
        let pt = WinPoint::new(
            (bounds.x + bounds.width / 2.0) as i32,
            (bounds.y + bounds.height / 2.0) as i32,
        );
        if !foreground_owns(target.window.handle) {
            return Ok(false);
        }
        let top_hit = root_ancestor(window_from_point(pt));
        if top_hit != target.window.handle && !self.owns_overlay_hwnd(top_hit, hooks) {
            return Ok(false);
        }
        let mut hit = self.uia.from_point(pt.x, pt.y).ok();
        let mut matches = false;
        for _ in 0..40 {
            let Some(h) = hit else { break };
            if h.runtime_id().ok().as_deref() == Some(target.runtime_id.as_str()) {
                matches = true;
                break;
            }
            hit = self.uia.parent(&h);
        }
        if !matches {
            return Ok(false);
        }
        let button = arg_text(args, "button", 20)
            .ok()
            .flatten()
            .unwrap_or_else(|| "left".to_string());
        let count = arg_number(args, "count", 1, 1, 3).unwrap_or(1);
        let mut check = || self.check_stop(hooks);
        with_pointer_modifiers(args, &mut check, |chk| {
            self.send_click(&target.window, pt, &button, count, chk, hooks)
        })
        .map(|_| true)
    }

    fn physical_element_action(
        &mut self,
        args: &Value,
        target: &ElementEntry,
        action: &str,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        let from = self.element_point(target, true, true, hooks)?;
        if action == "hover" {
            let mut check = || self.check_stop(hooks);
            return position_pointer(from.x, from.y, &mut check);
        }
        if action == "drag" {
            let destination = self.drag_destination_window(args, &target.window)?;
            let to = self.drag_destination_point(args, &destination, hooks)?;
            return self.send_drag(args, &target.window, &destination, from, to, hooks);
        }
        let button = if action == "right_click" {
            "right".to_string()
        } else {
            arg_text(args, "button", 20)?.unwrap_or_else(|| "left".to_string())
        };
        let count = match action {
            "double_click" => 2,
            "triple_click" => 3,
            _ => arg_number(args, "count", 1, 1, 3)?,
        };
        let mut check = || self.check_stop(hooks);
        with_pointer_modifiers(args, &mut check, |chk| {
            self.send_click(&target.window, from, &button, count, chk, hooks)
        })
    }

    fn drag_destination_window(
        &mut self,
        args: &Value,
        source: &WindowEntry,
    ) -> AgyResult<WindowEntry> {
        if let Some(to_ref) = arg_text(args, "to_ref", 120)? {
            Ok(self.resolve_ref(Some(&to_ref), true, "not_sent")?.window)
        } else if let Some(to_win) = arg_text(args, "to_window_id", 120)? {
            self.get_window(Some(&to_win))
        } else {
            Ok(source.clone())
        }
    }

    fn drag_destination_point(
        &mut self,
        args: &Value,
        destination: &WindowEntry,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<WinPoint> {
        require_input_privilege(destination.pid)?;
        if let Some(to_ref) = arg_text(args, "to_ref", 120)? {
            let entry = self.resolve_ref(Some(&to_ref), true, "not_sent")?;
            if !entry.element.is_enabled().unwrap_or(false)
                || entry.element.is_password().unwrap_or(false)
                || entry.element.is_offscreen().unwrap_or(true)
            {
                return Err(AgyError::new(
                    "NOT_ACTIONABLE",
                    "Drag destination must be enabled, in view and non-password.",
                ));
            }
            require_input_privilege(entry.element_pid)?;
            return self.element_point(&entry, false, true, hooks);
        }
        let cap_id = arg_text(args, "to_capture_id", 100)?.or(arg_text(args, "capture_id", 100)?);
        let to_x = arg_number(args, "to_x", -1, 0, 1599)?;
        let to_y = arg_number(args, "to_y", -1, 0, 1599)?;
        self.map_capture_point(cap_id.as_deref(), destination, to_x, to_y, false, hooks)
    }

    fn send_drag(
        &mut self,
        args: &Value,
        source: &WindowEntry,
        destination: &WindowEntry,
        from: WinPoint,
        to: WinPoint,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        let (Some(src_rect), Some(dst_rect)) =
            (window_rect(source.handle), window_rect(destination.handle))
        else {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "Drag endpoint geometry is unavailable.",
            ));
        };

        let mut cap_ids = Vec::new();
        if let Some(c1) = arg_text(args, "capture_id", 100)? {
            cap_ids.push(c1);
        }
        if let Some(c2) = arg_text(args, "to_capture_id", 100)? {
            if !cap_ids.contains(&c2) {
                cap_ids.push(c2);
            }
        }
        for id in cap_ids {
            self.consume_capture_everywhere(&id, hooks);
        }

        let duration_ms = arg_number(args, "duration_ms", 350, 80, 2000)?;
        let drop_delay_ms = arg_number(args, "drop_delay_ms", 500, 0, 2000)?;
        let src_clone = source.clone();
        let dst_clone = destination.clone();

        let mut check = || self.check_stop(hooks);
        with_pointer_modifiers(args, &mut check, |chk| {
            drag_between(
                from,
                to,
                duration_ms,
                drop_delay_ms,
                || drag_context_valid(&src_clone, &dst_clone, src_rect, dst_rect),
                chk,
                |ms| {
                    let _ = self.delay_ms(ms, hooks);
                },
                |px, py| {
                    let _ = hooks.presentation_request(&json!({
                        "operation": "pointer",
                        "x": px,
                        "y": py,
                        "pulse": true
                    }));
                },
            )
        })?;

        let _ = hooks.presentation_request(&json!({
            "operation": "flash_highlight",
            "bounds": {
                "x": to.x - 16,
                "y": to.y - 16,
                "width": 32,
                "height": 32
            }
        }));
        Ok(())
    }

    fn resolve_capture_entry(
        &mut self,
        id: &str,
        window: &WindowEntry,
        hooks: &dyn VisionHooks,
    ) -> Option<(CaptureEntry, WinRect)> {
        if let Some(cap) = self.captures.get(id).cloned() {
            let geom = self
                .window_geometry
                .get(id)
                .copied()
                .or_else(|| window_rect(window.handle))?;
            return Some((cap, geom));
        }
        // Fallback: query VisionHooks directly in case caller invoked VisionHooks::capture_window directly
        let resolved = hooks
            .control_request("resolve_capture", &json!({ "capture_id": id }))
            .ok()?;
        let cap_win_id = resolved.get("window_id").and_then(Value::as_str);
        if cap_win_id.is_some() && cap_win_id != Some(window.id.as_str()) {
            return None;
        }
        let win_rect = window_rect(window.handle)?;
        let img_w = resolved.get("width").and_then(Value::as_i64).unwrap_or(1) as i32;
        let img_h = resolved.get("height").and_then(Value::as_i64).unwrap_or(1) as i32;
        let src_rect = resolved
            .get("source_region")
            .map(|sr| {
                let x = sr.get("x").and_then(Value::as_i64).unwrap_or(0) as i32 + win_rect.left;
                let y = sr.get("y").and_then(Value::as_i64).unwrap_or(0) as i32 + win_rect.top;
                let w = sr
                    .get("width")
                    .and_then(Value::as_i64)
                    .unwrap_or(win_rect.width() as i64) as i32;
                let h = sr
                    .get("height")
                    .and_then(Value::as_i64)
                    .unwrap_or(win_rect.height() as i64) as i32;
                WinRect::from_xywh(x, y, w, h)
            })
            .unwrap_or(win_rect);
        let (marks, ocr_scan) = parse_ocr_cache_from_value(&resolved, win_rect);
        let entry = CaptureEntry {
            window: Some(window.clone()),
            rect: src_rect,
            image_width: img_w.max(1),
            image_height: img_h.max(1),
            created: Instant::now(),
            display_id: resolved
                .get("display_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            window_bounds: None,
            marks: (!marks.is_empty()).then_some(marks),
            ocr_scan: (!ocr_scan.phrases.is_empty() || !ocr_scan.text.is_empty())
                .then_some(ocr_scan),
        };
        Some((entry, win_rect))
    }

    fn consume_capture_everywhere(&mut self, id: &str, hooks: &dyn VisionHooks) {
        self.consume_capture(id);
        let _ = hooks.control_request("consume_capture", &json!({ "capture_id": id }));
    }

    fn map_capture_point(
        &mut self,
        id: Option<&str>,
        window: &WindowEntry,
        x: i32,
        y: i32,
        foreground: bool,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<WinPoint> {
        let Some(cap_id) = id else {
            return Err(AgyError::new(
                "STALE_CAPTURE",
                "Capture is missing, expired, used, or belongs to another window. Capture again.",
            ));
        };
        let Some((capture, original_geom)) = self.resolve_capture_entry(cap_id, window, hooks)
        else {
            return Err(AgyError::new(
                "STALE_CAPTURE",
                "Capture is missing, expired, used, or belongs to another window. Capture again.",
            ));
        };
        if let Some(ref cw) = capture.window {
            if cw.id != window.id {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "Capture is missing, expired, used, or belongs to another window. Capture again.",
                ));
            }
        }
        if Instant::now().duration_since(capture.created) > Duration::from_secs(10) {
            return Err(AgyError::new(
                "STALE_CAPTURE",
                "Capture is missing, expired, used, or belongs to another window. Capture again.",
            ));
        }
        if foreground {
            self.ensure_foreground(window, hooks)?;
        }
        let Some(current) = window_rect(window.handle) else {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "Window geometry is unavailable.",
            ));
        };

        if capture.window.is_some() {
            if current != original_geom {
                return Err(AgyError::new(
                    "WINDOW_CHANGED",
                    "Window moved or resized after capture. Capture again.",
                ));
            }
        } else {
            let disp_ok = capture.display_id.as_deref().and_then(|did| {
                list_displays()
                    .into_iter()
                    .find(|d| d.id == did)
                    .map(|d| d.bounds == original_geom)
            });
            if disp_ok != Some(true) {
                return Err(AgyError::new(
                    "DISPLAY_CHANGED",
                    "Display geometry changed. Capture again.",
                ));
            }
            let win_ok = capture
                .window_bounds
                .as_ref()
                .and_then(|wb| wb.get(&window.id))
                .is_some_and(|&orig| orig == current);
            if !win_ok {
                return Err(AgyError::new(
                    "WINDOW_CHANGED",
                    "Selected window was not in this display capture or its geometry changed. Capture again.",
                ));
            }
        }

        if x < 0 || y < 0 || x >= capture.image_width || y >= capture.image_height {
            return Err(AgyError::invalid_argument(
                "Point must be inside the returned image.",
            ));
        }
        let screen_x = capture.rect.left
            + (((x as f64 + 0.5) * (capture.rect.width() as f64)) / (capture.image_width as f64))
                as i32;
        let screen_y = capture.rect.top
            + (((y as f64 + 0.5) * (capture.rect.height() as f64)) / (capture.image_height as f64))
                as i32;
        let hit = root_ancestor(window_from_point(WinPoint::new(screen_x, screen_y)));
        if hit != window.handle && !self.owns_overlay_hwnd(hit, hooks) {
            let details = self.describe_window_blocker(window, Some(hit), "not_sent", hooks);
            return Err(AgyError::with_details(
                "POINT_OBSCURED",
                "The point is covered by another window. Capture the current UI again.",
                details,
            ));
        }
        Ok(WinPoint::new(screen_x, screen_y))
    }

    fn point_action(
        &mut self,
        args: &Value,
        window: &WindowEntry,
        action: &str,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        let button = arg_text(args, "button", 20)?.unwrap_or_else(|| "left".to_string());
        let count = arg_number(args, "count", 1, 1, 3)?;
        let vertical = arg_number(args, "vertical", 0, -2400, 2400)?;
        let horizontal = arg_number(args, "horizontal", 0, -2400, 2400)?;
        if !matches!(button.as_str(), "left" | "right" | "middle") {
            return Err(AgyError::invalid_argument("Invalid mouse button."));
        }

        let cap_id = arg_text(args, "capture_id", 100)?;
        let x = arg_number(args, "x", -1, 0, 1599)?;
        let y = arg_number(args, "y", -1, 0, 1599)?;

        if action == "drag_point" {
            let destination = self.drag_destination_window(args, window)?;
            let to = self.drag_destination_point(args, &destination, hooks)?;
            let from = self.map_capture_point(cap_id.as_deref(), window, x, y, true, hooks)?;
            let _ = self.request_desktop_highlight(
                FloatRect {
                    x: (from.x - 14) as f64,
                    y: (from.y - 14) as f64,
                    width: 28.0,
                    height: 28.0,
                },
                false,
                true,
                "đang kéo thả",
                true,
                "none",
                hooks,
            );
            self.check_point(window, from, true, hooks)?;
            return self.send_drag(args, window, &destination, from, to, hooks);
        }

        let point = self.map_capture_point(cap_id.as_deref(), window, x, y, true, hooks)?;
        if action != "mouse_move" {
            if let Some(ref cid) = cap_id {
                self.consume_capture_everywhere(cid, hooks);
            }
        }

        let (cue, verb) = if action == "mouse_wheel" {
            if vertical.abs() >= horizontal.abs() {
                if vertical > 0 {
                    ("scroll_up", "đang cuộn lên")
                } else {
                    ("scroll_down", "đang cuộn xuống")
                }
            } else if horizontal < 0 {
                ("scroll_left", "đang cuộn trái")
            } else {
                ("scroll_right", "đang cuộn phải")
            }
        } else {
            ("none", action_verb(action))
        };

        let _ = self.request_desktop_highlight(
            FloatRect {
                x: (point.x - 14) as f64,
                y: (point.y - 14) as f64,
                width: 28.0,
                height: 28.0,
            },
            action == "click_point",
            true,
            verb,
            true,
            cue,
            hooks,
        );
        self.check_point(window, point, true, hooks)?;

        let mut check = || self.check_stop(hooks);
        with_pointer_modifiers(args, &mut check, |chk| match action {
            "click_point" => self.send_click(window, point, &button, count, chk, hooks),
            "mouse_move" => position_pointer(point.x, point.y, chk),
            "mouse_wheel" => wheel_at(point.x, point.y, vertical, horizontal, chk),
            _ => Ok(()),
        })
    }

    fn click_mark(
        &mut self,
        args: &Value,
        window: &WindowEntry,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        let Some(capture_id) = arg_text(args, "capture_id", 100)? else {
            return Err(AgyError::invalid_argument(
                "capture_id is required for click_mark.",
            ));
        };
        let mark_num = arg_number(args, "mark", -1, 1, 200)?;

        // Query `VisionHooks::control_request("resolve_capture", { mark })` first so hybrid/SoM
        // captures in `VisionEngine` return exact `(screen_x, screen_y, screen_bounds)` instead of
        // compact public mark metadata; fall back to `self.captures` for mock `VisionHooks`.
        let vision_resolved = hooks.control_request(
            "resolve_capture",
            &json!({
                "capture_id": capture_id,
                "window_id": window.id,
                "hwnd": window.handle,
                "mark": mark_num,
                "consume": false
            }),
        )?;

        let (mark, original) = if let (Some(sx), Some(sy)) = (
            vision_resolved.get("screen_x").and_then(Value::as_i64),
            vision_resolved.get("screen_y").and_then(Value::as_i64),
        ) {
            let sb = vision_resolved
                .get("screen_bounds")
                .and_then(parse_ltrb_or_xywh)
                .unwrap_or_else(|| WinRect::from_xywh(sx as i32 - 4, sy as i32 - 4, 8, 8));
            let orig = vision_resolved
                .get("window_bounds")
                .and_then(parse_ltrb_or_xywh)
                .or_else(|| self.window_geometry.get(&capture_id).copied())
                .or_else(|| window_rect(window.handle))
                .ok_or_else(|| {
                    AgyError::new("WINDOW_CHANGED", "Window geometry is unavailable.")
                })?;
            let entry = MarkEntry {
                mark: vision_resolved
                    .get("mark")
                    .and_then(Value::as_i64)
                    .unwrap_or(mark_num as i64) as i32,
                screen_x: sx as i32,
                screen_y: sy as i32,
                screen_bounds: sb,
                reference: vision_resolved
                    .get("ref")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                role: vision_resolved
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                name: vision_resolved
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            };
            (entry, orig)
        } else {
            let Some((capture, orig)) = self.resolve_capture_entry(&capture_id, window, hooks)
            else {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "Capture is missing, expired, used, or belongs to another window. Capture again.",
                ));
            };
            if capture.window.as_ref().is_some_and(|cw| cw.id != window.id)
                || Instant::now().duration_since(capture.created) > Duration::from_secs(10)
            {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "Capture is missing, expired, used, or belongs to another window. Capture again.",
                ));
            }
            let Some(marks) = capture.marks.as_ref().filter(|m| !m.is_empty()) else {
                return Err(AgyError::invalid_argument(
                    "Capture has no Set-of-Marks annotations. Call desktop_capture with annotate=true or desktop_read with operation=ocr.",
                ));
            };
            let Some(found) = marks.iter().find(|m| m.mark == mark_num).cloned() else {
                return Err(AgyError::invalid_argument(format!(
                    "Mark {mark_num} does not exist in this capture."
                )));
            };
            (found, orig)
        };

        self.ensure_foreground(window, hooks)?;
        let Some(current) = window_rect(window.handle) else {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "Window geometry is unavailable.",
            ));
        };
        if current != original {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "Window moved or resized after capture. Capture again.",
            ));
        }

        let button = arg_text(args, "button", 20)?.unwrap_or_else(|| "left".to_string());
        let count = arg_number(args, "count", 1, 1, 3)?;
        if !matches!(button.as_str(), "left" | "right" | "middle") {
            return Err(AgyError::invalid_argument("Invalid mouse button."));
        }
        let point = WinPoint::new(mark.screen_x, mark.screen_y);
        self.check_point(window, point, true, hooks)?;

        let label_target = if mark.name.trim().is_empty() {
            format!("#{}", mark.mark)
        } else {
            mark.name.clone()
        };
        let caption = format_action_caption("đang bấm", Some(&label_target));
        let waited = self.request_desktop_highlight(
            FloatRect {
                x: mark.screen_bounds.left as f64,
                y: mark.screen_bounds.top as f64,
                width: mark.screen_bounds.width() as f64,
                height: mark.screen_bounds.height() as f64,
            },
            true,
            true,
            &caption,
            true,
            "click",
            hooks,
        );
        if waited {
            if window_rect(window.handle) != Some(original) {
                return Err(AgyError::new(
                    "WINDOW_CHANGED",
                    "Window moved or resized before click_mark completed. Capture again.",
                ));
            }
            self.check_point(window, point, true, hooks)?;
        }

        self.consume_capture_everywhere(&capture_id, hooks);
        let mut check = || self.check_stop(hooks);
        with_pointer_modifiers(args, &mut check, |chk| {
            self.send_click(window, point, &button, count, chk, hooks)
        })
    }

    fn click_ocr(
        &mut self,
        args: &Value,
        window: &WindowEntry,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<()> {
        let Some(query) = arg_text(args, "text", 10000)? else {
            return Err(AgyError::invalid_argument(
                "click_ocr requires non-empty text.",
            ));
        };
        if query.trim().is_empty() {
            return Err(AgyError::invalid_argument(
                "click_ocr requires non-empty text.",
            ));
        }
        let exact = arg_flag(args, "exact", true)?;
        let has_index = has_prop(args, "index");
        let requested_index = arg_number(args, "index", 0, 0, 199)? as usize;
        let button = arg_text(args, "button", 20)?.unwrap_or_else(|| "left".to_string());
        let count = arg_number(args, "count", 1, 1, 3)?;
        if !matches!(button.as_str(), "left" | "right" | "middle") {
            return Err(AgyError::invalid_argument("Invalid mouse button."));
        }

        self.ensure_foreground(window, hooks)?;
        let Some(before_rect) = window_rect(window.handle) else {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "Window geometry is unavailable.",
            ));
        };

        let capture_id = arg_text(args, "capture_id", 100)?;
        let (matches, top_segments, scan_lang, baseline_rect, transient_cap_id) =
            if let Some(ref cid) = capture_id {
                let local_cached = self.resolve_capture_entry(cid, window, hooks);
                if let Some((ref cached, orig_rect)) = local_cached {
                    if cached.window.as_ref().map(|w| &w.id) != Some(&window.id)
                        || Instant::now().duration_since(cached.created) > Duration::from_secs(10)
                    {
                        return Err(AgyError::new(
                            "STALE_CAPTURE",
                            "OCR capture_id is missing, expired, consumed, or has no OCR scan.",
                        ));
                    }
                    if before_rect != orig_rect {
                        return Err(AgyError::new(
                            "WINDOW_CHANGED",
                            "Window moved or resized after OCR read. Read OCR again.",
                        ));
                    }
                }

                if let Some((cached, orig_rect)) =
                    local_cached.and_then(|(c, r)| c.ocr_scan.map(|s| (s, r)))
                {
                    let m = match_ocr_targets(&cached.phrases, &query, exact);
                    let segs: Vec<Value> = cached
                        .phrases
                        .iter()
                        .take(10)
                        .map(|p| {
                            json!({
                                "text": trim_ellipsis(&p.text, 120),
                                "bounds": {
                                    "x": p.screen_bounds.left - orig_rect.left,
                                    "y": p.screen_bounds.top - orig_rect.top,
                                    "width": p.screen_bounds.width(),
                                    "height": p.screen_bounds.height()
                                }
                            })
                        })
                        .collect();
                    (m, segs, cached.language, orig_rect, None)
                } else {
                    // Hybrid `capture { annotate: true, include_ocr: true }` keeps `ocr_scan`
                    // inside `VisionEngine.captures`; resolve directly via `VisionHooks` Mode 2.
                    let resolved = hooks.control_request(
                        "resolve_capture",
                        &json!({
                            "capture_id": cid,
                            "window_id": window.id,
                            "hwnd": window.handle,
                            "query": query,
                            "exact": exact,
                            "consume": false
                        }),
                    )?;
                    let Some(m_arr) = resolved.get("matches").and_then(Value::as_array) else {
                        return Err(AgyError::new(
                            "STALE_CAPTURE",
                            "OCR capture_id is missing, expired, consumed, or has no OCR scan.",
                        ));
                    };
                    let orig_rect = resolved
                        .get("window_bounds")
                        .and_then(parse_ltrb_or_xywh)
                        .unwrap_or(before_rect);
                    if before_rect != orig_rect {
                        return Err(AgyError::new(
                            "WINDOW_CHANGED",
                            "Window moved or resized after OCR read. Read OCR again.",
                        ));
                    }
                    let parsed_matches: Vec<OcrTargetMatch> = m_arr
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, item)| {
                            let sx = item.get("screen_x").and_then(Value::as_i64)? as i32;
                            let sy = item.get("screen_y").and_then(Value::as_i64)? as i32;
                            let sb = item
                                .get("screen_bounds")
                                .and_then(parse_ltrb_or_xywh)
                                .unwrap_or_else(|| WinRect::from_xywh(sx - 4, sy - 4, 8, 8));
                            Some(OcrTargetMatch {
                                index: item
                                    .get("index")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(idx as u64)
                                    as usize,
                                text: item
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                screen_bounds: sb,
                                screen_x: sx,
                                screen_y: sy,
                            })
                        })
                        .collect();
                    let segs = resolved
                        .get("candidates")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let lang = resolved
                        .get("language")
                        .and_then(Value::as_str)
                        .unwrap_or("en-US")
                        .to_string();
                    (parsed_matches, segs, lang, orig_rect, None)
                }
            } else {
                let mut ocr_req = Map::new();
                ocr_req.insert(
                    "mode".to_string(),
                    json!(arg_text(args, "mode", 40)?.unwrap_or_else(|| "auto".to_string())),
                );
                if let Some(lang) = arg_text(args, "language", 40)? {
                    ocr_req.insert("language".to_string(), json!(lang));
                }
                if let Some(reg) = args.get("region") {
                    ocr_req.insert("region".to_string(), reg.clone());
                }
                let budget = arg_number(args, "timeout_ms", 3500, 200, 5000)?;
                ocr_req.insert("budget_ms".to_string(), json!(budget));
                let (resp, win_r) =
                    self.invoke_ocr_window_with_root(window, None, &Value::Object(ocr_req), hooks)?;
                let (_, parsed_scan) = parse_ocr_cache_from_value(&resp, win_r);
                let tcid = resp
                    .get("capture_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let m = match_ocr_targets(&parsed_scan.phrases, &query, exact);
                let segs: Vec<Value> = parsed_scan
                    .phrases
                    .iter()
                    .take(10)
                    .map(|p| {
                        json!({
                            "text": trim_ellipsis(&p.text, 120),
                            "bounds": {
                                "x": p.screen_bounds.left - win_r.left,
                                "y": p.screen_bounds.top - win_r.top,
                                "width": p.screen_bounds.width(),
                                "height": p.screen_bounds.height()
                            }
                        })
                    })
                    .collect();
                (m, segs, parsed_scan.language, win_r, tcid)
            };

        if matches.is_empty() {
            return Err(AgyError::with_details(
                "OCR_TARGET_NOT_FOUND",
                format!(
                    "No OCR text matched '{}' in this window.",
                    trim_ellipsis(&query, 80)
                ),
                json!({
                    "delivery": "not_sent",
                    "query": trim_ellipsis(&query, 120),
                    "exact": exact,
                    "language": scan_lang,
                    "candidates": top_segments
                }),
            ));
        }

        let chosen = if has_index {
            if requested_index >= matches.len() {
                return Err(AgyError::with_details(
                    "INVALID_ARGUMENT",
                    format!(
                        "OCR match index {requested_index} is out of range (0..{}).",
                        matches.len() - 1
                    ),
                    json!({ "delivery": "not_sent", "match_count": matches.len() }),
                ));
            }
            matches[requested_index].clone()
        } else if matches.len() > 1 {
            let cands: Vec<Value> = matches
                .iter()
                .take(8)
                .map(|m| {
                    json!({
                        "index": m.index,
                        "text": trim_ellipsis(&m.text, 120),
                        "bounds": {
                            "x": m.screen_bounds.left - baseline_rect.left,
                            "y": m.screen_bounds.top - baseline_rect.top,
                            "width": m.screen_bounds.width(),
                            "height": m.screen_bounds.height()
                        }
                    })
                })
                .collect();
            return Err(AgyError::with_details(
                "AMBIGUOUS_OCR_TARGET",
                format!(
                    "Multiple OCR text regions ({}) matched '{}'. Pass index (0..{}) or a more specific text/region.",
                    matches.len(),
                    trim_ellipsis(&query, 80),
                    matches.len() - 1
                ),
                json!({
                    "delivery": "not_sent",
                    "match_count": matches.len(),
                    "candidates": cands
                }),
            ));
        } else {
            matches[0].clone()
        };

        let point = WinPoint::new(chosen.screen_x, chosen.screen_y);
        self.check_point(window, point, true, hooks)?;

        let caption = format_action_caption("đang bấm", Some(&chosen.text));
        let waited = self.request_desktop_highlight(
            FloatRect {
                x: chosen.screen_bounds.left as f64,
                y: chosen.screen_bounds.top as f64,
                width: chosen.screen_bounds.width() as f64,
                height: chosen.screen_bounds.height() as f64,
            },
            true,
            true,
            &caption,
            true,
            "click",
            hooks,
        );
        if waited {
            if window_rect(window.handle) != Some(baseline_rect) {
                return Err(AgyError::new(
                    "WINDOW_CHANGED",
                    "Window moved or resized before click_ocr completed.",
                ));
            }
            self.check_point(window, point, true, hooks)?;
        }

        if let Some(ref cid) = capture_id {
            self.consume_capture_everywhere(cid, hooks);
        }
        if let Some(ref tcid) = transient_cap_id {
            self.consume_capture_everywhere(tcid, hooks);
        }

        let mut check = || self.check_stop(hooks);
        with_pointer_modifiers(args, &mut check, |chk| {
            self.send_click(window, point, &button, count, chk, hooks)
        })
    }

    fn select_option(
        &mut self,
        target: &ElementEntry,
        option: &str,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<&'static str> {
        let ct = target.control_type_id;
        if !matches!(ct, CT_COMBOBOX | CT_LIST | CT_MENU | CT_TREE) {
            return Err(AgyError::invalid_argument(
                "option requires an observed list, combobox, menu or tree container.",
            ));
        }
        if let Some(sel_items) = target.element.try_selection_items() {
            if sel_items
                .iter()
                .any(|it| it.name().ok().as_deref() == Some(option))
            {
                return Ok("already_satisfied");
            }
        }
        if ct == CT_COMBOBOX && target.element.try_read_value_str().as_deref() == Some(option) {
            return Ok("already_satisfied");
        }

        let find_candidates = |ctx: &crate::uia::UiaContext, el: &UiaElem| -> Vec<UiaElem> {
            el.find_descendants_by_name(ctx, option)
                .unwrap_or_default()
                .into_iter()
                .filter(|item| {
                    item.is_enabled().unwrap_or(false)
                        && (item.selection_item_pattern().is_some()
                            || (item.control_type_id().ok() == Some(CT_MENUITEM)
                                && item.invoke_pattern().is_some()))
                })
                .collect()
        };

        let mut candidates = find_candidates(&self.uia, &target.element);
        let mut expanded = false;
        if candidates.is_empty()
            && target.element.try_expand_state() == Some(ExpandCollapseState_Collapsed)
        {
            self.check_stop(hooks)?;
            let _ = target
                .element
                .expand()
                .map_err(|e| e.into_agy_error("unknown"))?;
            expanded = true;
            for _ in 0..12 {
                candidates = find_candidates(&self.uia, &target.element);
                if !candidates.is_empty() {
                    break;
                }
                self.delay_ms(40, hooks)?;
            }
        }

        if candidates.len() != 1 {
            let code = if candidates.is_empty() {
                "OPTION_NOT_FOUND"
            } else {
                "AMBIGUOUS_TARGET"
            };
            return Err(AgyError::with_details(
                code,
                "Selection needs one exact accessible option in this container. Observe the expanded control.",
                json!({
                    "matches": candidates.len(),
                    "delivery": if expanded { "sent" } else { "not_sent" }
                }),
            ));
        }

        let chosen = &candidates[0];
        if let Ok(cpid) = chosen.process_id() {
            require_input_privilege(cpid)?;
        }
        let chosen_ref = self.add_ref(&target.window, chosen)?;
        let mut guarded = self.resolve_ref(Some(&chosen_ref), true, "not_sent")?;
        self.check_stop(hooks)?;

        if let Ok(cr) = guarded.element.bounding_rect() {
            if !cr.is_empty() {
                let caption = format_action_caption("đang chọn", Some(option));
                let waited =
                    self.request_desktop_highlight(cr, true, true, &caption, true, "click", hooks);
                if waited {
                    guarded = self.resolve_ref(Some(&guarded.reference), true, "not_sent")?;
                }
            }
        }

        if guarded.element.select_item().unwrap_or(false)
            || (!guarded.element.is_offscreen().unwrap_or(true)
                && guarded.element.invoke().unwrap_or(false))
        {
            Ok("sent")
        } else {
            Err(AgyError::new(
                "ACTION_UNSUPPORTED",
                "The selected option no longer exposes a selection action.",
            ))
        }
    }
}

fn select_text_in_element(
    target: &ElementEntry,
    text: &str,
    prefix: Option<&str>,
    suffix: Option<&str>,
) -> AgyResult<()> {
    let pre = prefix.unwrap_or("");
    let suf = suffix.unwrap_or("");
    let full_query = format!("{pre}{text}{suf}");
    let pre_u16 = utf16_len(pre) as i32;
    let suf_u16 = utf16_len(suf) as i32;

    if let Some(res) = target
        .element
        .select_text_via_pattern(&full_query, pre_u16, suf_u16)
    {
        return res;
    }

    let hwnd = target.element.native_window_handle().unwrap_or(0);
    if hwnd != 0 {
        if let Some(val) = target.element.try_read_value_str() {
            let byte_idx_opt = val.find(&full_query).or_else(|| {
                if contains_ignore_case(&val, &full_query) {
                    let val_low: String = val.chars().flat_map(char::to_lowercase).collect();
                    let q_low: String = full_query.chars().flat_map(char::to_lowercase).collect();
                    val_low.find(&q_low).and_then(|_| {
                        // Safe char-by-char scan on `val` for case-insensitive offset
                        find_ignore_case_byte_offset(&val, &full_query)
                    })
                } else {
                    None
                }
            });

            let Some(byte_idx) = byte_idx_opt else {
                return Err(AgyError::with_details(
                    "TARGET_NOT_FOUND",
                    "Requested text span was not found in this edit control.",
                    json!({ "delivery": "not_sent" }),
                ));
            };
            let start_u16 = utf16_len(&val[..byte_idx]) + (pre_u16 as usize);
            let end_u16 = start_u16 + utf16_len(text);
            let _ = target.element.set_focus();
            send_em_setsel(hwnd, start_u16, end_u16);
            return Ok(());
        }
    }

    Err(AgyError::with_details(
        "ACTION_UNSUPPORTED",
        "Control does not expose UIA TextPattern or Win32 edit selection.",
        json!({ "delivery": "not_sent" }),
    ))
}

fn find_ignore_case_byte_offset(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let needle_low: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    for (byte_idx, _) in haystack.char_indices() {
        let mut h_iter = haystack[byte_idx..].chars().flat_map(char::to_lowercase);
        let mut matched = true;
        for &nc in &needle_low {
            if h_iter.next() != Some(nc) {
                matched = false;
                break;
            }
        }
        if matched {
            return Some(byte_idx);
        }
    }
    None
}

fn drag_context_valid(
    source: &WindowEntry,
    destination: &WindowEntry,
    source_rect: WinRect,
    destination_rect: WinRect,
) -> bool {
    if !is_window(source.handle) || !is_window(destination.handle) {
        return false;
    }
    if window_rect(source.handle) != Some(source_rect)
        || window_rect(destination.handle) != Some(destination_rect)
    {
        return false;
    }
    let (_, s_pid) = window_thread_pid(source.handle);
    let (_, d_pid) = window_thread_pid(destination.handle);
    if s_pid != source.pid || d_pid != destination.pid {
        return false;
    }
    if process_started_ticks(source.pid).ok() != Some(source.started)
        || process_started_ticks(destination.pid).ok() != Some(destination.started)
    {
        return false;
    }
    let mut fg = foreground_window();
    for _ in 0..20 {
        if fg == 0 {
            break;
        }
        if fg == source.handle || fg == destination.handle {
            return true;
        }
        fg = get_owned_window(fg);
    }
    foreground_owns(source.handle) || foreground_owns(destination.handle)
}

fn validate_expectation(expect: &Value) -> AgyResult<Expectation> {
    let Some(property) = arg_text(expect, "property", 60)? else {
        return Err(AgyError::invalid_argument(
            "Expectation property is required.",
        ));
    };
    if !matches!(
        property.as_str(),
        "value"
            | "name"
            | "checked"
            | "selected"
            | "expanded"
            | "exists"
            | "focused"
            | "window_title"
    ) {
        return Err(AgyError::invalid_argument(
            "Unsupported expectation property.",
        ));
    }
    let Some(eq_val) = expect.get("equals") else {
        return Err(AgyError::invalid_argument(
            "Expectation equals is required.",
        ));
    };
    let is_boolean = matches!(
        property.as_str(),
        "checked" | "selected" | "exists" | "focused"
    );
    let expected = if is_boolean {
        let Some(b) = eq_val.as_bool() else {
            return Err(AgyError::invalid_argument(
                "Expectation equals has the wrong type or length.",
            ));
        };
        json!(b)
    } else {
        let Some(s) = eq_val.as_str() else {
            return Err(AgyError::invalid_argument(
                "Expectation equals has the wrong type or length.",
            ));
        };
        if utf16_len(s) > 10000 {
            return Err(AgyError::invalid_argument(
                "Expectation equals has the wrong type or length.",
            ));
        }
        json!(s)
    };

    Ok(Expectation {
        reference: arg_text(expect, "ref", 120)?,
        property,
        expected,
    })
}

fn short_actual(actual: Value) -> Value {
    match actual {
        Value::String(s) => Value::String(trim_ellipsis(&s, 180)),
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_act_response(
    delivery: &str,
    verification: &str,
    retry: Option<&str>,
    window_id: &str,
    background: bool,
    clipboard_restored: Option<bool>,
    spawned_window: Option<Value>,
    observation: Option<Value>,
    observation_error: Option<String>,
    property: Option<&str>,
    actual: Option<Value>,
    reason: Option<&str>,
) -> Value {
    let mut map = Map::new();
    map.insert("delivery".to_string(), json!(delivery));
    map.insert("verification".to_string(), json!(verification));
    if let Some(p) = property {
        map.insert("property".to_string(), json!(p));
    }
    if let Some(act) = actual {
        if !act.is_null() {
            map.insert("actual".to_string(), act);
        }
    }
    if let Some(rsn) = reason {
        map.insert("reason".to_string(), json!(rsn));
    }
    if let Some(r) = retry {
        map.insert("retry".to_string(), json!(r));
    }
    map.insert("window_id".to_string(), json!(window_id));
    if background {
        map.insert("background".to_string(), json!(true));
    }
    if let Some(cr) = clipboard_restored {
        map.insert("clipboard_restored".to_string(), json!(cr));
    }
    if let Some(sw) = spawned_window {
        map.insert("spawned_window".to_string(), sw);
    }
    if let Some(obs) = observation {
        map.insert("observation".to_string(), obs);
    }
    if let Some(oe) = observation_error {
        map.insert("observation_error".to_string(), json!(oe));
    }
    Value::Object(map)
}

fn parse_ltrb_or_xywh(val: &Value) -> Option<WinRect> {
    if let (Some(l), Some(t), Some(r), Some(b)) = (
        val.get("left").and_then(Value::as_i64),
        val.get("top").and_then(Value::as_i64),
        val.get("right").and_then(Value::as_i64),
        val.get("bottom").and_then(Value::as_i64),
    ) {
        return Some(WinRect::new(l as i32, t as i32, r as i32, b as i32));
    }
    if let (Some(x), Some(y), Some(w), Some(h)) = (
        val.get("x").and_then(Value::as_i64),
        val.get("y").and_then(Value::as_i64),
        val.get("width").and_then(Value::as_i64),
        val.get("height").and_then(Value::as_i64),
    ) {
        return Some(WinRect::from_xywh(x as i32, y as i32, w as i32, h as i32));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::UiPulse;

    #[test]
    fn settle_needs_more_than_focus_or_temporarily_missing_uia() {
        let before = UiPulse {
            foreground: 1,
            title: "Fixture".into(),
            target_stamp: "unchecked".into(),
            ..Default::default()
        };
        let mut after = before.clone();
        assert!(!after.has_visible_change(&before));
        after.focused_id = "button".into();
        assert!(!after.has_visible_change(&before));
        after.target_stamp = "unavailable".into();
        assert!(!after.has_visible_change(&before));
        assert!(!before.has_visible_change(&after));
        after.target_stamp = "checked".into();
        assert!(after.has_visible_change(&before));
        after = before.clone();
        after.title.push_str(" saved");
        assert!(after.has_visible_change(&before));
        after = before.clone();
        after.foreground = 2;
        assert!(after.has_visible_change(&before));
    }
}
