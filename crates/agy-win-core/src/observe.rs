use crate::args::{arg_flag, arg_number, arg_text, trim_ellipsis};
use crate::filters::{
    contains_ignore_case, eq_ignore_case, extra_filters, fold_search_text, matches_loose,
    normalize_role, starts_with_ignore_case,
};
use crate::native::{
    executable_path, foreground_window, is_cloaked, is_iconic, is_owned_by_window, is_window,
    is_window_enabled, is_window_visible, process_name, process_started_ticks, window_class_name,
    window_rect, window_text, window_thread_pid,
};
use crate::state::{
    format_ancestry_chain, AncestryNode, DesktopEngine, ElementEntry, Observation, UiItem,
    WindowEntry, OBSERVATION_LIFETIME, REF_LIFETIME,
};
use crate::uia::{
    is_interactive_control_type, CachedSnapshot, UiaContext, UiaElem, CT_DOCUMENT, CT_MENU,
    CT_TEXT, CT_TOOLTIP, CT_WINDOW,
};
use agy_protocol::{AgyError, AgyResult, VisionHooks};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};
use windows::Win32::UI::Accessibility::{
    TreeScope_Subtree, UIA_IsOffscreenPropertyId, UIA_ProcessIdPropertyId,
};

pub fn trusted_shell(pid: u32, expected_name: &str) -> bool {
    let Some(exe) = executable_path(pid) else {
        return false;
    };
    let Some(stem) = Path::new(&exe).file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    if !stem.eq_ignore_ascii_case(expected_name) {
        return false;
    }
    let windir = std::env::var("SystemRoot")
        .or_else(|_| std::env::var("WINDIR"))
        .unwrap_or_else(|_| "C:\\Windows".to_string());
    let norm_exe = exe.replace('/', "\\");
    let norm_win = windir.trim_end_matches('\\').replace('/', "\\");

    if expected_name.eq_ignore_ascii_case("explorer") {
        norm_exe.eq_ignore_ascii_case(&format!("{norm_win}\\explorer.exe"))
    } else {
        let sys_apps = format!("{norm_win}\\SystemApps\\");
        let sys32 = format!("{norm_win}\\System32\\");
        norm_exe
            .to_ascii_lowercase()
            .starts_with(&sys_apps.to_ascii_lowercase())
            || norm_exe
                .to_ascii_lowercase()
                .starts_with(&sys32.to_ascii_lowercase())
    }
}

pub fn is_shell_host_active(ctx: &UiaContext, hwnd: isize) -> bool {
    if foreground_window() == hwnd {
        return true;
    }
    if let Ok(root_el) = ctx.root_element() {
        if let Ok(roots) = root_el.find_all_children(ctx) {
            for item in roots {
                if item.native_window_handle().unwrap_or(0) == hwnd
                    && !item.is_offscreen().unwrap_or(true)
                {
                    return true;
                }
            }
        }
    }
    if let Ok(win_el) = ctx.from_handle(hwnd) {
        if let Ok(root_rid) = win_el.runtime_id() {
            let mut focused = ctx.focused_element();
            for _ in 0..24 {
                let Some(f) = focused else { break };
                if f.runtime_id().ok().as_deref() == Some(root_rid.as_str()) {
                    return true;
                }
                let nh = f.native_window_handle().unwrap_or(0);
                if nh != 0 && crate::native::root_ancestor(nh) == hwnd {
                    return true;
                }
                focused = ctx.parent(&f);
            }
        }
    }
    false
}

