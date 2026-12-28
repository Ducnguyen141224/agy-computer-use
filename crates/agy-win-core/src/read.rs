use crate::args::{
    arg_flag, arg_number, arg_text, has_prop, safe_text_prefix, trim_ellipsis, utf16_len,
};
use crate::filters::{OcrPhraseItem, OcrWordItem};
use crate::native::{
    extended_frame_bounds, interactive_desktop, is_cloaked, is_iconic, is_window,
    is_window_visible, require_input_privilege, root_ancestor, virtual_screen_rect,
    window_from_point, window_rect, WinPoint, WinRect,
};
use crate::state::{
    format_ancestry_chain, AncestryNode, CaptureEntry, DesktopEngine, ElementEntry, MarkEntry,
    OcrScanCache, TextReaderState, WindowEntry,
};
use crate::uia::{
    is_interactive_control_type, UiaContext, UiaElem, CT_DOCUMENT, CT_EDIT, CT_SCROLLBAR, CT_TEXT,
};
use agy_protocol::{AgyError, AgyResult, VisionHooks};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows::Win32::UI::Accessibility::{
    ScrollAmount_NoAmount, ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement,
};

pub struct TextPage {
    pub lines: Vec<String>,
    pub complete: bool,
    pub nodes: usize,
}

/// Linear KMP suffix/prefix overlap matching `DesktopService.PageOverlap`.
pub fn page_overlap(source: &[String], prefix: &[String]) -> usize {
    if prefix.is_empty() {
        return 0;
    }
    let mut fallback = vec![0usize; prefix.len()];
    for i in 1..prefix.len() {
        let mut matched = fallback[i - 1];
        while matched > 0 && prefix[i] != prefix[matched] {
            matched = fallback[matched - 1];
        }
        if prefix[i] == prefix[matched] {
            matched += 1;
        }
        fallback[i] = matched;
    }
    let mut overlap = 0usize;
    for line in source {
        while overlap > 0 && (overlap == prefix.len() || line != &prefix[overlap]) {
            overlap = fallback[overlap - 1];
        }
        if line == &prefix[overlap] {
            overlap += 1;
        }
    }
    overlap
}

pub fn read_page(
    ctx: &UiaContext,
    root: &UiaElem,
    max_chars: usize,
    clock: Instant,
    budget_ms: u64,
) -> TextPage {
    let mut lines: Vec<String> = Vec::new();
    let mut characters = 0usize;
    let mut nodes = 0usize;
    let mut complete = true;
    let mut stack: Vec<(UiaElem, usize)> = vec![(root.clone(), 0)];

    while let Some((element, depth)) = stack.pop() {
        if nodes >= 1200 || clock.elapsed() >= Duration::from_millis(budget_ms) {
            complete = false;
            break;
        }
        nodes += 1;
        if element.is_password().unwrap_or(false) || element.is_offscreen().unwrap_or(false) {
            continue;
        }

        let mut children: Vec<UiaElem> = Vec::new();
        if let Ok(mut child_opt) = ctx.first_child(&element) {
            while let Some(child) = child_opt {
                if nodes + stack.len() + children.len() >= 1200
                    || clock.elapsed() >= Duration::from_millis(budget_ms)
                {
                    complete = false;
                    break;
                }
                let next = ctx.next_sibling(&child).ok().flatten();
                children.push(child);
                child_opt = next;
            }
        }

        let ct = element.control_type_id().unwrap_or(0);
        if !children.is_empty() {
            if depth >= 40 {
                complete = false;
                continue;
            }
            let scrollbars_only = (ct == CT_DOCUMENT || ct == CT_EDIT)
                && children
                    .iter()
                    .all(|c| c.control_type_id().unwrap_or(0) == CT_SCROLLBAR);
            if !scrollbars_only {
                for child in children.into_iter().rev() {
                    stack.push((child, depth + 1));
                }
                continue;
            }
        }

        let text_opt = if let Some(doc) = element.try_document_text((max_chars + 1) as i32) {
            Some(doc)
        } else if let Some(val) = element.try_read_value_str() {
            Some(val)
        } else if ct == CT_TEXT || ct == CT_DOCUMENT {
            element.name().ok()
        } else {
            None
        };

        let Some(raw_text) = text_opt else {
            continue;
        };
        if raw_text.trim().is_empty() {
            continue;
        }

        let normalized = raw_text.replace("\r\n", "\n").replace('\r', "\n");
        for line in normalized.split('\n') {
            if line.is_empty() {
                continue;
            }
            let line_u16 = utf16_len(line);
            if characters + line_u16 + 1 > max_chars {
                let remaining = max_chars.saturating_sub(characters);
                if remaining > 0 {
                    let prefix = safe_text_prefix(line, remaining);
                    if !prefix.is_empty() {
                        lines.push(prefix.to_string());
                    }
                }
                return TextPage {
                    lines,
                    complete: false,
                    nodes,
                };
            }
            lines.push(line.to_string());
            characters += line_u16 + 1;
        }
    }

    TextPage {
        lines,
        complete,
        nodes,
    }
}

