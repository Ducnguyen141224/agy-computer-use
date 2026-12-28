use crate::error::{AgyError, AgyResult};
use crate::tools::{ToolAnnotations, ToolDefinition};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;
use url::Url;

fn str_schema(max_length: u64) -> Value {
    let mut m = Map::new();
    m.insert("type".to_string(), json!("string"));
    m.insert("minLength".to_string(), json!(1));
    m.insert("maxLength".to_string(), json!(max_length));
    Value::Object(m)
}

fn int_schema(minimum: i64, maximum: i64) -> Value {
    let mut m = Map::new();
    m.insert("type".to_string(), json!("integer"));
    m.insert("minimum".to_string(), json!(minimum));
    m.insert("maximum".to_string(), json!(maximum));
    Value::Object(m)
}

fn obj_schema(properties: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let mut props = Map::with_capacity(properties.len());
    for (k, v) in properties {
        props.insert(k.to_string(), v);
    }
    let mut m = Map::new();
    m.insert("type".to_string(), json!("object"));
    m.insert("properties".to_string(), Value::Object(props));
    m.insert("required".to_string(), json!(required));
    m.insert("additionalProperties".to_string(), json!(false));
    Value::Object(m)
}

fn locator_schema() -> Value {
    obj_schema(
        vec![
            ("frame_id", str_schema(120)),
            ("role", str_schema(60)),
            ("name", str_schema(500)),
            ("exact", json!({ "type": "boolean" })),
            ("test_id", str_schema(300)),
            ("selector", str_schema(1000)),
            ("text", str_schema(500)),
        ],
        &[],
    )
}

