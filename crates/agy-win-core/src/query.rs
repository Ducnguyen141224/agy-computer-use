use crate::args::{arg_flag, arg_number, arg_text, has_prop, trim_ellipsis, utf16_len};
use crate::events::{
    build_closed_window_sources, start_process_watch, start_surface_watch, start_uia_event_watch,
    SurfaceSampleItem,
};
use crate::filters::{filter_state, match_ocr_targets, read_element_value};
use crate::native::{
    foreground_owns, is_window, process_started_ticks, root_ancestor, window_rect,
};
use crate::read::parse_ocr_cache_from_value;
use crate::state::{DesktopEngine, ElementEntry, WATCH_LIFETIME};
use crate::validation::normalize_batch_entry;
use agy_protocol::{AgyError, AgyResult, VisionHooks};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const QUERY_PROPERTIES: &[&str] = &[
    "exists",
    "visible",
    "actionable",
    "value",
    "name",
    "role",
    "automation_id",
    "class_name",
    "process_id",
    "help_text",
    "enabled",
    "offscreen",
    "focused",
    "checked",
    "selected",
    "selected_items",
    "expanded",
    "readonly",
    "text",
    "selected_text",
    "bounds",
    "actions",
    "scroll_vertical",
    "scroll_horizontal",
];

impl DesktopEngine {
    pub fn query(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let operation = arg_text(args, "operation", 40)?.unwrap_or_else(|| "get".to_string());

        match operation.as_str() {
            "focused" => {
                let window = self.get_window(arg_text(args, "window_id", 120)?.as_deref())?;
                let Some(element) = self.uia.focused_element() else {
                    return Err(AgyError::new(
                        "FOCUS_MISMATCH",
                        "No current UIA focus was available.",
                    ));
                };
                let mut parent = Some(element.clone());
                let mut native_root = 0isize;
                for _ in 0..20 {
                    let Some(p) = parent else { break };
                    let nh = p.native_window_handle().unwrap_or(0);
                    if nh != 0 {
                        native_root = root_ancestor(nh);
                        break;
                    }
                    parent = self.uia.parent(&p);
                }
                if native_root != window.handle {
                    return Err(AgyError::new(
                        "FOCUS_MISMATCH",
                        "Focus belongs to another window of this app.",
                    ));
                }
                let r = self.add_ref(&window, &element)?;
                let item = self.read_item_live(r, &element, "", false, &window, false)?;
                return Ok(json!({ "item": item }));
            }
            "surface_wait" => return self.wait_surface(args, hooks),
            "text_wait" => return self.wait_text(args, hooks),
            "ocr_wait" => return self.wait_ocr_text(args, hooks),
            "time_wait" => {
                let timeout = arg_number(args, "timeout_ms", 1000, 0, 30000)? as u64;
                let clock = Instant::now();
                self.delay_ms(timeout, hooks)?;
                return Ok(json!({
                    "verification": "passed",
                    "elapsed_ms": clock.elapsed().as_millis() as i64
                }));
            }
            "notification_wait" => return self.wait_notification(args, hooks),
            "watch" => return self.create_watch(args, hooks),
            "wait_event" => return self.wait_event(args, hooks),
            "window_wait" => return self.wait_window(args, hooks),
            "get" | "is" | "wait" => {}
            _ => return Err(AgyError::invalid_argument("Unknown query operation.")),
        }

        let property = arg_text(args, "property", 60)?.unwrap_or_else(|| "exists".to_string());
        let limit = arg_number(args, "limit", 1000, 1, 12000)? as usize;
        let Some(reference) = arg_text(args, "ref", 120)? else {
            return Err(AgyError::invalid_argument("This query needs a ref."));
        };
        if !QUERY_PROPERTIES.contains(&property.as_str()) {
            return Err(AgyError::invalid_argument("Unknown control property."));
        }
        if operation != "get" && !has_prop(args, "equals") && property != "exists" {
            return Err(AgyError::invalid_argument(
                "is/wait require equals for this property.",
            ));
        }

        let timeout = if operation == "wait" {
            arg_number(args, "timeout_ms", 3000, 0, 30000)? as u64
        } else {
            0
        };
        let action_hint = arg_text(args, "action", 40)?;
        let timer = Instant::now();

        let (value, matches) = loop {
            let val = self.read_property(&reference, &property, action_hint.as_deref(), hooks)?;
            let matched = matches_predicate(&val, args)?;
            if operation == "get" || matched || timer.elapsed() >= Duration::from_millis(timeout) {
                break (val, matched);
            }
            self.delay_ms(60, hooks)?;
        };

        let (final_val, complete) = match &value {
            Value::String(s) => {
                if utf16_len(s) > limit {
                    (Value::String(trim_ellipsis(s, limit)), false)
                } else {
                    (value, true)
                }
            }
            _ => (value, true),
        };

        let mut map = Map::new();
        map.insert("property".to_string(), json!(property));
        map.insert("value".to_string(), final_val);
        map.insert("complete".to_string(), json!(complete));
        if operation != "get" {
            map.insert("matches".to_string(), json!(matches));
            map.insert(
                "verification".to_string(),
                json!(if matches { "passed" } else { "failed" }),
            );
        }
        map.insert(
            "elapsed_ms".to_string(),
            json!(timer.elapsed().as_millis() as i64),
        );
        Ok(Value::Object(map))
    }