pub fn parse_ocr_cache_from_value(
    data: &Value,
    win_rect: WinRect,
) -> (Vec<MarkEntry>, OcrScanCache) {
    let text = data
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let language = data
        .get("language")
        .and_then(Value::as_str)
        .unwrap_or("en-US")
        .to_string();

    let mut marks_entries = Vec::new();
    if let Some(marks_arr) = data.get("marks").and_then(Value::as_array) {
        for (idx, m) in marks_arr.iter().enumerate() {
            let mark_num = m
                .get("mark")
                .and_then(Value::as_i64)
                .unwrap_or((idx + 1) as i64) as i32;
            let m_text = m
                .get("text")
                .or_else(|| m.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let role = m
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("ocr_text")
                .to_string();
            let reference = m
                .get("ref")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let screen_bounds = if let Some(sb) = m.get("screen_bounds") {
                parse_rect_obj(sb, 0, 0)
            } else if let Some(b) = m.get("bounds") {
                parse_rect_obj(b, win_rect.left, win_rect.top)
            } else {
                WinRect::default()
            };
            let sx = m
                .get("screen_x")
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .unwrap_or_else(|| screen_bounds.left + screen_bounds.width() / 2);
            let sy = m
                .get("screen_y")
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .unwrap_or_else(|| screen_bounds.top + screen_bounds.height() / 2);
            marks_entries.push(MarkEntry {
                mark: mark_num,
                screen_x: sx,
                screen_y: sy,
                screen_bounds,
                reference,
                role,
                name: m_text,
            });
        }
    }

    let mut phrases = Vec::new();
    let mut all_words = Vec::new();
    if let Some(p_arr) = data.get("phrases").and_then(Value::as_array) {
        for (idx, p) in p_arr.iter().enumerate() {
            let p_idx = p
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or((idx + 1) as u64) as usize;
            let p_text = p
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sb = if let Some(s) = p.get("screen_bounds") {
                parse_rect_obj(s, 0, 0)
            } else if let Some(b) = p.get("bounds") {
                // `ocr_window` phrases may report screen_bounds or window-relative bounds
                let raw = parse_rect_obj(b, 0, 0);
                if p.get("x").is_some()
                    && raw.left
                        == p.get("bounds")
                            .and_then(|bb| bb.get("x"))
                            .and_then(Value::as_i64)
                            .unwrap_or(0) as i32
                {
                    // Check if `x` center matches `raw.left + raw.width / 2` (screen space) or needs `win_rect` offset
                    let px = p.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
                    if (px - (raw.left + raw.width() / 2)).abs() <= 2 {
                        raw
                    } else {
                        parse_rect_obj(b, win_rect.left, win_rect.top)
                    }
                } else {
                    parse_rect_obj(b, win_rect.left, win_rect.top)
                }
            } else {
                WinRect::default()
            };
            let sx = p
                .get("screen_x")
                .or_else(|| p.get("x"))
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .unwrap_or_else(|| sb.left + sb.width() / 2);
            let sy = p
                .get("screen_y")
                .or_else(|| p.get("y"))
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .unwrap_or_else(|| sb.top + sb.height() / 2);

            let mut p_words = Vec::new();
            if let Some(w_arr) = p.get("words").and_then(Value::as_array) {
                for w in w_arr {
                    let wt = w
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let wsb = if let Some(ws) = w.get("screen_bounds") {
                        parse_rect_obj(ws, 0, 0)
                    } else if let Some(wb) = w.get("bounds") {
                        parse_rect_obj(wb, win_rect.left, win_rect.top)
                    } else {
                        sb
                    };
                    let wi = OcrWordItem {
                        text: wt,
                        screen_bounds: wsb,
                        screen_x: wsb.left + wsb.width() / 2,
                        screen_y: wsb.top + wsb.height() / 2,
                    };
                    all_words.push(wi.clone());
                    p_words.push(wi);
                }
            }
            phrases.push(OcrPhraseItem {
                index: p_idx,
                text: p_text,
                screen_bounds: sb,
                screen_x: sx,
                screen_y: sy,
                words: p_words,
            });
        }
    } else {
        // Compact hybrid marks have labels but no geometry. Leave the scan
        // empty so click_ocr resolves it in VisionEngine instead of at (0,0).
        for (idx, m) in marks_entries.iter().enumerate() {
            if matches!(m.role.as_str(), "ocr_text" | "ocr_word")
                && !m.name.is_empty()
                && !m.screen_bounds.is_empty()
            {
                phrases.push(OcrPhraseItem {
                    index: idx + 1,
                    text: m.name.clone(),
                    screen_bounds: m.screen_bounds,
                    screen_x: m.screen_x,
                    screen_y: m.screen_y,
                    words: Vec::new(),
                });
            }
        }
    }

    (
        marks_entries,
        OcrScanCache {
            text,
            language,
            phrases,
            words: all_words,
        },
    )
}

fn parse_rect_obj(val: &Value, offset_x: i32, offset_y: i32) -> WinRect {
    if let (Some(l), Some(t), Some(r), Some(b)) = (
        val.get("left").and_then(Value::as_i64),
        val.get("top").and_then(Value::as_i64),
        val.get("right").and_then(Value::as_i64),
        val.get("bottom").and_then(Value::as_i64),
    ) {
        return WinRect::new(
            l as i32 + offset_x,
            t as i32 + offset_y,
            r as i32 + offset_x,
            b as i32 + offset_y,
        );
    }
    let x = val.get("x").and_then(Value::as_i64).unwrap_or(0) as i32 + offset_x;
    let y = val.get("y").and_then(Value::as_i64).unwrap_or(0) as i32 + offset_y;
    let w = val.get("width").and_then(Value::as_i64).unwrap_or(0) as i32;
    let h = val.get("height").and_then(Value::as_i64).unwrap_or(0) as i32;
    WinRect::from_xywh(x, y, w, h)
}

impl DesktopEngine {
    pub fn is_window_cleanly_visible_on_screen(
        &self,
        window: &WindowEntry,
        hooks: &dyn VisionHooks,
    ) -> bool {
        if is_iconic(window.handle)
            || !is_window_visible(window.handle)
            || is_cloaked(window.handle)
        {
            return false;
        }
        let Some(r) = window_rect(window.handle) else {
            return false;
        };
        if r.width() < 40 || r.height() < 40 {
            return false;
        }
        let vis = r.intersect(&virtual_screen_rect());
        if (vis.width() as f64) < (r.width() as f64) * 0.85
            || (vis.height() as f64) < (r.height() as f64) * 0.85
        {
            return false;
        }
        let samples = [
            (vis.left + vis.width() / 2, vis.top + vis.height() / 2),
            (vis.left + vis.width() / 4, vis.top + vis.height() / 4),
            (vis.left + vis.width() * 3 / 4, vis.top + vis.height() / 4),
            (vis.left + vis.width() / 4, vis.top + vis.height() * 3 / 4),
            (
                vis.left + vis.width() * 3 / 4,
                vis.top + vis.height() * 3 / 4,
            ),
        ];
        for (sx, sy) in samples {
            let hit = root_ancestor(window_from_point(WinPoint::new(sx, sy)));
            if hit != window.handle && !self.owns_overlay_hwnd(hit, hooks) {
                return false;
            }
        }
        true
    }

    pub fn collect_uia_som_controls(
        &mut self,
        window: &WindowEntry,
        source_screen_rect: WinRect,
        max_marks: usize,
    ) -> Vec<Value> {
        let mut collected = Vec::new();
        let Ok(root) = self.uia.from_handle_cached(window.handle) else {
            return collected;
        };
        let mut queue: VecDeque<(UiaElem, usize, Option<Rc<AncestryNode>>)> = VecDeque::new();
        queue.push_back((root, 0, None));
        let mut visited = 0usize;
        let sw = Instant::now();

        while let Some((element, level, chain)) = queue.pop_front() {
            if visited >= 700
                || sw.elapsed() >= Duration::from_millis(1200)
                || collected.len() >= max_marks * 2
            {
                break;
            }
            visited += 1;
            let Ok(snap) = element.read_cached() else {
                continue;
            };
            if snap.is_offscreen {
                continue;
            }
            let is_interactive = is_interactive_control_type(snap.control_type_id);
            if level > 0
                && is_interactive
                && snap.is_enabled
                && !snap.bounding_rect.is_empty()
                && snap.bounding_rect.width >= 6.0
                && snap.bounding_rect.height >= 6.0
            {
                let box_rect = snap.bounding_rect.to_win_rect_enclosing();
                if box_rect.intersects(&source_screen_rect) {
                    if let Ok(reference) = self.add_ref_cached(
                        window,
                        &element,
                        &snap,
                        format_ancestry_chain(chain.as_ref()),
                    ) {
                        let clean_name = trim_ellipsis(&snap.name, 120);
                        let hint = if clean_name.is_empty() {
                            let fb = if !snap.automation_id.trim().is_empty() {
                                snap.automation_id.clone()
                            } else {
                                element.help_text().unwrap_or_default()
                            };
                            if fb.trim().is_empty() {
                                None
                            } else {
                                Some(trim_ellipsis(&fb, 80))
                            }
                        } else {
                            None
                        };
                        collected.push(json!({
                            "ref": reference,
                            "role": snap.role,
                            "name": clean_name,
                            "hint": hint,
                            "bounds": {
                                "left": box_rect.left,
                                "top": box_rect.top,
                                "right": box_rect.right,
                                "bottom": box_rect.bottom,
                                "x": box_rect.left,
                                "y": box_rect.top,
                                "width": box_rect.width(),
                                "height": box_rect.height()
                            }
                        }));
                    }
                }
            }
            if level >= 12 {
                continue;
            }
            let self_part = format!(
                "{}:{}:{}:{}",
                snap.runtime_id, snap.control_type_id, snap.automation_id, snap.name
            );
            let child_chain = if snap.native_window_handle == window.handle {
                Some(Rc::new(AncestryNode {
                    part: self_part,
                    next: None,
                }))
            } else {
                let base = if level == 0 && chain.is_none() {
                    self.ancestry_chain_from(&element, window)
                } else {
                    chain
                };
                Some(Rc::new(AncestryNode {
                    part: self_part,
                    next: base,
                }))
            };
            if let Ok(mut child_opt) = self.uia.first_child_cached(&element) {
                while let Some(child) = child_opt {
                    if queue.len() + visited >= 700 || sw.elapsed() >= Duration::from_millis(1200) {
                        break;
                    }
                    queue.push_back((child.clone(), level + 1, child_chain.clone()));
                    child_opt = self.uia.next_sibling_cached(&child).ok().flatten();
                }
            }
        }
        collected
    }

    pub fn capture(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        if let Some(display_id) = arg_text(args, "display_id", 200)? {
            let displays = crate::native::list_displays();
            let Some(disp) = displays.iter().find(|d| d.id == display_id).cloned() else {
                return Err(AgyError::new(
                    "DISPLAY_NOT_FOUND",
                    "Choose display_id from list_displays.",
                ));
            };
            let full = disp.bounds;
            let mut visible = full;
            if let Some(region) = args.get("region") {
                let rx = arg_number(region, "x", 0, 0, 32768)?;
                let ry = arg_number(region, "y", 0, 0, 32768)?;
                let rw = arg_number(region, "width", 0, 1, 8192)?;
                let rh = arg_number(region, "height", 0, 1, 8192)?;
                let crop = WinRect::from_xywh(full.left + rx, full.top + ry, rw, rh);
                if !full.contains_rect(&crop) {
                    return Err(AgyError::invalid_argument(
                        "Display region must be inside the selected display.",
                    ));
                }
                visible = crop;
            }
            if (visible.width() as i64) * (visible.height() as i64) > 16_000_000 {
                return Err(AgyError::new(
                    "CAPTURE_TOO_LARGE",
                    "Choose a smaller display region.",
                ));
            }
            let _ = self.list_surfaces(&json!({}), hooks);
            let _ = self.list_windows(&json!({ "limit": 60 }), hooks);
            let mut baseline = HashMap::new();
            for entry in self.windows.values() {
                if is_window(entry.handle) {
                    if let Some(r) = window_rect(entry.handle) {
                        baseline.insert(entry.id.clone(), r);
                    }
                }
            }

            let resp = hooks.capture_display(&display_id, args)?;
            if let Some(cap_id) = resp.get("capture_id").and_then(Value::as_str) {
                let img_w = resp.get("width").and_then(Value::as_i64).unwrap_or(1) as i32;
                let img_h = resp.get("height").and_then(Value::as_i64).unwrap_or(1) as i32;
                self.insert_capture(
                    cap_id.to_string(),
                    CaptureEntry {
                        window: None,
                        rect: visible,
                        image_width: img_w,
                        image_height: img_h,
                        created: Instant::now(),
                        display_id: Some(display_id),
                        window_bounds: Some(baseline),
                        marks: None,
                        ocr_scan: None,
                    },
                    Some(full),
                );
            }
            return Ok(resp);
        }

        let window = self.get_window(arg_text(args, "window_id", 120)?.as_deref())?;
        let mode = arg_text(args, "mode", 40)?.unwrap_or_else(|| "window".to_string());
        if !matches!(mode.as_str(), "window" | "screen") {
            return Err(AgyError::invalid_argument(
                "Capture mode must be window or screen.",
            ));
        }
        if mode == "screen" {
            self.ensure_foreground(&window, hooks)?;
        }
        let Some(rect) = window_rect(window.handle) else {
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "Window is minimized or has no capture area.",
            ));
        };
        if is_iconic(window.handle) || rect.is_empty() {
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "Window is minimized or has no capture area.",
            ));
        }

        let frame_rect = if mode == "window" {
            extended_frame_bounds(window.handle).unwrap_or(rect)
        } else {
            rect
        };
        let mut visible = if mode == "screen" {
            frame_rect.intersect(&virtual_screen_rect())
        } else {
            frame_rect
        };
        if visible.is_empty() {
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "Window is outside the visible desktop.",
            ));
        }
        if (visible.width() as i64) * (visible.height() as i64) > 16_000_000 {
            return Err(AgyError::new(
                "CAPTURE_TOO_LARGE",
                "Choose a smaller window.",
            ));
        }
        if let Some(region) = args.get("region") {
            let rx = arg_number(region, "x", 0, 0, 32768)?;
            let ry = arg_number(region, "y", 0, 0, 32768)?;
            let rw = arg_number(region, "width", 0, 1, 8192)?;
            let rh = arg_number(region, "height", 0, 1, 8192)?;
            let crop = WinRect::from_xywh(rect.left + rx, rect.top + ry, rw, rh);
            if !visible.contains_rect(&crop) {
                return Err(AgyError::invalid_argument(
                    "Capture region must be inside the visible window rectangle.",
                ));
            }
            visible = crop;
        }

        let annotate = arg_flag(args, "annotate", false)?;
        let max_marks = arg_number(args, "max_marks", 40, 1, 60)? as usize;
        let mut forward_args = args.clone();
        if annotate {
            let uia_controls = self.collect_uia_som_controls(&window, visible, max_marks);
            if let Some(obj) = forward_args.as_object_mut() {
                obj.insert("uia_controls".to_string(), Value::Array(uia_controls));
            }
        }

        let resp = hooks.capture_window(window.handle, &window.id, &forward_args)?;
        if window_rect(window.handle) != Some(rect) {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "Window geometry changed during capture. Capture again.",
            ));
        }

        if let Some(cap_id) = resp.get("capture_id").and_then(Value::as_str) {
            let img_w = resp.get("width").and_then(Value::as_i64).unwrap_or(1) as i32;
            let img_h = resp.get("height").and_then(Value::as_i64).unwrap_or(1) as i32;
            let src_rect = resp
                .get("source_region")
                .map(|sr| parse_rect_obj(sr, rect.left, rect.top))
                .filter(|r| !r.is_empty())
                .unwrap_or(visible);
            let (marks_entries, ocr_scan) = parse_ocr_cache_from_value(&resp, rect);
            self.insert_capture(
                cap_id.to_string(),
                CaptureEntry {
                    window: Some(window),
                    rect: src_rect,
                    image_width: img_w,
                    image_height: img_h,
                    created: Instant::now(),
                    display_id: None,
                    window_bounds: None,
                    marks: (!marks_entries.is_empty()).then_some(marks_entries),
                    ocr_scan: (!ocr_scan.phrases.is_empty() || !ocr_scan.text.is_empty())
                        .then_some(ocr_scan),
                },
                Some(rect),
            );
        }

        Ok(resp)
    }

    pub fn invoke_ocr_window_with_root(
        &mut self,
        window: &WindowEntry,
        root_entry: Option<&ElementEntry>,
        args: &Value,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<(Value, WinRect)> {
        let Some(win_rect) = window_rect(window.handle) else {
            return Err(AgyError::new(
                "WINDOW_MINIMIZED",
                "Window is minimized or has no capture area.",
            ));
        };
        if is_iconic(window.handle) || win_rect.is_empty() {
            return Err(AgyError::new(
                "WINDOW_MINIMIZED",
                "Window is minimized or has no capture area.",
            ));
        }

        let requested_mode = arg_text(args, "mode", 40)?.unwrap_or_else(|| "auto".to_string());
        let resolved_mode = if requested_mode == "auto" {
            if interactive_desktop() && self.is_window_cleanly_visible_on_screen(window, hooks) {
                "screen"
            } else {
                "window"
            }
        } else {
            requested_mode.as_str()
        };
        if resolved_mode == "screen" && !self.is_window_cleanly_visible_on_screen(window, hooks) {
            self.ensure_foreground(window, hooks)?;
        }

        let mut forward = args.clone();
        if let Some(obj) = forward.as_object_mut() {
            obj.insert("mode".to_string(), json!(resolved_mode));
            obj.insert("include_phrases".to_string(), json!(true));
        }

        if let Some(re) = root_entry {
            let rb = re
                .element
                .bounding_rect()
                .map_err(|e| e.into_agy_error("not_sent"))?;
            if rb.is_empty() || rb.width < 2.0 || rb.height < 2.0 {
                return Err(AgyError::new(
                    "NOT_ACTIONABLE",
                    "root_ref has no visible bounding rectangle.",
                ));
            }
            let r_box = rb.to_win_rect_enclosing();
            let r_crop = win_rect.intersect(&r_box);
            if r_crop.width() < 2 || r_crop.height() < 2 {
                return Err(AgyError::new(
                    "CAPTURE_UNAVAILABLE",
                    "root_ref is outside the captured window rectangle.",
                ));
            }
            if let Some(obj) = forward.as_object_mut() {
                obj.insert(
                    "region".to_string(),
                    json!({
                        "x": r_crop.left - win_rect.left,
                        "y": r_crop.top - win_rect.top,
                        "width": r_crop.width(),
                        "height": r_crop.height()
                    }),
                );
            }
        }

        let resp = hooks.ocr_window(window.handle, &window.id, &forward)?;
        Ok((resp, win_rect))
    }

    pub fn read_text(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let operation = arg_text(args, "operation", 40)?.unwrap_or_else(|| "snapshot".to_string());
        let max_chars = arg_number(args, "max_chars", 16000, 100, 50000)? as usize;
        let budget = arg_number(args, "budget_ms", 5000, 200, 8000)? as u64;
        let clock = Instant::now();

        if operation == "ocr" {
            let root_entry = match arg_text(args, "root_ref", 120)? {
                Some(rr) => Some(self.resolve_ref(Some(&rr), true, "not_sent")?),
                None => None,
            };
            let req_win = arg_text(args, "window_id", 120)?;
            let win_id = req_win
                .as_deref()
                .or_else(|| root_entry.as_ref().map(|e| e.window.id.as_str()));
            let window = self.get_window(win_id)?;
            if let Some(ref re) = root_entry {
                if re.window.id != window.id {
                    return Err(AgyError::invalid_argument(
                        "root_ref belongs to another window.",
                    ));
                }
            }
            let granularity =
                arg_text(args, "granularity", 40)?.unwrap_or_else(|| "line".to_string());
            if !matches!(granularity.as_str(), "line" | "word") {
                return Err(AgyError::invalid_argument(
                    "granularity must be line or word.",
                ));
            }
            let _max_marks = arg_number(args, "max_marks", 120, 1, 200)?;

            let (mut resp, win_rect) =
                self.invoke_ocr_window_with_root(&window, root_entry.as_ref(), args, hooks)?;
            if window_rect(window.handle) != Some(win_rect) {
                return Err(AgyError::new(
                    "WINDOW_CHANGED",
                    "Window geometry changed during OCR read. Read again.",
                ));
            }

            // Enforce `max_chars` bound if `VisionHooks::ocr_window` returned full text
            if let Some(raw_text) = resp.get("text").and_then(Value::as_str).map(str::to_string) {
                if utf16_len(&raw_text) > max_chars {
                    let bounded = safe_text_prefix(&raw_text, max_chars).to_string();
                    if let Some(obj) = resp.as_object_mut() {
                        obj.insert("text".to_string(), json!(bounded));
                        obj.insert("complete".to_string(), json!(false));
                    }
                }
            }

            if let Some(cap_id) = resp.get("capture_id").and_then(Value::as_str) {
                let (marks_entries, ocr_scan) = parse_ocr_cache_from_value(&resp, win_rect);
                let src_rect = resp
                    .get("source_region")
                    .map(|sr| parse_rect_obj(sr, win_rect.left, win_rect.top))
                    .filter(|r| !r.is_empty())
                    .unwrap_or(win_rect);
                let cap_w = resp
                    .get("capture_size")
                    .and_then(|cs| cs.get("width"))
                    .and_then(Value::as_i64)
                    .unwrap_or(src_rect.width() as i64) as i32;
                let cap_h = resp
                    .get("capture_size")
                    .and_then(|cs| cs.get("height"))
                    .and_then(Value::as_i64)
                    .unwrap_or(src_rect.height() as i64) as i32;

                self.insert_capture(
                    cap_id.to_string(),
                    CaptureEntry {
                        window: Some(window),
                        rect: src_rect,
                        image_width: cap_w.max(1),
                        image_height: cap_h.max(1),
                        created: Instant::now(),
                        display_id: None,
                        window_bounds: None,
                        marks: Some(marks_entries),
                        ocr_scan: Some(ocr_scan),
                    },
                    Some(win_rect),
                );
            }
            if let Some(obj) = resp.as_object_mut() {
                obj.remove("phrases");
                obj.remove("window_bounds");
            }
            return Ok(resp);
        }

        if operation == "snapshot" {
            let entry = match arg_text(args, "root_ref", 120)? {
                Some(rr) => Some(self.resolve_ref(Some(&rr), true, "not_sent")?),
                None => None,
            };
            let req_win = arg_text(args, "window_id", 120)?;
            let win_id = req_win
                .as_deref()
                .or_else(|| entry.as_ref().map(|e| e.window.id.as_str()));
            let window = self.get_window(win_id)?;
            if let Some(ref re) = entry {
                if re.window.id != window.id {
                    return Err(AgyError::invalid_argument(
                        "root_ref belongs to another window.",
                    ));
                }
            }
            if is_iconic(window.handle) {
                return Err(AgyError::new(
                    "WINDOW_MINIMIZED",
                    "Restore the chosen window before reading.",
                ));
            }
            let root = match entry {
                Some(re) => re.element,
                None => self
                    .uia
                    .from_handle(window.handle)
                    .map_err(|e| e.into_agy_error("not_sent"))?,
            };
            let page = read_page(&self.uia, &root, max_chars, clock, budget);
            return Ok(json!({
                "text": page.lines.join("\n"),
                "complete": page.complete,
                "source": "uia_text",
                "image_count": 0,
                "nodes": page.nodes,
                "elapsed_ms": clock.elapsed().as_millis() as i64,
                "scope": "currently exposed visible UIA text; not proof of full document/history"
            }));
        }

        // operation == "collect"
        self.readers.retain(|_, r| r.expires > Instant::now());
        let id = if let Some(existing_id) = arg_text(args, "reader_id", 120)? {
            if !self.readers.contains_key(&existing_id) {
                return Err(AgyError::new(
                    "STALE_READER",
                    "Reader expired or its desktop session ended. Observe before starting a new reader.",
                ));
            }
            existing_id
        } else {
            if self.readers.len() >= 8 {
                return Err(AgyError::new(
                    "CACHE_LIMIT",
                    "Finish a reader or end the control task before starting another.",
                ));
            }
            let root_ref = arg_text(args, "root_ref", 120)?;
            let entry = self.resolve_ref(root_ref.as_deref(), true, "not_sent")?;
            if entry.element.scroll_pattern().is_none() {
                return Err(AgyError::new(
                    "ACTION_UNSUPPORTED",
                    "The control does not support this semantic action.",
                ));
            }
            let direction = arg_text(args, "direction", 40)?.unwrap_or_else(|| "down".to_string());
            let new_id = format!("reader-{}", Uuid::new_v4().simple());
            self.readers.insert(
                new_id.clone(),
                TextReaderState {
                    reference: entry.reference,
                    direction,
                    pending: String::new(),
                    previous: Vec::new(),
                    needs_scroll: false,
                    boundary: false,
                    partial: false,
                    expires: Instant::now() + Duration::from_secs(120),
                },
            );
            new_id
        };

        let mut output = String::new();
        let mut pages = 0usize;
        let mut nodes = 0usize;
        let mut scrolled = false;
        let mut reason = "page_limit";
        let page_limit = arg_number(args, "max_pages", 8, 1, 30)? as usize;
        let pause_ms = arg_number(args, "pause_ms", 100, 50, 500)? as u64;

        loop {
            self.check_stop(hooks)?;
            let (has_pending, partial, boundary, reader_ref, reader_dir, needs_scroll) = {
                let reader = self.readers.get_mut(&id).ok_or_else(|| {
                    AgyError::new(
                        "STALE_READER",
                        "Reader session is missing or expired. Start a new read without reader_id.",
                    )
                })?;
                if !reader.pending.is_empty() {
                    let rem_chars = max_chars.saturating_sub(utf16_len(&output));
                    let prefix = safe_text_prefix(&reader.pending, rem_chars).to_string();
                    let byte_taken = prefix.len();
                    output.push_str(&prefix);
                    reader.pending = reader.pending[byte_taken..].to_string();
                }
                (
                    !reader.pending.is_empty(),
                    reader.partial,
                    reader.boundary,
                    reader.reference.clone(),
                    reader.direction.clone(),
                    reader.needs_scroll,
                )
            };

            if has_pending {
                reason = "character_limit";
                break;
            }
            if partial {
                reason = "partial_uia_page";
                break;
            }
            if boundary {
                reason = "scroll_boundary";
                break;
            }
            if pages >= page_limit {
                break;
            }
            if clock.elapsed() >= Duration::from_millis(budget) {
                reason = "time_limit";
                break;
            }

            let entry = self.resolve_ref(Some(&reader_ref), true, "not_sent")?;
            if !entry.element.is_enabled().unwrap_or(false)
                || entry.element.is_offscreen().unwrap_or(true)
            {
                return Err(AgyError::new(
                    "NOT_ACTIONABLE",
                    "Reader scroll container is disabled or offscreen.",
                ));
            }
            if is_iconic(entry.window.handle) {
                return Err(AgyError::new(
                    "WINDOW_MINIMIZED",
                    "Restore the reader window before continuing.",
                ));
            }
            let Some((before_pct, view_size, _)) = entry.element.scroll_metrics() else {
                return Err(AgyError::new(
                    "ACTION_UNSUPPORTED",
                    "The control does not support this semantic action.",
                ));
            };
            require_input_privilege(entry.window.pid)?;
            require_input_privilege(entry.element_pid)?;

            if needs_scroll {
                self.check_stop(hooks)?;
                let caption = if reader_dir == "up" {
                    format!("đang cuộn đọc lên · {}", entry.name)
                } else {
                    format!("đang cuộn đọc xuống · {}", entry.name)
                };
                if let Ok(rb) = entry.element.bounding_rect() {
                    if !rb.is_empty() {
                        let rbox = rb.to_win_rect_trunc();
                        let _ = hooks.presentation_request(&json!({
                            "operation": "action_caption",
                            "label": caption
                        }));
                        let _ = hooks.presentation_request(&json!({
                            "operation": "trigger_cue",
                            "cue": if reader_dir == "up" { "scroll_up" } else { "scroll_down" }
                        }));
                        let _ = hooks.presentation_request(&json!({
                            "operation": "flash_highlight",
                            "bounds": rbox.to_json()
                        }));
                    }
                }
                if before_pct >= 0.0 && view_size > 0.0 && view_size < 100.0 {
                    let step = 65.0 * view_size / (100.0 - view_size);
                    let target_pct = if reader_dir == "down" {
                        (before_pct + step).clamp(0.0, 100.0)
                    } else {
                        (before_pct - step).clamp(0.0, 100.0)
                    };
                    let _ = entry
                        .element
                        .set_scroll_percent(-1.0, target_pct)
                        .map_err(|e| e.into_agy_error("unknown"))?;
                } else {
                    let amt = if reader_dir == "down" {
                        ScrollAmount_SmallIncrement
                    } else {
                        ScrollAmount_SmallDecrement
                    };
                    let _ = entry
                        .element
                        .scroll(ScrollAmount_NoAmount, amt)
                        .map_err(|e| e.into_agy_error("unknown"))?;
                }
                scrolled = true;
                if let Some(reader) = self.readers.get_mut(&id) {
                    reader.needs_scroll = false;
                }
                self.delay_ms(pause_ms, hooks)?;
                let after_pct = entry
                    .element
                    .scroll_metrics()
                    .map(|m| m.0)
                    .unwrap_or(before_pct);
                if before_pct >= 0.0 && (after_pct - before_pct).abs() < f64::EPSILON {
                    reason = "scroll_stalled";
                    break;
                }
            }

            let page = read_page(&self.uia, &entry.element, 50000, clock, budget);
            pages += 1;
            nodes += page.nodes;

            let fresh_ref = self.add_ref(&entry.window, &entry.element)?;
            let after_pct = entry.element.scroll_metrics().map(|m| m.0).unwrap_or(-1.0);
            let reader = self.readers.get_mut(&id).ok_or_else(|| {
                AgyError::new(
                    "STALE_READER",
                    "Reader session is missing or expired. Start a new read without reader_id.",
                )
            })?;
            let overlap = if reader.direction == "down" {
                page_overlap(&reader.previous, &page.lines)
            } else {
                page_overlap(&page.lines, &reader.previous)
            };
            let delta: &[String] = if reader.direction == "down" {
                &page.lines[overlap.min(page.lines.len())..]
            } else {
                &page.lines[..page.lines.len().saturating_sub(overlap)]
            };
            let text = delta.join("\n");
            reader.pending = if text.is_empty() {
                String::new()
            } else {
                format!("{text}\n")
            };
            let page_empty = page.lines.is_empty();
            reader.previous = page.lines;
            reader.partial = !page.complete;
            reader.boundary = after_pct < 0.0
                || if reader.direction == "down" {
                    after_pct >= 100.0
                } else {
                    after_pct <= 0.0
                };
            reader.needs_scroll = true;
            reader.reference = fresh_ref;
            if page_empty && !reader.boundary {
                reader.partial = true;
            }
        }

        let (complete, recoverable, final_ref, final_dir) = {
            let reader = self.readers.get_mut(&id).ok_or_else(|| {
                AgyError::new(
                    "STALE_READER",
                    "Reader session is missing or expired. Start a new read without reader_id.",
                )
            })?;
            let comp = reader.boundary && !reader.partial && reader.pending.is_empty();
            let rec = !reader.partial;
            reader.expires = Instant::now() + Duration::from_secs(120);
            (
                comp,
                rec,
                reader.reference.clone(),
                reader.direction.clone(),
            )
        };
        if complete || !recoverable {
            self.readers.remove(&id);
        }

        let reader_id_out = if complete || !recoverable {
            Value::Null
        } else {
            json!(id)
        };
        let next_hint = if complete {
            "verify the requested task result"
        } else if recoverable {
            "continue with reader_id; a chunk limit is not task completion"
        } else {
            "partial UIA page: narrow root_ref or use browser DOM/capture fallback; do not claim full coverage"
        };

        let mut map = serde_json::Map::new();
        map.insert("text".to_string(), json!(output));
        map.insert("complete".to_string(), json!(complete));
        if !reader_id_out.is_null() {
            map.insert("reader_id".to_string(), reader_id_out);
        }
        map.insert("root_ref".to_string(), json!(final_ref));
        map.insert("stop_reason".to_string(), json!(reason));
        map.insert("pages".to_string(), json!(pages));
        map.insert("nodes".to_string(), json!(nodes));
        map.insert("direction".to_string(), json!(final_dir));
        map.insert(
            "order".to_string(),
            json!(if final_dir == "down" {
                "forward"
            } else {
                "backward pages; lines within each page remain forward"
            }),
        );
        map.insert(
            "delivery".to_string(),
            json!(if scrolled { "sent" } else { "not_sent" }),
        );
        map.insert("source".to_string(), json!("uia_text"));
        map.insert("image_count".to_string(), json!(0));
        map.insert(
            "elapsed_ms".to_string(),
            json!(clock.elapsed().as_millis() as i64),
        );
        map.insert(
            "scope".to_string(),
            json!("exposed scroll container boundary only; virtualized or remotely loaded history may be incomplete"),
        );
        map.insert("next".to_string(), json!(next_hint));
        let _ = has_prop;
        Ok(Value::Object(map))
    }
}