pub fn build_browser_tools() -> Vec<ToolDefinition> {
    let id = || str_schema(120);
    let timeout_ms = || int_schema(100, 10000);

    let definitions = vec![
        (
            "browser_session",
            "Connect to the running Chrome by default, using its current login (auto-launching Chrome and detecting multi-account Profile Picker if Chrome is closed). Uses the zero-prompt AGY Computer Use Chrome Extension bridge (grouping agent work tabs under the \"Antigravity\" tab group without touching personal tabs) when installed, or falls back to Chrome user-approved remote debugging. End/stop closes only temporary agent-created tabs while keeping the connection pooled. Pass chrome_profile (dir or email) after user selects an account when CHROME_PROFILE_SELECTION_REQUIRED is returned. connection:isolated explicitly opts into a separate Chrome/Edge profile. handoff supports manual login/2FA.",
            obj_schema(
                vec![
                    (
                        "operation",
                        json!({ "type": "string", "enum": ["start", "info", "end", "handoff", "resume_handoff", "list_profiles", "clear_profile", "list_chrome_profiles"] }),
                    ),
                    (
                        "connection",
                        json!({ "type": "string", "enum": ["existing", "isolated"], "default": "existing" }),
                    ),
                    (
                        "browser",
                        json!({ "type": "string", "enum": ["chrome", "edge"] }),
                    ),
                    ("headless", json!({ "type": "boolean" })),
                    (
                        "profile",
                        json!({ "type": "string", "minLength": 1, "maxLength": 64, "pattern": "^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$" }),
                    ),
                    ("chrome_profile", str_schema(200)),
                    ("reason", str_schema(300)),
                ],
                &["operation"],
            ),
        ),
        (
            "browser_tabs",
            "Create/list/info/navigate/back/forward/reload/activate/close owned tabs, mark_deliverable to keep result tabs open on end, or fail-closed list_user_tabs + claim_tab (verifies exact candidate_id + expected_url + expected_title and detaches without closing on end). Every existing-tab operation needs its returned tab_id; no active-tab fallback. Popups are quarantined until adopt.",
            obj_schema(
                vec![
                    (
                        "operation",
                        json!({ "type": "string", "enum": ["new", "list", "list_user_tabs", "claim_tab", "mark_deliverable", "info", "navigate", "back", "forward", "reload", "activate", "close", "adopt", "reconcile"] }),
                    ),
                    ("tab_id", id()),
                    ("candidate_id", id()),
                    ("url", str_schema(4000)),
                    ("expected_url", str_schema(4000)),
                    ("expected_title", json!({ "type": "string", "maxLength": 500 })),
                    ("keep_open", json!({ "type": "boolean" })),
                    ("recovery_note", str_schema(1000)),
                    ("timeout_ms", timeout_ms()),
                ],
                &["operation"],
            ),
        ),
        (
            "browser_read",
            "Use live for compact main-page text, then pass after=revision with optional wait_ms for changed lines (at/remove are zero-based line splice, tail reads the end). Read DOM text/refs (format=\"items\" or compact indented format=\"tree\", optional include_iframes=true) or zero-image-token Local Windows OCR (operation=ocr for canvas/PDF/image tabs) from one managed tab. Password values excluded. Set include_text:false in snapshot for compact control-only reads.",
            obj_schema(
                vec![
                    ("tab_id", id()),
                    (
                        "operation",
                        json!({ "type": "string", "enum": ["snapshot", "text", "ocr", "live"] }),
                    ),
                    ("ref", id()),
                    ("locator", locator_schema()),
                    (
                        "format",
                        json!({ "type": "string", "enum": ["items", "tree"] }),
                    ),
                    ("include_iframes", json!({ "type": "boolean" })),
                    ("limit", int_schema(1, 100)),
                    ("max_marks", int_schema(1, 200)),
                    ("max_chars", int_schema(100, 50000)),
                    ("after", id()),
                    ("wait_ms", int_schema(0, 5000)),
                    ("tail", json!({"type":"boolean"})),
                    ("include_text", json!({ "type": "boolean" })),
                    ("language", str_schema(40)),
                    ("timeout_ms", timeout_ms()),
                ],
                &["tab_id", "operation"],
            ),
        ),
        (
            "browser_act",
            "One DOM/page/canvas action inside the specified tab (including zero-OS-clipboard virtual paste with text/html and select_text with prefix/suffix), optionally auto-observing DOM changes via observe_after. Choose a guarded ref, unique locator, capture point, Set-of-Marks mark, or click_ocr text.",
            obj_schema(
                vec![
                    ("tab_id", id()),
                    (
                        "action",
                        json!({ "type": "string", "enum": ["click", "right_click", "double_click", "hover", "fill", "clear", "type", "paste", "select_text", "press", "check", "uncheck", "select_option", "scroll", "mouse_wheel", "drag", "click_point", "mouse_move", "drag_point", "click_mark", "click_ocr"] }),
                    ),
                    ("ref", id()),
                    ("locator", locator_schema()),
                    ("to_ref", id()),
                    ("text", json!({ "type": "string", "maxLength": 10000 })),
                    ("html", json!({ "type": "string", "maxLength": 20000 })),
                    ("prefix", str_schema(500)),
                    ("suffix", str_schema(500)),
                    ("key", str_schema(60)),
                    ("option", str_schema(1000)),
                    (
                        "direction",
                        json!({ "type": "string", "enum": ["up", "down", "left", "right"] }),
                    ),
                    ("pixels", int_schema(1, 2000)),
                    ("delta_x", int_schema(-2000, 2000)),
                    ("delta_y", int_schema(-2000, 2000)),
                    (
                        "button",
                        json!({ "type": "string", "enum": ["left", "right", "middle"] }),
                    ),
                    ("count", int_schema(1, 3)),
                    (
                        "modifiers",
                        json!({ "type": "array", "maxItems": 3, "items": { "type": "string", "enum": ["Control", "Shift", "Alt"] } }),
                    ),
                    ("capture_id", id()),
                    ("x", int_schema(0, 1599)),
                    ("y", int_schema(0, 1599)),
                    ("to_x", int_schema(0, 1599)),
                    ("to_y", int_schema(0, 1599)),
                    ("mark", int_schema(1, 200)),
                    ("exact", json!({ "type": "boolean" })),
                    ("index", int_schema(0, 199)),
                    ("language", str_schema(40)),
                    (
                        "observe_after",
                        json!({ "type": "string", "enum": ["none", "diff", "snapshot"] }),
                    ),
                    ("settle_ms", int_schema(0, 1500)),
                    ("timeout_ms", timeout_ms()),
                ],
                &["tab_id", "action"],
            ),
        ),
        (
            "browser_wait",
            "Wait for a tab URL, exact DOM text/value/checked state, canvas/image ocr_text, or target visibility. A timeout is a failed verification, never success.",
            obj_schema(
                vec![
                    ("tab_id", id()),
                    (
                        "condition",
                        json!({ "type": "string", "enum": ["visible", "hidden", "text", "value", "checked", "url", "ocr_text"] }),
                    ),
                    ("ref", id()),
                    ("locator", locator_schema()),
                    (
                        "equals",
                        json!({ "type": ["string", "boolean"], "maxLength": 10000 }),
                    ),
                    ("contains", json!({ "type": "boolean" })),
                    ("exact", json!({ "type": "boolean" })),
                    ("language", str_schema(40)),
                    ("timeout_ms", timeout_ms()),
                ],
                &["tab_id", "condition"],
            ),
        ),
        (
            "browser_capture",
            "Return a bounded PNG of this tab viewport in RAM, with a 10s single-use token. Set annotate:true (optional include_ocr:true for canvas/image labels) for numbered Set-of-Marks badges usable with browser_act click_mark.",
            obj_schema(
                vec![
                    ("tab_id", id()),
                    ("annotate", json!({ "type": "boolean" })),
                    ("include_ocr", json!({ "type": "boolean" })),
                    ("language", str_schema(40)),
                    ("max_marks", int_schema(1, 60)),
                    ("timeout_ms", timeout_ms()),
                ],
                &["tab_id"],
            ),
        ),
        (
            "browser_dialog",
            "Inspect/accept/dismiss a JavaScript dialog belonging to this tab. No automatic acceptance. Page actions pause at a dialog; resolve it explicitly before continuing.",
            obj_schema(
                vec![
                    ("tab_id", id()),
                    (
                        "operation",
                        json!({ "type": "string", "enum": ["inspect", "accept", "dismiss"] }),
                    ),
                    ("prompt_text", json!({ "type": "string", "maxLength": 2000 })),
                ],
                &["tab_id", "operation"],
            ),
        ),
    ];

    definitions
        .into_iter()
        .map(|(name, description, input_schema)| ToolDefinition {
            name: name.to_string(),
            description: description.to_string(),
            input_schema,
            annotations: ToolAnnotations {
                read_only_hint: matches!(name, "browser_read" | "browser_wait"),
                destructive_hint: name == "browser_act",
                open_world_hint: true,
            },
        })
        .collect()
}