pub fn surface_kind(ctx: &UiaContext, hwnd: isize, pid: u32) -> Option<&'static str> {
    let rect = window_rect(hwnd)?;
    if rect.width() <= 0 || rect.height() <= 0 {
        return None;
    }
    let class_name = window_class_name(hwnd);
    let app = process_name(pid).to_ascii_lowercase();

    if (class_name == "Shell_TrayWnd" || class_name == "Shell_SecondaryTrayWnd")
        && trusted_shell(pid, "explorer")
    {
        return Some("taskbar");
    }
    if contains_ignore_case(&class_name, "Overflow") && trusted_shell(pid, "explorer") {
        return Some("system_tray_overflow");
    }
    if class_name == "#32768" {
        return Some("menu");
    }
    if class_name == "#32770" {
        return Some("dialog");
    }
    if app == "startmenuexperiencehost" && trusted_shell(pid, &app) {
        return if is_shell_host_active(ctx, hwnd) {
            Some("start_menu")
        } else {
            None
        };
    }
    if (app == "shellexperiencehost" || app == "shellhost") && trusted_shell(pid, &app) {
        return if is_shell_host_active(ctx, hwnd) {
            Some("shell_panel")
        } else {
            None
        };
    }
    if app == "explorer"
        && trusted_shell(pid, &app)
        && (contains_ignore_case(&class_name, "Immersive")
            || contains_ignore_case(&class_name, "ContentBridge"))
    {
        if let Ok(root) = ctx.from_handle(hwnd) {
            for proc_name in [
                "StartMenuExperienceHost",
                "ShellExperienceHost",
                "ShellHost",
            ] {
                for cand_pid in crate::native::processes_by_name(proc_name) {
                    if !trusted_shell(cand_pid, proc_name) {
                        continue;
                    }
                    if let (Ok(c1), Ok(c2)) = (
                        ctx.i32_prop_condition(UIA_ProcessIdPropertyId, cand_pid as i32),
                        ctx.bool_prop_condition(UIA_IsOffscreenPropertyId, false),
                    ) {
                        if let Ok(and_c) = ctx.and_condition(&c1, &c2) {
                            if root
                                .find_first(TreeScope_Subtree, &and_c)
                                .ok()
                                .flatten()
                                .is_some()
                                && is_shell_host_active(ctx, hwnd)
                            {
                                return Some(if proc_name == "StartMenuExperienceHost" {
                                    "start_menu"
                                } else {
                                    "shell_panel"
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    if !class_name.is_empty() {
        if let Ok(elem) = ctx.from_handle(hwnd) {
            if let Ok(ct) = elem.control_type_id() {
                if ct == CT_MENU {
                    return Some("menu");
                }
                if ct == CT_TOOLTIP {
                    return Some("tooltip");
                }
            }
            if elem.try_is_modal_window() == Some(true) {
                return Some("dialog");
            }
        }
    }
    None
}

pub fn embedded_surface_kind(elem: &UiaElem) -> Option<&'static str> {
    if elem.is_offscreen().unwrap_or(true) {
        return None;
    }
    let ct = elem.control_type_id().ok()?;
    if ct == CT_MENU {
        return Some("menu");
    }
    if ct == CT_TOOLTIP {
        return Some("tooltip");
    }
    if let Some(aria) = elem.native_string_prop(30101) {
        let roles: Vec<&str> = aria.split(' ').collect();
        if roles.contains(&"alert") || roles.contains(&"alertdialog") {
            return Some("alert");
        }
        if roles.contains(&"dialog") {
            return Some("sheet");
        }
    }
    if elem.native_bool_prop(30174) == Some(true) {
        return Some("sheet");
    }
    if ct == CT_WINDOW && elem.try_is_modal_window() == Some(true) {
        return Some("dialog");
    }
    None
}

impl DesktopEngine {
    pub fn list_windows(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let query = arg_text(args, "query", 200)?.unwrap_or_default();
        let limit = arg_number(args, "limit", 30, 1, 60)? as usize;
        let mut items = Vec::new();
        let mut found: HashMap<String, WindowEntry> = HashMap::new();
        let fg = foreground_window();

        for hwnd in self.enumerate_all_windows(hooks) {
            if !is_window_visible(hwnd) || is_cloaked(hwnd) {
                continue;
            }
            let title = window_text(hwnd);
            if title.trim().is_empty() {
                continue;
            }
            let (_, pid) = window_thread_pid(hwnd);
            let app = process_name(pid);
            if app == "unavailable" {
                continue;
            }
            if !query.is_empty() && !matches_loose(&title, &query) && !matches_loose(&app, &query) {
                continue;
            }
            let Ok(started) = process_started_ticks(pid) else {
                continue;
            };
            let id = format!("w-{pid}-{started:x}-{hwnd:x}");
            let entry = WindowEntry {
                id: id.clone(),
                handle: hwnd,
                pid,
                started,
            };
            found.insert(id.clone(), entry);
            if items.len() < limit {
                items.push(json!({
                    "id": id,
                    "app": app,
                    "title": trim_ellipsis(&title, 200),
                    "pid": pid,
                    "minimized": is_iconic(hwnd),
                    "foreground": fg == hwnd
                }));
            }
        }

        let total = found.len();
        for (k, v) in found {
            self.windows.insert(k, v);
        }
        self.windows.retain(|_, w| is_window(w.handle));

        Ok(json!({
            "windows": items,
            "total": total,
            "complete": total <= limit
        }))
    }

    pub fn find_active_modal_or_owned_popup(
        &self,
        target_window: &WindowEntry,
        hooks: &dyn VisionHooks,
    ) -> isize {
        let fg = foreground_window();
        if fg != 0 && fg != target_window.handle && !self.owns_overlay_hwnd(fg, hooks) {
            let (_, fg_pid) = window_thread_pid(fg);
            if is_owned_by_window(fg, target_window.handle)
                || (fg_pid == target_window.pid
                    && matches!(surface_kind(&self.uia, fg, fg_pid), Some("dialog" | "menu")))
            {
                return fg;
            }
        }
        for hwnd in self.enumerate_all_windows(hooks) {
            if hwnd == target_window.handle || !is_window_visible(hwnd) || is_cloaked(hwnd) {
                continue;
            }
            if is_owned_by_window(hwnd, target_window.handle) {
                return hwnd;
            }
        }
        0
    }

    pub fn summarize_popup_window(
        &mut self,
        hwnd: isize,
        reference_target: Option<&WindowEntry>,
        include_controls: bool,
        hooks: &dyn VisionHooks,
    ) -> Option<Value> {
        if hwnd == 0 || self.owns_overlay_hwnd(hwnd, hooks) || !is_window(hwnd) {
            return None;
        }
        let entry = self.register_window(hwnd).ok()?;
        let title = window_text(hwnd);
        let cls = window_class_name(hwnd);
        let kind = surface_kind(&self.uia, hwnd, entry.pid);
        let owned_by_target =
            reference_target.is_some_and(|rt| is_owned_by_window(hwnd, rt.handle));
        let is_modal =
            owned_by_target && reference_target.is_some_and(|rt| !is_window_enabled(rt.handle));

        let mut controls: Vec<Value> = Vec::new();
        let mut dialog_text: Option<String> = None;

        if include_controls && is_window_visible(hwnd) && !is_iconic(hwnd) {
            let sw = Instant::now();
            let mut visited = 0usize;
            if let Ok(root) = self.uia.from_handle_cached(hwnd) {
                let mut queue: VecDeque<(UiaElem, usize)> = VecDeque::new();
                queue.push_back((root, 0));
                while let Some((el, level)) = queue.pop_front() {
                    if visited >= 80 || sw.elapsed() >= Duration::from_millis(65) {
                        break;
                    }
                    visited += 1;
                    let Ok(snap) = el.read_cached() else {
                        continue;
                    };
                    if level > 0 && !snap.is_offscreen && !snap.is_password {
                        if dialog_text.is_none()
                            && snap.control_type_id == CT_TEXT
                            && !snap.name.trim().is_empty()
                        {
                            dialog_text = Some(trim_ellipsis(&snap.name, 200));
                        }
                        if controls.len() < 6
                            && snap.is_enabled
                            && is_interactive_control_type(snap.control_type_id)
                        {
                            let anc = self.ancestry_string(&el, &entry);
                            if let Ok(r) = self.add_ref_cached(&entry, &el, &snap, anc) {
                                controls.push(json!({
                                    "ref": r,
                                    "role": snap.role,
                                    "name": trim_ellipsis(&snap.name, 100)
                                }));
                            }
                        }
                    }
                    if level >= 4 {
                        continue;
                    }
                    if let Ok(mut child_opt) = self.uia.first_child_cached(&el) {
                        while let Some(child) = child_opt {
                            if queue.len() + visited >= 80 {
                                break;
                            }
                            queue.push_back((child.clone(), level + 1));
                            child_opt = self.uia.next_sibling_cached(&child).ok().flatten();
                        }
                    }
                }
            }
        }

        let mut map = Map::new();
        map.insert("window_id".to_string(), json!(entry.id));
        map.insert("app".to_string(), json!(process_name(entry.pid)));
        map.insert("pid".to_string(), json!(entry.pid));
        map.insert("title".to_string(), json!(trim_ellipsis(&title, 160)));
        map.insert("class_name".to_string(), json!(cls));
        if let Some(k) = kind {
            map.insert("surface_kind".to_string(), json!(k));
        }
        map.insert("is_modal".to_string(), json!(is_modal));
        map.insert("owned_by_target".to_string(), json!(owned_by_target));
        if let Some(dt) = dialog_text {
            map.insert("dialog_text".to_string(), json!(dt));
        }
        if !controls.is_empty() {
            map.insert("controls".to_string(), Value::Array(controls));
        }
        Some(Value::Object(map))
    }

    pub fn observe(
        &mut self,
        args: &Value,
        find: bool,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<Value> {
        let root_ref = arg_text(args, "root_ref", 120)?;
        let root_entry: Option<ElementEntry> = match root_ref.as_deref() {
            Some(rr) => Some(self.resolve_ref(Some(rr), true, "not_sent")?),
            None => None,
        };
        let requested_win_id = arg_text(args, "window_id", 120)?;
        let win_id = requested_win_id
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
        if is_iconic(window.handle) {
            return Err(AgyError::new(
                "WINDOW_MINIMIZED",
                "Restore the window with desktop_act focus_window before observing.",
            ));
        }

        let mut root_children_preloaded = false;
        let root = if let Some(ref re) = root_entry {
            match re.element.build_children_cache(&self.uia) {
                Ok(el) => {
                    root_children_preloaded = true;
                    el
                }
                Err(_) => re
                    .element
                    .build_updated_cache(&self.uia)
                    .map_err(|e| e.into_agy_error("not_sent"))?,
            }
        } else {
            match self.uia.from_handle_children_cached(window.handle) {
                Ok(el) => {
                    root_children_preloaded = true;
                    el
                }
                Err(_) => self
                    .uia
                    .from_handle_cached(window.handle)
                    .map_err(|e| e.into_agy_error("not_sent"))?,
            }
        };
        let root_chain = root_entry
            .as_ref()
            .and_then(|re| self.ancestry_chain_from(&re.element, &window));

        let depth = arg_number(args, "depth", if find { 12 } else { 3 }, 1, 50)? as usize;
        let limit = arg_number(args, "limit", if find { 12 } else { 40 }, 1, 80)? as usize;
        let role = arg_text(args, "role", 40)?.map(|r| normalize_role(&r));
        let name = arg_text(args, "name", 300)?;
        let exact = arg_flag(args, "exact", true)?;
        let interactive_only = arg_flag(args, "interactive_only", !find)?;
        let include_bounds = arg_flag(args, "include_bounds", false)?;
        let want_tree = !find && arg_text(args, "format", 40)?.as_deref() == Some("tree");

        let exact_cap = if exact { "True" } else { "False" };
        let inter_cap = if interactive_only { "True" } else { "False" };
        let bounds_cap = if include_bounds { "True" } else { "False" };
        let scope = format!(
            "{}|{}|{depth}|{limit}|{}|{}|{exact_cap}|{inter_cap}|{bounds_cap}",
            if find { "find" } else { "observe" },
            root_ref.as_deref().unwrap_or("window"),
            role.as_deref().unwrap_or(""),
            name.as_deref().unwrap_or("")
        );

        let mut items: Vec<UiItem> = Vec::new();
        let mut item_indents: Option<HashMap<String, usize>> = if want_tree {
            Some(HashMap::new())
        } else {
            None
        };
        let mut visited = 0usize;
        let mut matches_count = 0usize;
        let mut client_controls_count = 0usize;
        let pick = if find {
            arg_text(args, "pick", 40)?.unwrap_or_else(|| "all".to_string())
        } else {
            "all".to_string()
        };
        let ranked_find = find && pick == "all";
        let folded_name = if !exact {
            name.as_deref().map(fold_search_text)
        } else {
            None
        };

        #[allow(clippy::type_complexity)]
        let mut ranked_buffer: Option<
            Vec<(
                UiaElem,
                CachedSnapshot,
                String,
                bool,
                Option<Rc<AncestryNode>>,
                usize,
                i32,
            )>,
        > = if ranked_find { Some(Vec::new()) } else { None };

        let requested_index = arg_number(args, "index", 0, 0, 699)? as usize;
        let mut complete = true;
        let stopwatch = Instant::now();
        let budget_ms = arg_number(args, "budget_ms", 2500, 200, 5000)? as u64;

        type ObserveQueueItem = (UiaElem, usize, usize, String, Option<Rc<AncestryNode>>);
        let mut queue: VecDeque<ObserveQueueItem> = VecDeque::new();
        queue.push_back((root, 0, 0, String::new(), root_chain));

        while let Some((element, level, indent, context, mut chain)) = queue.pop_front() {
            if visited >= 700 || stopwatch.elapsed() > Duration::from_millis(budget_ms) {
                complete = false;
                break;
            }
            visited += 1;
            let snap = match element.read_cached() {
                Ok(s) => s,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            let element_role = snap.role;
            let element_name = &snap.name;
            let is_interactive = is_interactive_control_type(snap.control_type_id);

            if level > 0 && !find {
                let auto_id = snap.automation_id.as_str();
                let is_system_chrome = matches!(
                    auto_id,
                    "TitleBar" | "Minimize" | "Maximize" | "Restore" | "Close" | "SystemMenuBar"
                ) || matches!(element_role, "titlebar" | "menubar")
                    || context.ends_with("/ System")
                    || context == "System";
                if !is_system_chrome
                    && (is_interactive
                        || snap.control_type_id == CT_DOCUMENT
                        || (snap.control_type_id == CT_TEXT && !element_name.trim().is_empty()))
                {
                    client_controls_count += 1;
                }
            }

            let role_matches = role.as_deref().is_none_or(|r| element_role == r);
            let name_matches = match name.as_deref() {
                None => true,
                Some(n) => {
                    if exact {
                        eq_ignore_case(element_name, n)
                    } else {
                        matches_loose(element_name, n)
                    }
                }
            };

            // Batch-fetch direct ControlView children with all 10 cached properties in one COM RPC
            // when expanding (`level < depth`), falling back to `first_child_cached` + `next_sibling_cached`
            // for legacy proxies. At `level >= depth` we only check `first_child_cached` to set `more`.
            let (batched_children, has_children) = if level < depth {
                let batch_res = if level == 0 && root_children_preloaded {
                    element.cached_children()
                } else {
                    element
                        .build_children_cache(&self.uia)
                        .and_then(|el| el.cached_children())
                };
                match batch_res {
                    Ok(kids) => {
                        let any = !kids.is_empty();
                        (Some(kids), any)
                    }
                    Err(crate::uia::UiaError::ElementNotAvailable) => {
                        complete = false;
                        continue;
                    }
                    Err(_) => (None, false),
                }
            } else {
                (None, false)
            };

            let fallback_first_child = if batched_children.is_none() {
                match self.uia.first_child_cached(&element) {
                    Ok(c) => c,
                    Err(_) => {
                        complete = false;
                        continue;
                    }
                }
            } else {
                None
            };
            let any_child = if batched_children.is_some() {
                has_children
            } else {
                fallback_first_child.is_some()
            };
            let more = any_child && level >= depth;

            let extra_ok = if find {
                match extra_filters(&element, args, exact, &mut complete) {
                    Ok(ok) => ok,
                    Err(e) if matches!(e.code.as_str(), "STALE_REF" | "PERMISSION_DENIED") => {
                        complete = false;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            } else {
                true
            };

            let include = role_matches
                && name_matches
                && extra_ok
                && (!interactive_only || is_interactive || more || level == 0);
            let mut emitted_node = false;

            if include {
                let match_index = matches_count;
                matches_count += 1;
                let selected = match pick.as_str() {
                    "count" => false,
                    "first" => match_index == 0,
                    "nth" => match_index == requested_index,
                    _ => true,
                };
                if pick == "last" {
                    items.clear();
                }
                if selected {
                    let resolved_chain = if level == 0 && root_entry.is_none() {
                        if chain.is_none() {
                            chain = self.ancestry_chain_from(&element, &window);
                        }
                        chain.clone()
                    } else {
                        chain.clone()
                    };

                    if let Some(ref mut buf) = ranked_buffer {
                        if buf.len() < 256 {
                            let visible = !snap.is_offscreen && !snap.bounding_rect.is_empty();
                            let mut score = (if visible { 1000 } else { 0 })
                                + (if snap.is_enabled { 500 } else { 0 })
                                + (if is_interactive { 250 } else { 0 });
                            if let Some(ref qname) = name {
                                if eq_ignore_case(element_name, qname) {
                                    score += 120;
                                } else if folded_name
                                    .as_deref()
                                    .is_some_and(|fnm| fold_search_text(element_name) == fnm)
                                {
                                    score += 90;
                                } else if starts_with_ignore_case(element_name, qname)
                                    || folded_name.as_deref().is_some_and(|fnm| {
                                        !fnm.is_empty()
                                            && fold_search_text(element_name).starts_with(fnm)
                                    })
                                {
                                    score += 60;
                                } else if contains_ignore_case(element_name, qname) {
                                    score += 30;
                                } else {
                                    score += 10;
                                }
                            }
                            buf.push((
                                element.clone(),
                                snap.clone(),
                                context.clone(),
                                more,
                                resolved_chain,
                                match_index,
                                score,
                            ));
                        } else {
                            complete = false;
                        }
                    } else {
                        if items.len() == limit {
                            complete = false;
                            break;
                        }
                        match self.add_ref_cached(
                            &window,
                            &element,
                            &snap,
                            format_ancestry_chain(resolved_chain.as_ref()),
                        ) {
                            Ok(r) => {
                                let ui_item = self.read_item(
                                    r,
                                    &element,
                                    &snap,
                                    &context,
                                    more,
                                    &window,
                                    include_bounds,
                                );
                                if let Some(ref mut ind_map) = item_indents {
                                    ind_map.insert(ui_item.reference.clone(), indent);
                                }
                                items.push(ui_item);
                                emitted_node = true;
                            }
                            Err(e)
                                if matches!(e.code.as_str(), "STALE_REF" | "PERMISSION_DENIED") =>
                            {
                                complete = false;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
            }

            if level >= depth {
                if any_child {
                    complete = false;
                }
                continue;
            }

            let next_context = if element_name.trim().is_empty() || level == 0 {
                context
            } else if context.is_empty() {
                trim_ellipsis(element_name, 200)
            } else {
                trim_ellipsis(&format!("{context} / {element_name}"), 200)
            };
            let next_indent = if emitted_node {
                (indent + 1).min(16)
            } else {
                indent
            };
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
                let base = if level == 0 && root_entry.is_none() && chain.is_none() {
                    self.ancestry_chain_from(&element, &window)
                } else {
                    chain
                };
                Some(Rc::new(AncestryNode {
                    part: self_part,
                    next: base,
                }))
            };

            // Prune empty offscreen wrapper containers that cannot affect interactive observation.
            let prune_empty_wrapper = (!find || interactive_only)
                && level > 1
                && snap.is_offscreen
                && snap.bounding_rect.is_empty()
                && element_name.trim().is_empty()
                && matches!(element_role, "group" | "pane" | "custom");
            if prune_empty_wrapper {
                continue;
            }

            if let Some(kids) = batched_children {
                for child in kids {
                    if queue.len() + visited >= 700
                        || stopwatch.elapsed() > Duration::from_millis(budget_ms)
                    {
                        complete = false;
                        break;
                    }
                    queue.push_back((
                        child,
                        level + 1,
                        next_indent,
                        next_context.clone(),
                        child_chain.clone(),
                    ));
                }
            } else {
                let mut child_opt = fallback_first_child;
                while let Some(child) = child_opt {
                    if queue.len() + visited >= 700
                        || stopwatch.elapsed() > Duration::from_millis(budget_ms)
                    {
                        complete = false;
                        break;
                    }
                    queue.push_back((
                        child.clone(),
                        level + 1,
                        next_indent,
                        next_context.clone(),
                        child_chain.clone(),
                    ));
                    match self.uia.next_sibling_cached(&child) {
                        Ok(next) => child_opt = next,
                        Err(_) => {
                            complete = false;
                            break;
                        }
                    }
                }
            }
        }

        if let Some(mut buf) = ranked_buffer {
            if buf.len() > limit {
                complete = false;
            }
            buf.sort_by(|a, b| b.6.cmp(&a.6).then_with(|| a.5.cmp(&b.5)));
            for (el, snap, ctx, more, chain, _, _) in buf.into_iter().take(limit) {
                if let Ok(r) =
                    self.add_ref_cached(&window, &el, &snap, format_ancestry_chain(chain.as_ref()))
                {
                    items.push(self.read_item(r, &el, &snap, &ctx, more, &window, include_bounds));
                }
            }
        }

        if find && pick == "last" && !complete {
            items.clear();
        }

        let mut owned_popup: Option<Value> = None;
        let mut popup_tree_block: Option<String> = None;
        if want_tree && root_entry.is_none() {
            let popup_hwnd = self.find_active_modal_or_owned_popup(&window, hooks);
            if popup_hwnd != 0 && popup_hwnd != window.handle {
                owned_popup = self.summarize_popup_window(popup_hwnd, Some(&window), true, hooks);
                if let Some(ref pop) = owned_popup {
                    popup_tree_block = Some(format_owned_popup_tree(pop));
                }
            }
        }

        let seq = self.next_seq();
        let snapshot = format!("s-{}-{seq}", self.epoch);
        let since = arg_text(args, "since", 120)?;

        if !find {
            if let Some(ref since_key) = since {
                if let Some(previous) = self.observations.get(since_key).cloned() {
                    let valid_baseline = previous.window_id == window.id
                        && previous.scope == scope
                        && previous.complete
                        && complete
                        && Instant::now().duration_since(previous.created) < OBSERVATION_LIFETIME;

                    if valid_baseline {
                        let mut old_items_by_rid: HashMap<String, UiItem> = HashMap::new();
                        let mut new_items_by_rid: HashMap<String, UiItem> = HashMap::new();
                        let mut duplicate_keys = false;

                        for old_item in &previous.items {
                            let Some(entry) = self.references.get(&old_item.reference) else {
                                duplicate_keys = true;
                                break;
                            };
                            if old_items_by_rid
                                .insert(entry.runtime_id.clone(), old_item.clone())
                                .is_some()
                            {
                                duplicate_keys = true;
                                break;
                            }
                        }
                        if !duplicate_keys {
                            for new_item in &items {
                                let Some(entry) = self.references.get(&new_item.reference) else {
                                    duplicate_keys = true;
                                    break;
                                };
                                if new_items_by_rid
                                    .insert(entry.runtime_id.clone(), new_item.clone())
                                    .is_some()
                                {
                                    duplicate_keys = true;
                                    break;
                                }
                            }
                        }

                        if duplicate_keys {
                            self.insert_observation(
                                snapshot.clone(),
                                Observation {
                                    window_id: window.id.clone(),
                                    scope,
                                    complete,
                                    items: items.clone(),
                                    created: Instant::now(),
                                },
                            );
                            return Ok(build_observe_response(
                                &snapshot,
                                &window.id,
                                "full",
                                None,
                                complete,
                                &items,
                                want_tree.then(|| {
                                    format_ui_tree(
                                        &items,
                                        item_indents.as_ref(),
                                        popup_tree_block.as_deref(),
                                    )
                                }),
                                owned_popup,
                                None,
                                None,
                                visited,
                                None,
                                None,
                                None,
                                None,
                                Some("Duplicate or expired control identities detected; replace the previous observation."),
                            ));
                        }

                        let old_order: Vec<String> = previous
                            .items
                            .iter()
                            .filter_map(|it| {
                                let rid = &self.references.get(&it.reference)?.runtime_id;
                                new_items_by_rid.contains_key(rid).then(|| rid.clone())
                            })
                            .collect();
                        let new_order: Vec<String> = items
                            .iter()
                            .filter_map(|it| {
                                let rid = &self.references.get(&it.reference)?.runtime_id;
                                old_items_by_rid.contains_key(rid).then(|| rid.clone())
                            })
                            .collect();

                        if old_order != new_order {
                            self.insert_observation(
                                snapshot.clone(),
                                Observation {
                                    window_id: window.id.clone(),
                                    scope,
                                    complete,
                                    items: items.clone(),
                                    created: Instant::now(),
                                },
                            );
                            return Ok(build_observe_response(
                                &snapshot,
                                &window.id,
                                "full",
                                None,
                                complete,
                                &items,
                                want_tree.then(|| {
                                    format_ui_tree(
                                        &items,
                                        item_indents.as_ref(),
                                        popup_tree_block.as_deref(),
                                    )
                                }),
                                owned_popup,
                                None,
                                None,
                                visited,
                                None,
                                None,
                                None,
                                None,
                                Some("Control order changed; replace the previous observation."),
                            ));
                        }

                        let mut changed: Vec<UiItem> = Vec::new();
                        let mut unchanged_indices: Vec<(usize, String, String)> = Vec::new();
                        let mut changed_keys: HashSet<String> = HashSet::new();

                        for (idx, item) in items.iter().enumerate() {
                            let rid = self.references[&item.reference].runtime_id.clone();
                            match old_items_by_rid.get(&rid) {
                                Some(old) if item.without_ref() == old.without_ref() => {
                                    unchanged_indices.push((
                                        idx,
                                        item.reference.clone(),
                                        old.reference.clone(),
                                    ));
                                }
                                _ => {
                                    changed_keys.insert(rid);
                                    changed.push(item.clone());
                                }
                            }
                        }

                        let unchanged_count = unchanged_indices.len();
                        for (idx, new_ref, old_ref) in unchanged_indices {
                            if let Some(old_entry) = self.references.get_mut(&old_ref) {
                                old_entry.expires = Instant::now() + REF_LIFETIME;
                            }
                            if let Some(ref mut ind_map) = item_indents {
                                if let Some(saved_indent) = ind_map.remove(&new_ref) {
                                    ind_map.insert(old_ref.clone(), saved_indent);
                                }
                            }
                            items[idx].reference = old_ref;
                            self.references.remove(&new_ref);
                        }

                        let mut removed: Vec<String> = Vec::new();
                        for old_item in &previous.items {
                            let rid = &self.references[&old_item.reference].runtime_id;
                            if !new_items_by_rid.contains_key(rid) || changed_keys.contains(rid) {
                                removed.push(old_item.reference.clone());
                            }
                        }

                        self.insert_observation(
                            snapshot.clone(),
                            Observation {
                                window_id: window.id.clone(),
                                scope,
                                complete,
                                items,
                                created: Instant::now(),
                            },
                        );

                        return Ok(build_observe_response(
                            &snapshot,
                            &window.id,
                            "diff",
                            Some(since_key.as_str()),
                            complete,
                            &changed,
                            want_tree.then(|| {
                                format_ui_tree(
                                    &changed,
                                    item_indents.as_ref(),
                                    popup_tree_block.as_deref(),
                                )
                            }),
                            owned_popup,
                            Some(removed),
                            Some(unchanged_count),
                            visited,
                            None,
                            None,
                            None,
                            None,
                            None,
                        ));
                    }
                }
            }
        }

        self.insert_observation(
            snapshot.clone(),
            Observation {
                window_id: window.id.clone(),
                scope,
                complete,
                items: items.clone(),
                created: Instant::now(),
            },
        );

        let mut uia_blind = None;
        let mut uia_blind_hint = None;
        if !find
            && root_entry.is_none()
            && complete
            && depth >= 3
            && limit >= 10
            && client_controls_count == 0
            && visited <= 12
        {
            if let Some(wr) = window_rect(window.handle) {
                if wr.width() >= 200 && wr.height() >= 150 {
                    uia_blind = Some(true);
                    uia_blind_hint = Some("Window exposes no client UIA controls (canvas/DirectX/custom UI). Use desktop_read { operation: 'ocr', window_id }, desktop_act { action: 'click_ocr', window_id, text }, or desktop_capture { window_id, annotate: true, include_ocr: true }.");
                }
            }
        }

        let needs_narrowing = find && (!complete || (pick != "count" && items.len() != 1));
        let diff_reset = since.as_ref().map(|_| {
            "Baseline missing, incomplete, expired, or scope changed; use this full result."
        });

        Ok(build_observe_response(
            &snapshot,
            &window.id,
            "full",
            None,
            complete,
            &items,
            want_tree.then(|| {
                format_ui_tree(&items, item_indents.as_ref(), popup_tree_block.as_deref())
            }),
            owned_popup,
            None,
            None,
            visited,
            uia_blind,
            uia_blind_hint,
            find.then_some(matches_count),
            Some(needs_narrowing),
            diff_reset,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn build_observe_response(
    snapshot: &str,
    window_id: &str,
    mode: &str,
    base_snapshot: Option<&str>,
    complete: bool,
    items: &[UiItem],
    tree: Option<String>,
    owned_popup: Option<Value>,
    removed: Option<Vec<String>>,
    unchanged: Option<usize>,
    visited: usize,
    uia_blind: Option<bool>,
    uia_blind_hint: Option<&str>,
    match_count: Option<usize>,
    needs_narrowing: Option<bool>,
    diff_reset: Option<&str>,
) -> Value {
    let mut map = Map::new();
    map.insert("snapshot".to_string(), json!(snapshot));
    map.insert("window_id".to_string(), json!(window_id));
    map.insert("mode".to_string(), json!(mode));
    if let Some(bs) = base_snapshot {
        map.insert("base_snapshot".to_string(), json!(bs));
    }
    map.insert("complete".to_string(), json!(complete));
    map.insert(
        "items".to_string(),
        serde_json::to_value(items).unwrap_or_else(|_| json!([])),
    );
    if let Some(t) = tree {
        map.insert("tree".to_string(), json!(t));
    }
    if let Some(pop) = owned_popup {
        map.insert("owned_popup".to_string(), pop);
    }
    if let Some(ref rem) = removed {
        map.insert("removed".to_string(), json!(rem));
    }
    if let Some(unch) = unchanged {
        map.insert("unchanged".to_string(), json!(unch));
    }
    map.insert("visited".to_string(), json!(visited));
    if let Some(ub) = uia_blind {
        map.insert("uia_blind".to_string(), json!(ub));
    }
    if let Some(ubh) = uia_blind_hint {
        map.insert("uia_blind_hint".to_string(), json!(ubh));
    }
    if let Some(mc) = match_count {
        map.insert("match_count".to_string(), json!(mc));
    }
    if let Some(nn) = needs_narrowing {
        map.insert("needs_narrowing".to_string(), json!(nn));
    }
    if let Some(dr) = diff_reset {
        map.insert("diff_reset".to_string(), json!(dr));
    }
    Value::Object(map)
}

pub fn format_ui_tree(
    items: &[UiItem],
    indents: Option<&HashMap<String, usize>>,
    popup_block: Option<&str>,
) -> String {
    let mut sb = String::new();
    for item in items {
        let depth = indents
            .and_then(|m| m.get(&item.reference).copied())
            .unwrap_or(0);
        if !sb.is_empty() {
            sb.push('\n');
        }
        for _ in 0..(depth * 2) {
            sb.push(' ');
        }
        sb.push('[');
        sb.push_str(&item.reference);
        sb.push_str("] ");
        sb.push_str(&item.role);
        if !item.name.is_empty() {
            let clean = item.name.replace(['\r', '\n'], " ");
            sb.push_str(" \"");
            sb.push_str(&clean);
            sb.push('"');
        }
        if let Some(ref val) = item.value {
            let clean = trim_ellipsis(&val.replace(['\r', '\n'], " "), 80);
            sb.push_str(" val=\"");
            sb.push_str(&clean);
            sb.push('"');
        }
        if depth <= 1 {
            if let Some(ref ctx) = item.context {
                if !ctx.is_empty() {
                    sb.push_str(" in \"");
                    sb.push_str(&trim_ellipsis(ctx, 60));
                    sb.push('"');
                }
            }
        }
        let mut flags: Vec<String> = Vec::new();
        if item.enabled == Some(false) {
            flags.push("disabled".to_string());
        }
        if item.checked == Some(true) {
            flags.push("checked".to_string());
        } else if item.checked == Some(false) {
            flags.push("unchecked".to_string());
        }
        if item.selected == Some(true) {
            flags.push("selected".to_string());
        }
        if let Some(ref exp) = item.expanded {
            if !exp.is_empty() {
                flags.push(format!("expanded={exp}"));
            }
        }
        if item.offscreen == Some(true) {
            flags.push("offscreen".to_string());
        }
        if item.password == Some(true) {
            flags.push("password".to_string());
        }
        if item.more == Some(true) {
            flags.push("more".to_string());
        }
        if !flags.is_empty() {
            sb.push_str(" [");
            sb.push_str(&flags.join(", "));
            sb.push(']');
        }
    }
    if let Some(pb) = popup_block {
        if !pb.is_empty() {
            if !sb.is_empty() {
                sb.push('\n');
            }
            sb.push_str(pb);
        }
    }
    sb
}

pub fn format_owned_popup_tree(popup: &Value) -> String {
    let win_id = popup
        .get("window_id")
        .and_then(Value::as_str)
        .unwrap_or("popup");
    let title = popup.get("title").and_then(Value::as_str).unwrap_or("");
    let kind = popup
        .get("surface_kind")
        .and_then(Value::as_str)
        .unwrap_or("popup");
    let modal = if popup.get("is_modal").and_then(Value::as_bool) == Some(true) {
        " [modal]"
    } else {
        ""
    };
    let mut sb = format!("[owned_{kind} {win_id}] \"{title}\"{modal}");
    if let Some(dt) = popup.get("dialog_text").and_then(Value::as_str) {
        if !dt.is_empty() {
            let clean = dt.replace(['\r', '\n'], " ");
            sb.push_str(&format!("\n  text \"{clean}\""));
        }
    }
    if let Some(ctrls) = popup.get("controls").and_then(Value::as_array) {
        for c in ctrls {
            let r = c.get("ref").and_then(Value::as_str).unwrap_or("");
            let role = c.get("role").and_then(Value::as_str).unwrap_or("");
            let name = c.get("name").and_then(Value::as_str).unwrap_or("");
            sb.push_str(&format!("\n  [{r}] {role} \"{name}\""));
        }
    }
    sb
}