    pub fn element_exists(&self, reference: &str) -> AgyResult<bool> {
        let Some(entry) = self.references.get(reference) else {
            return Err(AgyError::new(
                "STALE_REF",
                "An unknown or expired ref cannot prove that a control is absent. Observe again.",
            ));
        };
        if entry.expires < Instant::now() {
            return Err(AgyError::new(
                "STALE_REF",
                "An unknown or expired ref cannot prove that a control is absent. Observe again.",
            ));
        }
        if !is_window(entry.window.handle) {
            return Ok(false);
        }
        if self.get_window(Some(&entry.window.id)).is_err() {
            return Ok(false);
        }
        let Ok(rid) = entry.element.runtime_id() else {
            return Ok(false);
        };
        let Ok(pid) = entry.element.process_id() else {
            return Ok(false);
        };
        let Ok(started) = process_started_ticks(entry.element_pid) else {
            return Ok(false);
        };
        Ok(rid == entry.runtime_id && pid == entry.element_pid && started == entry.element_started)
    }

    fn read_property(
        &mut self,
        reference: &str,
        property: &str,
        action: Option<&str>,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<Value> {
        if property == "exists" {
            return Ok(json!(self.element_exists(reference)?));
        }
        let entry = self.resolve_ref(Some(reference), false, "not_sent")?;
        let is_pw = entry.element.is_password().unwrap_or(false);
        if is_pw && matches!(property, "value" | "text" | "selected_text") {
            return Err(AgyError::new(
                "PASSWORD_FIELD",
                "Password content is excluded from queries.",
            ));
        }

        match property {
            "visible" => {
                let off = entry.element.is_offscreen().unwrap_or(true);
                let rect = entry.element.bounding_rect().unwrap_or_default();
                Ok(json!(!off && !rect.is_empty()))
            }
            "actionable" => {
                let act = self.is_actionable(&entry, action.unwrap_or("click"), hooks);
                Ok(json!(act))
            }
            "value" => Ok(json!(read_element_value(&entry.element)?)),
            "name" => Ok(json!(entry
                .element
                .name()
                .map_err(|e| e.into_agy_error("not_sent"))?)),
            "role" => Ok(json!(entry
                .element
                .role()
                .map_err(|e| e.into_agy_error("not_sent"))?)),
            "automation_id" => Ok(json!(entry
                .element
                .automation_id()
                .map_err(|e| e.into_agy_error("not_sent"))?)),
            "class_name" => Ok(json!(entry
                .element
                .class_name()
                .map_err(|e| e.into_agy_error("not_sent"))?)),
            "process_id" => Ok(json!(entry
                .element
                .process_id()
                .map_err(|e| e.into_agy_error("not_sent"))?)),
            "help_text" => Ok(json!(entry
                .element
                .help_text()
                .map_err(|e| e.into_agy_error("not_sent"))?)),
            "enabled" => Ok(json!(entry
                .element
                .is_enabled()
                .map_err(|e| e.into_agy_error("not_sent"))?)),
            "offscreen" => Ok(json!(entry
                .element
                .is_offscreen()
                .map_err(|e| e.into_agy_error("not_sent"))?)),
            "focused" => {
                let is_foc = self
                    .uia
                    .focused_element()
                    .and_then(|f| f.runtime_id().ok())
                    .is_some_and(|rid| rid == entry.runtime_id);
                Ok(json!(is_foc))
            }
            "checked" => {
                let Some(chk) = entry.element.try_checked_bool() else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                };
                Ok(json!(chk))
            }
            "selected" => {
                let Some(sel) = entry.element.try_selected_bool() else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                };
                Ok(json!(sel))
            }
            "selected_items" => {
                let Some(items) = entry.element.try_selection_items() else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                };
                let ctx_name = entry.element.name().unwrap_or_default();
                let mut out = Vec::new();
                for item in items.into_iter().take(30) {
                    if let Ok(r) = self.add_ref(&entry.window, &item) {
                        if let Ok(ui) =
                            self.read_item_live(r, &item, &ctx_name, false, &entry.window, false)
                        {
                            out.push(ui);
                        }
                    }
                }
                Ok(serde_json::to_value(out).unwrap_or_else(|_| json!([])))
            }
            "expanded" => {
                let Some(exp) = entry.element.try_expanded_str() else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                };
                Ok(json!(exp))
            }
            "readonly" => {
                let Some(ro) = entry.element.try_value_is_readonly() else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "Control exposes no readable editability pattern.",
                    ));
                };
                Ok(json!(ro))
            }
            "text" => {
                let txt = if let Some(doc) = entry.element.try_document_text(12001) {
                    doc
                } else if let Some(val) = entry.element.try_read_value_str() {
                    val
                } else {
                    entry.element.name().unwrap_or_default()
                };
                Ok(json!(txt))
            }
            "selected_text" => Ok(json!(entry.element.try_selected_text()?)),
            "bounds" => {
                let rect = entry
                    .element
                    .bounding_rect()
                    .map_err(|e| e.into_agy_error("not_sent"))?;
                let win = window_rect(entry.window.handle).unwrap_or_default();
                Ok(json!({
                    "x": (rect.x as i32) - win.left,
                    "y": (rect.y as i32) - win.top,
                    "width": rect.width as i32,
                    "height": rect.height as i32
                }))
            }
            "actions" => Ok(json!(entry.element.supported_pattern_names())),
            "scroll_vertical" => {
                let Some((v_pct, _, _)) = entry.element.scroll_metrics() else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                };
                Ok(json!(v_pct))
            }
            "scroll_horizontal" => {
                let Some((_, _, h_pct)) = entry.element.scroll_metrics() else {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "The control does not support this semantic action.",
                    ));
                };
                Ok(json!(h_pct))
            }
            _ => Ok(Value::Null),
        }
    }

    fn is_actionable(
        &mut self,
        entry: &ElementEntry,
        action: &str,
        hooks: &dyn VisionHooks,
    ) -> bool {
        let el = &entry.element;
        let rect = el.bounding_rect().unwrap_or_default();
        if !el.is_enabled().unwrap_or(false)
            || el.is_offscreen().unwrap_or(true)
            || el.is_password().unwrap_or(false)
            || rect.is_empty()
        {
            return false;
        }
        if matches!(action, "set_value" | "clear") {
            let Some(ro) = el.try_value_is_readonly() else {
                return false;
            };
            return !ro && (action != "clear" || el.value_pattern().is_some());
        }
        if action == "type_text" {
            let focused_ok = self
                .uia
                .focused_element()
                .and_then(|f| f.runtime_id().ok())
                .is_some_and(|rid| rid == entry.runtime_id);
            return foreground_owns(entry.window.handle)
                && focused_ok
                && el.native_bool_prop(30009) == Some(true)
                && filter_state(el, "readonly") == Some(false);
        }
        if el.invoke_pattern().is_some() {
            return true;
        }
        let Some(primary) = el.native_string_prop(30100) else {
            return false;
        };
        if primary.trim().is_empty() {
            return false;
        }
        let Ok(pt) = self.element_point(entry, false, false, hooks) else {
            return false;
        };
        self.uia
            .from_point(pt.x, pt.y)
            .ok()
            .and_then(|hit| hit.runtime_id().ok())
            .is_some_and(|rid| rid == entry.runtime_id)
    }

    fn wait_window(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let Some(query) = arg_text(args, "query", 200)? else {
            return Err(AgyError::invalid_argument(
                "window_wait needs a title/app query.",
            ));
        };
        let present = arg_flag(args, "present", true)?;
        let timeout = arg_number(args, "timeout_ms", 3000, 0, 30000)? as u64;
        let timer = Instant::now();

        loop {
            let result = self.list_windows(&json!({ "query": query, "limit": 60 }), hooks)?;
            let count = result.get("total").and_then(Value::as_u64).unwrap_or(0);
            if (count > 0) == present {
                return Ok(json!({
                    "verification": "passed",
                    "windows": result.get("windows").cloned().unwrap_or_else(|| json!([])),
                    "elapsed_ms": timer.elapsed().as_millis() as i64
                }));
            }
            if timer.elapsed() >= Duration::from_millis(timeout) {
                return Ok(json!({
                    "verification": "failed",
                    "windows": result.get("windows").cloned().unwrap_or_else(|| json!([])),
                    "elapsed_ms": timer.elapsed().as_millis() as i64,
                    "reason": "Window condition was not observed before timeout."
                }));
            }
            self.delay_ms(80, hooks)?;
        }
    }

    fn wait_surface(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let Some(kind) = arg_text(args, "surface", 40)? else {
            return Err(AgyError::invalid_argument(
                "surface_wait needs a surface kind.",
            ));
        };
        let owner = match arg_text(args, "window_id", 120)? {
            Some(id) => Some(self.get_window(Some(&id))?),
            None => None,
        };
        let timeout = arg_number(args, "timeout_ms", 3000, 0, 30000)? as u64;
        let present = arg_flag(args, "present", true)?;
        let timer = Instant::now();

        loop {
            let surf_req = match owner {
                Some(ref o) => json!({ "window_id": o.id }),
                None => json!({}),
            };
            let surfaces_res = self.list_surfaces(&surf_req, hooks)?;
            let complete = surfaces_res
                .get("complete")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let matches: Vec<Value> = surfaces_res
                .get("surfaces")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|item| {
                            let k_match = item.get("kind").and_then(Value::as_str) == Some(&kind)
                                || item.get("surface").and_then(Value::as_str) == Some(&kind);
                            let owner_match = owner.as_ref().is_none_or(|o| {
                                item.get("window")
                                    .and_then(|w| w.get("pid"))
                                    .and_then(Value::as_u64)
                                    == Some(o.pid as u64)
                            });
                            k_match && owner_match
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            if (!matches.is_empty() == present) && (present || complete) {
                return Ok(json!({
                    "verification": "passed",
                    "surfaces": matches,
                    "elapsed_ms": timer.elapsed().as_millis() as i64
                }));
            }
            if timer.elapsed() >= Duration::from_millis(timeout) {
                return Ok(json!({
                    "verification": "failed",
                    "surfaces": matches,
                    "elapsed_ms": timer.elapsed().as_millis() as i64,
                    "reason": "Surface condition was not observed before timeout."
                }));
            }
            self.delay_ms(60, hooks)?;
        }
    }

    fn wait_text(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let source = arg_text(args, "source", 40)?.unwrap_or_else(|| "uia".to_string());
        if source == "ocr" {
            return self.wait_ocr_text(args, hooks);
        }

        let timeout = arg_number(args, "timeout_ms", 3000, 0, 30000)? as u64;
        let clock = Instant::now();
        let requested = if has_prop(args, "count") {
            Some(arg_number(args, "count", 0, 0, 80)? as usize)
        } else {
            None
        };
        let present = arg_flag(args, "present", true)?;
        let window_id = arg_text(args, "window_id", 120)?;
        let root_ref = arg_text(args, "root_ref", 120)?;
        let text = arg_text(args, "text", 500)?;
        let exact = arg_flag(args, "exact", false)?;
        let depth = arg_number(args, "depth", 12, 1, 50)?;
        let user_budget = arg_number(args, "budget_ms", 1000, 200, 5000)?;

        loop {
            let elapsed = clock.elapsed().as_millis() as i32;
            let remaining = (timeout as i32 - elapsed).max(200);
            let mut find_req = Map::new();
            if let Some(ref wid) = window_id {
                find_req.insert("window_id".to_string(), json!(wid));
            }
            if let Some(ref rr) = root_ref {
                find_req.insert("root_ref".to_string(), json!(rr));
            }
            if let Some(ref t) = text {
                find_req.insert("text".to_string(), json!(t));
            }
            find_req.insert("text_any".to_string(), json!(true));
            find_req.insert("exact".to_string(), json!(exact));
            find_req.insert("interactive_only".to_string(), json!(false));
            find_req.insert("limit".to_string(), json!(80));
            find_req.insert("depth".to_string(), json!(depth));
            find_req.insert("budget_ms".to_string(), json!(user_budget.min(remaining)));

            let found = self.observe(&Value::Object(find_req), true, hooks)?;
            let items = found
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let actual = items.len();
            let complete = found
                .get("complete")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let matched = match requested {
                Some(req) => complete && actual == req,
                None if present => actual > 0,
                None => complete && actual == 0,
            };
            if matched {
                return Ok(json!({
                    "verification": "passed",
                    "source": "uia",
                    "count": actual,
                    "complete": complete,
                    "items": items,
                    "elapsed_ms": clock.elapsed().as_millis() as i64
                }));
            }

            if source == "auto" && actual == 0 && window_id.is_some() && root_ref.is_none() {
                let rem_ocr = (timeout as i32 - clock.elapsed().as_millis() as i32).max(250);
                let (ocr_matched, payload, _, _) = self.try_poll_ocr_once(
                    args,
                    rem_ocr,
                    Some(clock.elapsed().as_millis() as i64),
                    hooks,
                )?;
                if ocr_matched {
                    return Ok(payload);
                }
            }

            if clock.elapsed() >= Duration::from_millis(timeout) {
                return Ok(json!({
                    "verification": "failed",
                    "source": "uia",
                    "count": actual,
                    "complete": complete,
                    "items": items,
                    "elapsed_ms": clock.elapsed().as_millis() as i64,
                    "reason": "Text condition was not proved within the bounded UIA scope. Partial reads cannot prove absence or an exact count."
                }));
            }
            self.delay_ms(60, hooks)?;
        }
    }

    fn try_poll_ocr_once(
        &mut self,
        args: &Value,
        budget_ms: i32,
        total_elapsed_ms: Option<i64>,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<(bool, Value, usize, Option<String>)> {
        let root_entry = match arg_text(args, "root_ref", 120)? {
            Some(rr) => Some(self.resolve_ref(Some(&rr), true, "not_sent")?),
            None => None,
        };
        let req_win = arg_text(args, "window_id", 120)?;
        let win_id = req_win
            .as_deref()
            .or_else(|| root_entry.as_ref().map(|e| e.window.id.as_str()));
        let window = self.get_window(win_id)?;
        let Some(query) = arg_text(args, "text", 500)? else {
            return Err(AgyError::invalid_argument("text is required."));
        };
        let exact = arg_flag(args, "exact", false)?;
        let requested = if has_prop(args, "count") {
            Some(arg_number(args, "count", 0, 0, 80)? as usize)
        } else {
            None
        };
        let present = arg_flag(args, "present", true)?;

        let mut ocr_args = args.clone();
        if let Some(obj) = ocr_args.as_object_mut() {
            obj.insert("budget_ms".to_string(), json!(budget_ms.clamp(200, 8000)));
        }
        let (resp, win_rect) =
            self.invoke_ocr_window_with_root(&window, root_entry.as_ref(), &ocr_args, hooks)?;
        if let Some(tcid) = resp.get("capture_id").and_then(Value::as_str) {
            let _ = hooks.control_request("consume_capture", &json!({ "capture_id": tcid }));
        }
        let (_, scan) = parse_ocr_cache_from_value(&resp, win_rect);
        let matches = match_ocr_targets(&scan.phrases, &query, exact);
        let actual = matches.len();
        let matched = match requested {
            Some(req) => actual == req,
            None if present => actual > 0,
            None => actual == 0,
        };
        if !matched {
            return Ok((false, Value::Null, actual, Some(scan.language)));
        }

        let items: Vec<Value> = matches
            .iter()
            .take(20)
            .map(|m| {
                json!({
                    "index": m.index,
                    "text": m.text,
                    "bounds": {
                        "x": m.screen_bounds.left - win_rect.left,
                        "y": m.screen_bounds.top - win_rect.top,
                        "width": m.screen_bounds.width(),
                        "height": m.screen_bounds.height()
                    }
                })
            })
            .collect();

        let elapsed = total_elapsed_ms.unwrap_or_else(|| {
            resp.get("ocr_ms")
                .or_else(|| resp.get("elapsed_ms"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
        });
        Ok((
            true,
            json!({
                "verification": "passed",
                "source": "windows_ocr",
                "language": scan.language,
                "count": actual,
                "complete": true,
                "items": items,
                "elapsed_ms": elapsed
            }),
            actual,
            Some(scan.language),
        ))
    }

    fn wait_ocr_text(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let timeout = arg_number(args, "timeout_ms", 3000, 0, 30000)? as u64;
        let clock = Instant::now();
        let mut last_count;
        let mut last_lang: Option<String>;

        loop {
            let rem = (timeout as i32 - clock.elapsed().as_millis() as i32).max(250);
            let (matched, payload, cnt, lang) =
                self.try_poll_ocr_once(args, rem, Some(clock.elapsed().as_millis() as i64), hooks)?;
            if matched {
                return Ok(payload);
            }
            last_count = cnt;
            last_lang = lang;
            if clock.elapsed() >= Duration::from_millis(timeout) {
                break;
            }
            self.delay_ms(120, hooks)?;
        }

        let mut map = Map::new();
        map.insert("verification".to_string(), json!("failed"));
        map.insert("source".to_string(), json!("windows_ocr"));
        if let Some(l) = last_lang {
            map.insert("language".to_string(), json!(l));
        }
        map.insert("count".to_string(), json!(last_count));
        map.insert("complete".to_string(), json!(true));
        map.insert(
            "elapsed_ms".to_string(),
            json!(clock.elapsed().as_millis() as i64),
        );
        map.insert(
            "reason".to_string(),
            json!("OCR text condition was not observed before timeout."),
        );
        Ok(Value::Object(map))
    }

    fn wait_notification(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let timer = Instant::now();
        let timeout = arg_number(args, "timeout_ms", 3000, 0, 10000)? as u64;
        let present = arg_flag(args, "present", true)?;
        let new_only = arg_flag(args, "new_only", false)?;
        let mut baseline: Option<HashSet<String>> = None;
        let mut last_list: Option<Value> = None;
        let mut unavailable: Option<String>;

        let mut list_req = Map::new();
        if let Some(wid) = arg_text(args, "window_id", 120)? {
            list_req.insert("window_id".to_string(), json!(wid));
        }
        if let Some(app) = arg_text(args, "app", 2048)? {
            list_req.insert("app".to_string(), json!(app));
        }
        if let Some(txt) = arg_text(args, "text", 500)? {
            list_req.insert("text".to_string(), json!(txt));
        }
        list_req.insert(
            "limit".to_string(),
            json!(arg_number(args, "limit", 30, 1, 80)?),
        );
        let list_args = Value::Object(list_req);

        loop {
            match self.notifications(&list_args, "list", hooks) {
                Ok(list_val) => {
                    unavailable = None;
                    let complete = list_val
                        .get("complete")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let rows = list_val
                        .get("notifications")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();

                    let mut keyed_rows: Vec<(String, Value)> = Vec::with_capacity(rows.len());
                    for row in rows {
                        let key = if let Some(r) = row.get("ref").and_then(Value::as_str) {
                            let rid = self
                                .resolve_ref(Some(r), false, "not_sent")
                                .map(|e| e.runtime_id)
                                .unwrap_or_default();
                            let ident = self
                                .notification_identities
                                .get(r)
                                .cloned()
                                .unwrap_or_default();
                            format!("{rid}|{ident}")
                        } else {
                            let id = row.get("id").and_then(Value::as_u64).unwrap_or(0);
                            let app = row.get("app").and_then(Value::as_str).unwrap_or("");
                            let title = row.get("title").and_then(Value::as_str).unwrap_or("");
                            format!("winrt:{id}|{app}|{title}")
                        };
                        keyed_rows.push((key, row));
                    }

                    let matching: Vec<Value> = if new_only {
                        if let Some(ref base) = baseline {
                            keyed_rows
                                .into_iter()
                                .filter(|(k, _)| !base.contains(k))
                                .map(|(_, v)| v)
                                .collect()
                        } else {
                            if complete {
                                baseline = Some(keyed_rows.into_iter().map(|(k, _)| k).collect());
                            }
                            Vec::new()
                        }
                    } else {
                        keyed_rows.into_iter().map(|(_, v)| v).collect()
                    };

                    let exists = !matching.is_empty();
                    last_list = Some(list_val.clone());
                    if exists == present && (exists || complete) {
                        return Ok(json!({
                            "verification": "passed",
                            "elapsed_ms": timer.elapsed().as_millis() as i64,
                            "new_only": new_only,
                            "matching": matching,
                            "state": list_val
                        }));
                    }
                }
                Err(e)
                    if matches!(
                        e.code.as_str(),
                        "SURFACE_NOT_FOUND"
                            | "SURFACE_NOT_SUPPORTED"
                            | "WINDOW_NOT_FOUND"
                            | "WINDOW_CHANGED"
                            | "STALE_REF"
                    ) =>
                {
                    unavailable = Some(e.code);
                }
                Err(e) => return Err(e),
            }

            if timer.elapsed() >= Duration::from_millis(timeout) {
                break;
            }
            self.delay_ms(100, hooks)?;
        }

        let mut map = Map::new();
        map.insert("verification".to_string(), json!("failed"));
        map.insert(
            "elapsed_ms".to_string(),
            json!(timer.elapsed().as_millis() as i64),
        );
        if unavailable.is_none() {
            if let Some(st) = last_list {
                map.insert("state".to_string(), st);
            }
        }
        if let Some(unav) = unavailable {
            map.insert("unavailable".to_string(), json!(unav));
        }
        map.insert(
            "note".to_string(),
            json!("Matching notifications were not observed before timeout. A closed or changing center is not proof of absence."),
        );
        Ok(Value::Object(map))
    }

    fn create_watch(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        if self.watches.len() >= 8 {
            return Err(AgyError::new(
                "CACHE_LIMIT",
                "Consume an event watch before creating another.",
            ));
        }
        let Some(kind) = arg_text(args, "event", 60)? else {
            return Err(AgyError::invalid_argument("watch needs an event kind."));
        };

        if matches!(kind.as_str(), "app_launched" | "app_terminated") {
            let app = arg_text(args, "app", 2048)?;
            if let Some(ref a) = app {
                if a.contains('\\') || a.contains('/') || a.contains('\0') {
                    return Err(AgyError::invalid_argument(
                        "Process event app filter uses an executable name, not a path.",
                    ));
                }
            }
            let query = arg_text(args, "query", 200)?;
            let selected = match arg_text(args, "window_id", 120)? {
                Some(id) => Some(self.get_window(Some(&id))?),
                None => None,
            };
            if app.is_none() && selected.is_none() {
                return Err(AgyError::invalid_argument(
                    "Process watches need an executable app name or an existing window_id.",
                ));
            }
            if selected.is_some() && kind == "app_launched" {
                return Err(AgyError::invalid_argument(
                    "app_launched watches future processes; omit an existing window_id.",
                ));
            }
            let sel_pair = selected.map(|w| (w.pid, w.started));
            let (watch, mut meta) = start_process_watch(&kind, app, query, sel_pair)?;
            let seq = self.next_seq();
            let token = format!("watch-{}-{seq}", self.epoch);
            self.watches.insert(token.clone(), watch);
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("token".to_string(), json!(token));
            }
            return Ok(meta);
        }

        if matches!(kind.as_str(), "surface_appeared" | "surface_dismissed") {
            let selected = match arg_text(args, "window_id", 120)? {
                Some(id) => Some(self.get_window(Some(&id))?),
                None => None,
            };
            let filter = arg_text(args, "surface", 40)?;
            let query = arg_text(args, "query", 200)?;
            let cmd_hwnd_raw = self.cmd_hwnd.0 as isize;
            let (watch, mut meta) = start_surface_watch(&kind, move |ctx| {
                let (descs, complete) = crate::system::read_surface_descriptors_raw(
                    ctx,
                    selected.as_ref(),
                    filter.as_deref(),
                    query.as_deref(),
                    cmd_hwnd_raw,
                );
                let items = descs
                    .into_iter()
                    .map(|d| SurfaceSampleItem {
                        key: d.key,
                        kind: d.kind,
                        pid: d.pid,
                        hwnd: d.handle,
                        name: d.name,
                    })
                    .collect();
                (items, complete)
            })?;
            let seq = self.next_seq();
            let token = format!("watch-{}-{seq}", self.epoch);
            self.watches.insert(token.clone(), watch);
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("token".to_string(), json!(token));
            }
            return Ok(meta);
        }

        if !matches!(
            kind.as_str(),
            "window_opened" | "window_closed" | "structure_changed" | "focus_changed"
        ) {
            return Err(AgyError::invalid_argument("Unsupported event kind."));
        }

        let selected = match arg_text(args, "window_id", 120)? {
            Some(id) => Some(self.get_window(Some(&id))?),
            None => None,
        };
        let query = arg_text(args, "query", 200)?;
        let selected_hwnd = selected.as_ref().map(|w| w.handle);
        let closed_sources = if kind == "window_closed" {
            let all_hwnds = self.enumerate_all_windows(hooks);
            build_closed_window_sources(&self.uia, &all_hwnds, selected_hwnd, query.as_deref())
        } else {
            std::collections::HashMap::new()
        };

        let watch = start_uia_event_watch(&kind, selected_hwnd, query, closed_sources)?;
        let seq = self.next_seq();
        let token = format!("watch-{}-{seq}", self.epoch);
        self.watches.insert(token.clone(), watch);

        Ok(json!({
            "token": token,
            "event": kind,
            "expires_in_ms": 60000,
            "armed": true,
            "note": "Subscription is active before this response. Perform the action, then wait_event with this token."
        }))
    }

    fn wait_event(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let token = arg_text(args, "token", 120)?.unwrap_or_default();
        let expired = match self.watches.get(&token) {
            None => true,
            Some(w) => Instant::now().duration_since(w.created) > WATCH_LIFETIME,
        };
        if expired {
            if let Some(mut w) = self.watches.remove(&token) {
                w.stop_and_cleanup();
            }
            return Err(AgyError::new(
                "STALE_TOKEN",
                "Event watch expired or is unavailable in this session.",
            ));
        }

        let timeout = arg_number(args, "timeout_ms", 3000, 0, 10000)? as u64;
        let timer = Instant::now();
        let shared = self
            .watches
            .get(&token)
            .ok_or_else(|| {
                AgyError::new(
                    "STALE_TOKEN",
                    "Event watch expired or is unavailable in this session.",
                )
            })?
            .shared
            .clone();

        loop {
            let outcome = {
                if let Ok(mut guard) = shared.lock() {
                    if let Some(reason) = guard.failure.clone() {
                        Some(Err(reason))
                    } else {
                        guard.events.pop_front().map(Ok)
                    }
                } else {
                    None
                }
            };

            match outcome {
                Some(Err(reason)) => {
                    if let Some(mut w) = self.watches.remove(&token) {
                        w.stop_and_cleanup();
                    }
                    return Ok(json!({
                        "verification": "failed",
                        "reason": reason,
                        "elapsed_ms": timer.elapsed().as_millis() as i64
                    }));
                }
                Some(Ok(item)) => {
                    if let Some(mut w) = self.watches.remove(&token) {
                        w.stop_and_cleanup();
                    }
                    return Ok(json!({
                        "verification": "passed",
                        "observed": item,
                        "elapsed_ms": timer.elapsed().as_millis() as i64
                    }));
                }
                None => {}
            }

            if timer.elapsed() >= Duration::from_millis(timeout) {
                break;
            }
            self.delay_ms(30, hooks)?;
        }

        if let Some(mut w) = self.watches.remove(&token) {
            w.stop_and_cleanup();
        }
        Ok(json!({
            "verification": "failed",
            "reason": "No matching subscribed event was received before timeout.",
            "elapsed_ms": timer.elapsed().as_millis() as i64
        }))
    }

    pub fn batch(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let Some(commands) = args.get("commands").and_then(Value::as_array).cloned() else {
            return Err(AgyError::invalid_argument(
                "Batch needs 1-15 prevalidated commands.",
            ));
        };
        let stop_on_error = arg_flag(args, "stop_on_error", true)?;
        let timeout_ms = arg_number(args, "timeout_ms", 8000, 100, 10000)? as i64;
        let timer = Instant::now();
        let mut results: Vec<Value> = Vec::new();
        let mut index = 0usize;
        let mut batch_presentation_token: Option<String> = None;

        for cmd in &commands {
            let elapsed = timer.elapsed().as_millis() as i64;
            if elapsed >= timeout_ms {
                break;
            }
            let (method, mut params) = normalize_batch_entry(cmd)?;
            if batch_presentation_token.is_none()
                && (crate::sta::is_control_mutation(&method, &params)
                    || (method == "read"
                        && params.get("operation").and_then(Value::as_str) == Some("collect")))
            {
                if let Ok(pres) =
                    hooks.presentation_request(&json!({ "operation": "begin_desktop" }))
                {
                    batch_presentation_token = pres
                        .get("token")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
            }

            if method == "read" {
                let remaining = timeout_ms - (timer.elapsed().as_millis() as i64);
                if remaining < 200 {
                    break;
                }
                let cur_budget = params
                    .get("budget_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(5000);
                if let Some(obj) = params.as_object_mut() {
                    obj.insert("budget_ms".to_string(), json!(cur_budget.min(remaining)));
                }
            }
            if matches!(method.as_str(), "act" | "query") {
                let remaining = (timeout_ms - (timer.elapsed().as_millis() as i64)).max(0);
                let default_t = if method == "act" { 1800 } else { 3000 };
                let cur_t = params
                    .get("timeout_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(default_t);
                if let Some(obj) = params.as_object_mut() {
                    obj.insert("timeout_ms".to_string(), json!(cur_t.min(remaining)));
                }
            }

            match self.dispatch_inner(&method, &params, hooks, true) {
                Ok(data) => {
                    let failed = data.get("verification").and_then(Value::as_str) == Some("failed");
                    results.push(json!({
                        "index": index,
                        "ok": !failed,
                        "data": data
                    }));
                    index += 1;
                    if failed && stop_on_error {
                        break;
                    }
                }
                Err(err) => {
                    results.push(json!({
                        "index": index,
                        "ok": false,
                        "error": {
                            "code": err.code,
                            "message": err.message,
                            "retry": "observe_first"
                        }
                    }));
                    index += 1;
                    if stop_on_error {
                        break;
                    }
                }
            }
        }

        if let Some(tok) = batch_presentation_token {
            let _ = hooks.presentation_request(&json!({ "operation": "end", "token": tok }));
        }

        Ok(json!({
            "results": results,
            "completed": index,
            "not_started": commands.len().saturating_sub(index),
            "elapsed_ms": timer.elapsed().as_millis() as i64,
            "atomic": false
        }))
    }
}

fn matches_predicate(value: &Value, args: &Value) -> AgyResult<bool> {
    let Some(expected) = args.get("equals") else {
        return Ok(value.as_bool() == Some(true));
    };
    let predicate = arg_text(args, "predicate", 40)?.unwrap_or_else(|| "equals".to_string());
    if predicate == "contains" {
        let Some(actual_str) = value.as_str() else {
            return Ok(false);
        };
        let Some(exp_str) = expected.as_str() else {
            return Ok(false);
        };
        return Ok(actual_str.contains(exp_str));
    }
    if !matches!(predicate.as_str(), "equals" | "not_equals") {
        return Err(AgyError::invalid_argument("Unsupported predicate."));
    }

    let equal = match expected {
        Value::String(exp_s) => value.as_str() == Some(exp_s.as_str()),
        Value::Bool(exp_b) => value.as_bool() == Some(*exp_b),
        Value::Number(exp_n) => match (value.as_f64(), exp_n.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() < f64::EPSILON,
            _ => false,
        },
        _ => false,
    };
    Ok(if predicate == "not_equals" {
        !equal
    } else {
        equal
    })
}