fn page_key_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:(?:Control|Ctrl|Shift|Alt|Meta)\+){0,3}(?:[a-zA-Z0-9]|Enter|Tab|Escape|Esc|ArrowUp|ArrowDown|ArrowLeft|ArrowRight|Up|Down|Left|Right|Backspace|Delete|Home|End|PageUp|PageDown|Space|Slash|Backslash|Minus|Equal|BracketLeft|BracketRight|Semicolon|Quote|Backquote|Comma|Period|[/\\\-=\[\];'`,.]|F(?:[1-9]|1[0-9]|2[0-4]))$").expect("valid browser key regex")
    })
}

/// Validates and normalizes browser target URLs
pub fn browser_url(value: &str) -> AgyResult<String> {
    if value == "about:blank" {
        return Ok("about:blank".to_string());
    }
    let parsed = Url::parse(value)
        .map_err(|_| AgyError::new("INVALID_URL", "Use an absolute HTTP(S) URL or about:blank."))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(AgyError::new(
            "INVALID_URL",
            "Only HTTP(S) URLs without embedded credentials and about:blank are supported.",
        ));
    }
    Ok(parsed.to_string())
}

pub fn validate_browser_call(name: &str, args: &Map<String, Value>) -> AgyResult<()> {
    let require = |fields: &[&str]| -> AgyResult<()> {
        for field in fields {
            if !args.contains_key(*field) {
                return Err(AgyError::invalid_argument(format!("{field} is required.")));
            }
        }
        Ok(())
    };
    let str_arg = |k: &str| args.get(k).and_then(Value::as_str);
    let bool_true = |k: &str| args.get(k).and_then(Value::as_bool) == Some(true);
    let has = |k: &str| args.contains_key(k);

    if name == "browser_session" {
        let op = str_arg("operation").unwrap_or("");
        let conn = str_arg("connection");
        if conn.is_some() && op != "start" {
            return Err(AgyError::invalid_argument(
                "connection applies only to start.",
            ));
        }
        if op == "start"
            && conn != Some("isolated")
            && (bool_true("headless") || has("profile") || str_arg("browser") == Some("edge"))
        {
            return Err(AgyError::invalid_argument(
                "Existing mode uses the running Chrome. Choose connection:isolated explicitly for headless, Edge or a named work profile.",
            ));
        }
        if has("chrome_profile") && (op != "start" || conn == Some("isolated")) {
            return Err(AgyError::invalid_argument(
                "chrome_profile applies only to start in existing Chrome mode.",
            ));
        }
        if op != "start" && (has("browser") || has("headless")) {
            return Err(AgyError::invalid_argument(
                "Browser/headless apply only to start.",
            ));
        }
        if has("profile") && !matches!(op, "start" | "clear_profile") {
            return Err(AgyError::invalid_argument(
                "profile applies only to start or clear_profile.",
            ));
        }
        if op == "clear_profile" {
            require(&["profile"])?;
        }
        if has("reason") && op != "handoff" {
            return Err(AgyError::invalid_argument(
                "reason applies only to handoff.",
            ));
        }
    }

    if name == "browser_tabs" {
        let op = str_arg("operation").unwrap_or("");
        let no_tab = matches!(op, "new" | "list" | "list_user_tabs" | "claim_tab");
        if !no_tab {
            require(&["tab_id"])?;
        }
        if no_tab && has("tab_id") {
            return Err(AgyError::invalid_argument(
                "new/list/list_user_tabs/claim_tab do not take tab_id.",
            ));
        }
        if op == "claim_tab" {
            require(&["candidate_id", "expected_url", "expected_title"])?;
        } else if has("candidate_id") || has("expected_url") || has("expected_title") {
            return Err(AgyError::invalid_argument(
                "candidate_id, expected_url and expected_title require claim_tab.",
            ));
        }
        if has("keep_open") && !matches!(op, "new" | "mark_deliverable") {
            return Err(AgyError::invalid_argument(
                "keep_open applies only to new or mark_deliverable.",
            ));
        }
        if op == "navigate" {
            require(&["url"])?;
        }
        if has("url") && !matches!(op, "new" | "navigate") {
            return Err(AgyError::invalid_argument("url requires new/navigate."));
        }
        if op == "reconcile" {
            require(&["recovery_note"])?;
            if str_arg("recovery_note").unwrap_or("").trim().is_empty() {
                return Err(AgyError::invalid_argument("A recovery note is required."));
            }
        } else if has("recovery_note") {
            return Err(AgyError::invalid_argument(
                "recovery_note requires reconcile.",
            ));
        }
    }

    if let Some(Value::Object(loc)) = args.get("locator") {
        let choices = ["role", "test_id", "selector", "text"]
            .iter()
            .filter(|k| loc.contains_key(**k))
            .count();
        let has_role = loc
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_text = loc
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if choices != 1
            || (loc.contains_key("name") && !has_role)
            || (loc.contains_key("exact") && !has_role && !has_text)
        {
            return Err(AgyError::invalid_argument(
                "locator needs exactly one role/test_id/selector/text filter; name applies to role.",
            ));
        }
    }

    if has("ref") && has("locator") {
        return Err(AgyError::invalid_argument(
            "Choose ref or locator, not both.",
        ));
    }

    if name == "browser_read" {
        let op = str_arg("operation").unwrap_or("");
        if op == "live" {
            if has("ref") || has("locator") || has("limit") {
                return Err(AgyError::invalid_argument(
                    "live reads the main document. Omit ref, locator and limit.",
                ));
            }
            if has("wait_ms") && !has("after") {
                return Err(AgyError::invalid_argument(
                    "Supply after from a previous live read before waiting.",
                ));
            }
            if let (Some(wait), Some(timeout)) = (
                args.get("wait_ms").and_then(Value::as_u64),
                args.get("timeout_ms").and_then(Value::as_u64),
            ) {
                if wait.saturating_add(100) > timeout {
                    return Err(AgyError::invalid_argument(
                        "Leave 100 ms above wait_ms in timeout_ms.",
                    ));
                }
            }
        } else if has("after") || has("wait_ms") || has("tail") {
            return Err(AgyError::invalid_argument(
                "after, wait_ms and tail require operation=live.",
            ));
        }
        if has("language") && op != "ocr" {
            return Err(AgyError::invalid_argument(
                "language on browser_read applies only to operation=ocr.",
            ));
        }
        if has("max_marks") && op != "ocr" {
            return Err(AgyError::invalid_argument(
                "max_marks on browser_read applies only to operation=ocr.",
            ));
        }
        if has("include_text") && op != "snapshot" {
            return Err(AgyError::invalid_argument(
                "include_text applies only to operation=snapshot.",
            ));
        }
        if has("format") && op != "snapshot" {
            return Err(AgyError::invalid_argument(
                "format on browser_read applies only to operation=snapshot.",
            ));
        }
        if has("include_iframes") && op != "snapshot" {
            return Err(AgyError::invalid_argument(
                "include_iframes on browser_read applies only to operation=snapshot.",
            ));
        }
        if op == "ocr" && (has("ref") || has("locator")) {
            return Err(AgyError::invalid_argument(
                "browser_read ocr reads the tab viewport; omit ref/locator.",
            ));
        }
    }

    if name == "browser_capture" {
        if bool_true("include_ocr") && !bool_true("annotate") {
            return Err(AgyError::invalid_argument(
                "include_ocr requires annotate=true.",
            ));
        }
        if has("language") && !bool_true("include_ocr") {
            return Err(AgyError::invalid_argument(
                "language on browser_capture requires include_ocr=true.",
            ));
        }
    }

    if name == "browser_act" {
        let action = str_arg("action").unwrap_or("");
        let point = matches!(action, "click_point" | "mouse_move" | "drag_point");
        let is_wheel_point = action == "mouse_wheel" && (has("capture_id") || has("x") || has("y"));
        let is_mark = action == "click_mark";
        let is_ocr = action == "click_ocr";

        if point || is_wheel_point {
            require(&["capture_id", "x", "y"])?;
            if has("ref") || has("locator") || has("mark") {
                return Err(AgyError::invalid_argument(
                    "Points use a capture token, not a DOM target.",
                ));
            }
        } else if is_mark {
            require(&["capture_id", "mark"])?;
            if has("ref") || has("locator") || has("x") || has("y") {
                return Err(AgyError::invalid_argument(
                    "click_mark uses capture_id and mark.",
                ));
            }
        } else if is_ocr {
            require(&["text"])?;
            if str_arg("text").unwrap_or("").trim().is_empty() {
                return Err(AgyError::invalid_argument(
                    "click_ocr requires non-empty text.",
                ));
            }
            if has("ref") || has("locator") || has("x") || has("y") || has("mark") {
                return Err(AgyError::invalid_argument(
                    "click_ocr uses text (optional capture_id/exact/index/language), not DOM or coordinate fields.",
                ));
            }
            if has("capture_id") && has("language") {
                return Err(AgyError::invalid_argument(
                    "language does not apply when reusing capture_id.",
                ));
            }
        } else if has("capture_id") || has("x") || has("y") || has("mark") {
            return Err(AgyError::invalid_argument(
                "Point/mark fields require a point or click_mark action.",
            ));
        }

        if !is_ocr && (has("exact") || has("index") || has("language")) {
            return Err(AgyError::invalid_argument(
                "exact, index and language on browser_act apply only to click_ocr.",
            ));
        }

        if action == "drag_point" {
            require(&["to_x", "to_y"])?;
        } else if has("to_x") || has("to_y") {
            return Err(AgyError::invalid_argument("to_x/to_y require drag_point."));
        }

        if !point
            && !is_mark
            && !is_ocr
            && !matches!(action, "scroll" | "mouse_wheel")
            && !has("ref")
            && !has("locator")
        {
            return Err(AgyError::invalid_argument(
                "A guarded ref or locator is required.",
            ));
        }

        if matches!(
            action,
            "fill" | "type" | "paste" | "select_text" | "click_ocr"
        ) {
            require(&["text"])?;
        } else if has("text") {
            return Err(AgyError::invalid_argument(
                "text requires fill, type, paste, select_text or click_ocr.",
            ));
        }

        if action == "select_text" && str_arg("text").unwrap_or("").is_empty() {
            return Err(AgyError::invalid_argument(
                "select_text requires non-empty text.",
            ));
        }
        if has("html") && action != "paste" {
            return Err(AgyError::invalid_argument(
                "html on browser_act applies only to paste.",
            ));
        }
        if (has("prefix") || has("suffix")) && action != "select_text" {
            return Err(AgyError::invalid_argument(
                "prefix and suffix on browser_act apply only to select_text.",
            ));
        }
        if action == "press" {
            require(&["key"])?;
        } else if has("key") {
            return Err(AgyError::invalid_argument("key requires press."));
        }
        if action == "select_option" {
            require(&["option"])?;
        } else if has("option") {
            return Err(AgyError::invalid_argument("option requires select_option."));
        }
        if action == "drag" {
            require(&["ref", "to_ref"])?;
        } else if has("to_ref") {
            return Err(AgyError::invalid_argument("to_ref requires drag."));
        }

        if action == "scroll" {
            require(&["direction"])?;
            if has("delta_x") || has("delta_y") {
                return Err(AgyError::invalid_argument(
                    "delta_x/delta_y require mouse_wheel.",
                ));
            }
        } else if action == "mouse_wheel" {
            let has_dir = has("direction") || has("pixels");
            let has_delta = has("delta_x") || has("delta_y");
            if !has_dir && !has_delta {
                return Err(AgyError::invalid_argument(
                    "mouse_wheel requires direction or delta_x/delta_y.",
                ));
            }
            if has_dir && has_delta {
                return Err(AgyError::invalid_argument(
                    "Choose direction/pixels or delta_x/delta_y, not both.",
                ));
            }
            if has("pixels") && !has("direction") {
                return Err(AgyError::invalid_argument("pixels requires direction."));
            }
        } else if has("direction") || has("pixels") || has("delta_x") || has("delta_y") {
            return Err(AgyError::invalid_argument(
                "Scroll fields require scroll or mouse_wheel.",
            ));
        }

        if has("button") && !matches!(action, "click" | "click_point" | "click_mark" | "click_ocr")
        {
            return Err(AgyError::invalid_argument(
                "button applies to click, click_point, click_mark or click_ocr.",
            ));
        }
        if has("count") && !matches!(action, "click" | "click_point" | "click_mark" | "click_ocr") {
            return Err(AgyError::invalid_argument(
                "count applies to click, click_point, click_mark or click_ocr.",
            ));
        }

        if let Some(Value::Array(mods)) = args.get("modifiers") {
            let unique: HashSet<&str> = mods.iter().filter_map(Value::as_str).collect();
            let allowed_action = matches!(
                action,
                "click"
                    | "right_click"
                    | "double_click"
                    | "click_point"
                    | "click_mark"
                    | "click_ocr"
            );
            if unique.len() != mods.len() || !allowed_action {
                return Err(AgyError::invalid_argument(
                    "Unique modifiers apply to click gestures.",
                ));
            }
        }

        if let Some(key) = str_arg("key") {
            if !key.is_empty() {
                if !page_key_regex().is_match(key) {
                    return Err(AgyError::invalid_argument("Unsupported page key."));
                }
                let parts: Vec<&str> = key.split('+').collect();
                let modifiers: Vec<&str> = parts[..parts.len() - 1]
                    .iter()
                    .map(|p| if *p == "Ctrl" { "Control" } else { *p })
                    .collect();
                let final_key = parts.last().copied().unwrap_or("").to_ascii_lowercase();
                let uniq_mods: HashSet<&str> = modifiers.iter().copied().collect();
                if uniq_mods.len() != modifiers.len() {
                    return Err(AgyError::invalid_argument(
                        "Duplicate modifier keys are unsupported.",
                    ));
                }
                let blocked_ctrl_meta = (modifiers.contains(&"Control")
                    || modifiers.contains(&"Meta"))
                    && matches!(
                        final_key.as_str(),
                        "c" | "v" | "x" | "l" | "n" | "t" | "w" | "f4"
                    );
                let blocked_alt =
                    modifiers.contains(&"Alt") && matches!(final_key.as_str(), "tab" | "f4");
                if blocked_ctrl_meta || blocked_alt {
                    return Err(AgyError::invalid_argument(
                        "Use tab tools; global clipboard/browser shortcuts are excluded.",
                    ));
                }
            }
        }
    }

    if name == "browser_wait" {
        let cond = str_arg("condition").unwrap_or("");
        if !matches!(cond, "url" | "ocr_text") && !has("ref") && !has("locator") {
            return Err(AgyError::invalid_argument("This wait needs a target."));
        }
        if matches!(cond, "url" | "ocr_text") && (has("ref") || has("locator")) {
            return Err(AgyError::invalid_argument(
                "URL and ocr_text waits do not take an element target.",
            ));
        }
        if has("exact") && cond != "ocr_text" {
            return Err(AgyError::invalid_argument(
                "exact on browser_wait applies only to condition=ocr_text.",
            ));
        }
        if has("language") && cond != "ocr_text" {
            return Err(AgyError::invalid_argument(
                "language on browser_wait applies only to ocr_text.",
            ));
        }
        if !matches!(cond, "visible" | "hidden") {
            require(&["equals"])?;
        }
        if let Some(eq) = args.get("equals") {
            let valid_type = if cond == "checked" {
                eq.is_boolean()
            } else {
                eq.is_string()
            };
            if !valid_type {
                return Err(AgyError::invalid_argument("equals has the wrong type."));
            }
        } else if cond == "checked" {
            return Err(AgyError::invalid_argument("equals has the wrong type."));
        }
    }

    if name == "browser_dialog" && has("prompt_text") && str_arg("operation") != Some("accept") {
        return Err(AgyError::invalid_argument(
            "prompt_text applies only to accept.",
        ));
    }

    Ok(())
}
