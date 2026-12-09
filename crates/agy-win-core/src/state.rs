use crate::args::{new_epoch, trim_ellipsis};
use crate::clipboard::ClipboardSnapshot;
use crate::events::ActiveWatch;
use crate::filters::{eq_ignore_case, matches_loose, OcrPhraseItem, OcrWordItem};
use crate::native::{
    enumerate_win32_top_windows, is_iconic, is_window, process_started_ticks, window_rect,
    window_thread_pid, InputLease, WinRect,
};
use crate::uia::{stale_ref_role_name, CachedSnapshot, UiaContext, UiaElem};
use agy_protocol::{AgyError, AgyResult, VisionHooks};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
};

pub const REF_LIFETIME: Duration = Duration::from_secs(120);
pub const OBSERVATION_LIFETIME: Duration = Duration::from_secs(30);
pub const CAPTURE_LIFETIME: Duration = Duration::from_secs(10);
pub const WATCH_LIFETIME: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct WindowEntry {
    pub id: String,
    pub handle: isize,
    pub pid: u32,
    pub started: i64,
}

#[derive(Clone)]
pub struct ElementEntry {
    pub reference: String,
    pub window: WindowEntry,
    pub element: UiaElem,
    pub runtime_id: String,
    pub element_pid: u32,
    pub element_started: i64,
    pub control_type_id: i32,
    pub name: String,
    pub automation_id: String,
    pub ancestry: String,
    pub expires: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiItem {
    #[serde(rename = "ref")]
    pub reference: String,
    pub role: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offscreen: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expanded: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<ItemBounds>,
}

impl UiItem {
    pub fn without_ref(&self) -> Self {
        let mut copy = self.clone();
        copy.reference.clear();
        copy
    }
}

#[derive(Debug, Clone)]
pub struct Observation {
    pub window_id: String,
    pub scope: String,
    pub complete: bool,
    pub items: Vec<UiItem>,
    pub created: Instant,
}

#[derive(Debug, Clone)]
pub struct MarkEntry {
    pub mark: i32,
    pub screen_x: i32,
    pub screen_y: i32,
    pub screen_bounds: WinRect,
    pub reference: String,
    pub role: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct OcrScanCache {
    pub text: String,
    pub language: String,
    pub phrases: Vec<OcrPhraseItem>,
    pub words: Vec<OcrWordItem>,
}

#[derive(Debug, Clone)]
pub struct CaptureEntry {
    pub window: Option<WindowEntry>,
    pub rect: WinRect,
    pub image_width: i32,
    pub image_height: i32,
    pub created: Instant,
    pub display_id: Option<String>,
    pub window_bounds: Option<HashMap<String, WinRect>>,
    pub marks: Option<Vec<MarkEntry>>,
    pub ocr_scan: Option<OcrScanCache>,
}

pub struct TextReaderState {
    pub reference: String,
    pub direction: String,
    pub pending: String,
    pub previous: Vec<String>,
    pub needs_scroll: bool,
    pub boundary: bool,
    pub partial: bool,
    pub expires: Instant,
}

#[derive(Clone)]
pub struct AncestryNode {
    pub part: String,
    pub next: Option<Rc<AncestryNode>>,
}

pub fn format_ancestry_chain(mut chain: Option<&Rc<AncestryNode>>) -> String {
    let mut parts = Vec::new();
    while let Some(node) = chain {
        if parts.len() >= 64 {
            break;
        }
        parts.push(node.part.as_str());
        chain = node.next.as_ref();
    }
    parts.join("|")
}

#[derive(Debug, Clone)]
pub struct CursorProfileMeta {
    pub size: i32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub pointer_hotspot_x: i32,
    pub pointer_hotspot_y: i32,
    pub travel_ms: i32,
    pub travel_min_ms: Option<i32>,
    pub travel_max_ms: Option<i32>,
    pub pause_ms: i32,
}

impl Default for CursorProfileMeta {
    fn default() -> Self {
        Self {
            size: 26,
            hotspot_x: 0,
            hotspot_y: 0,
            pointer_hotspot_x: 0,
            pointer_hotspot_y: 0,
            travel_ms: 120,
            travel_min_ms: None,
            travel_max_ms: None,
            pause_ms: 0,
        }
    }
}

pub struct SessionSnapshot {
    pub windows: HashMap<String, WindowEntry>,
    pub references: HashMap<String, ElementEntry>,
    pub observations: HashMap<String, Observation>,
    pub observation_order: VecDeque<String>,
    pub captures: HashMap<String, CaptureEntry>,
    pub capture_order: VecDeque<String>,
    pub window_geometry: HashMap<String, WinRect>,
    pub clipboard_snapshots: HashMap<String, ClipboardSnapshot>,
    pub cursor_profiles: HashMap<String, CursorProfileMeta>,
    pub cursor_agent: String,
    pub cursor_require_agent: bool,
}

pub struct WorkflowLeaseState {
    pub _lease: InputLease,
    pub token: String,
    pub deadline: Instant,
    pub presentation_token: Option<String>,
}

pub struct DesktopEngine {
    pub uia: UiaContext,
    pub cmd_hwnd: HWND,
    pub epoch: String,
    pub sequence: u64,
    pub current_session: String,
    pub sessions: HashMap<String, SessionSnapshot>,
    pub windows: HashMap<String, WindowEntry>,
    pub references: HashMap<String, ElementEntry>,
    pub observations: HashMap<String, Observation>,
    pub observation_order: VecDeque<String>,
    pub captures: HashMap<String, CaptureEntry>,
    pub capture_order: VecDeque<String>,
    pub window_geometry: HashMap<String, WinRect>,
    pub process_start_cache: HashMap<u32, (i64, Instant)>,
    pub readers: HashMap<String, TextReaderState>,
    pub watches: HashMap<String, ActiveWatch>,
    pub clipboard_snapshots: HashMap<String, ClipboardSnapshot>,
    pub notification_identities: HashMap<String, String>,
    pub cursor_profiles: HashMap<String, CursorProfileMeta>,
    pub cursor_agent: String,
    pub cursor_require_agent: bool,
    pub workflow_lease: Option<WorkflowLeaseState>,
    pub allow_current_desktop_for_testing: bool,
}

impl DesktopEngine {
    pub fn new(uia: UiaContext, cmd_hwnd: HWND) -> Self {
        Self {
            uia,
            cmd_hwnd,
            epoch: new_epoch(),
            sequence: 0,
            current_session: "default".to_string(),
            sessions: HashMap::new(),
            windows: HashMap::new(),
            references: HashMap::new(),
            observations: HashMap::new(),
            observation_order: VecDeque::new(),
            captures: HashMap::new(),
            capture_order: VecDeque::new(),
            window_geometry: HashMap::new(),
            process_start_cache: HashMap::new(),
            readers: HashMap::new(),
            watches: HashMap::new(),
            clipboard_snapshots: HashMap::new(),
            notification_identities: HashMap::new(),
            cursor_profiles: HashMap::new(),
            cursor_agent: "default".to_string(),
            cursor_require_agent: false,
            workflow_lease: None,
            allow_current_desktop_for_testing: false,
        }
    }

    pub fn next_seq(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    pub fn pump_sta_messages(&self) {
        let mut msg = MSG::default();
        // SAFETY: Drains pending Win32/COM STA messages on the owning STA thread.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    pub fn check_stop(&self, hooks: &dyn VisionHooks) -> AgyResult<()> {
        self.pump_sta_messages();
        if hooks.is_user_stopped() {
            return Err(AgyError::with_details(
                "USER_STOPPED",
                "Control was stopped with Escape. Inspect the UI; resume only after a new explicit user instruction.",
                json!({
                    "delivery": "unknown",
                    "stop_reason": "escape",
                    "resume": "desktop_system control_resume"
                }),
            ));
        }
        Ok(())
    }

    pub fn delay_ms(&self, ms: u64, hooks: &dyn VisionHooks) -> AgyResult<()> {
        if ms == 0 {
            return self.check_stop(hooks);
        }
        let start = Instant::now();
        let total = Duration::from_millis(ms);
        while start.elapsed() < total {
            self.check_stop(hooks)?;
            let rem = total.saturating_sub(start.elapsed());
            let slice = rem.min(Duration::from_millis(15));
            if !slice.is_zero() {
                thread::sleep(slice);
            }
        }
        self.check_stop(hooks)
    }

    pub fn delay_ms_unchecked(&self, ms: u64) {
        let start = Instant::now();
        let total = Duration::from_millis(ms);
        while start.elapsed() < total {
            self.pump_sta_messages();
            let rem = total.saturating_sub(start.elapsed());
            let slice = rem.min(Duration::from_millis(15));
            if !slice.is_zero() {
                thread::sleep(slice);
            }
        }
        self.pump_sta_messages();
    }

    pub fn owns_overlay_hwnd(&self, hwnd: isize, hooks: &dyn VisionHooks) -> bool {
        if hwnd == 0 {
            return false;
        }
        if hwnd == self.cmd_hwnd.0 as isize {
            return true;
        }
        hooks.owns_overlay_window(hwnd)
    }

    pub fn enumerate_all_windows(&self, hooks: &dyn VisionHooks) -> Vec<isize> {
        let mut list = enumerate_win32_top_windows();
        let mut seen: HashSet<isize> = list.iter().copied().collect();
        if let Ok(root) = self.uia.root_element() {
            if let Ok(children) = root.find_all_children(&self.uia) {
                for child in children.into_iter().take(100) {
                    if let Ok(hwnd) = child.native_window_handle() {
                        if hwnd != 0 && is_window(hwnd) && seen.insert(hwnd) {
                            list.push(hwnd);
                        }
                    }
                }
            }
        }
        list.retain(|&h| !self.owns_overlay_hwnd(h, hooks));
        list
    }

    pub fn prune(&mut self) {
        let now = Instant::now();

        let expired_watches: Vec<String> = self
            .watches
            .iter()
            .filter(|(_, w)| now.duration_since(w.created) > WATCH_LIFETIME)
            .map(|(k, _)| k.clone())
            .collect();
        for token in expired_watches {
            if let Some(mut w) = self.watches.remove(&token) {
                w.stop_and_cleanup();
            }
        }

        self.references.retain(|_, v| v.expires > now);

        let expired_obs: Vec<String> = self
            .observations
            .iter()
            .filter(|(_, v)| now.duration_since(v.created) > OBSERVATION_LIFETIME)
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired_obs {
            self.observations.remove(&k);
            self.observation_order.retain(|x| x != &k);
        }

        let expired_caps: Vec<String> = self
            .captures
            .iter()
            .filter(|(_, v)| now.duration_since(v.created) > CAPTURE_LIFETIME)
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired_caps {
            self.captures.remove(&k);
            self.window_geometry.remove(&k);
            self.capture_order.retain(|x| x != &k);
        }

        if self.references.len() > 4000 {
            self.references.clear();
            self.observations.clear();
            self.observation_order.clear();
        }
        while self.observations.len() > 16 {
            if let Some(oldest) = self.observation_order.pop_front() {
                self.observations.remove(&oldest);
            } else {
                break;
            }
        }
        while self.captures.len() > 8 {
            if let Some(oldest) = self.capture_order.pop_front() {
                self.captures.remove(&oldest);
                self.window_geometry.remove(&oldest);
            } else {
                break;
            }
        }

        self.process_start_cache
            .retain(|_, (_, checked_at)| now.duration_since(*checked_at) < Duration::from_secs(5));
        self.readers.retain(|_, r| r.expires > now);
    }

    pub fn insert_observation(&mut self, key: String, obs: Observation) {
        self.observation_order.retain(|k| k != &key);
        self.observation_order.push_back(key.clone());
        self.observations.insert(key, obs);
    }

    pub fn insert_capture(&mut self, key: String, cap: CaptureEntry, geom: Option<WinRect>) {
        self.capture_order.retain(|k| k != &key);
        self.capture_order.push_back(key.clone());
        self.captures.insert(key.clone(), cap);
        if let Some(g) = geom {
            self.window_geometry.insert(key, g);
        }
    }

    pub fn consume_capture(&mut self, id: &str) {
        self.captures.remove(id);
        self.window_geometry.remove(id);
        self.capture_order.retain(|k| k != id);
    }

    pub fn process_started_cached(&mut self, pid: u32) -> AgyResult<i64> {
        let now = Instant::now();
        if let Some(&(started, checked_at)) = self.process_start_cache.get(&pid) {
            if now.duration_since(checked_at) < Duration::from_secs(5) {
                return Ok(started);
            }
        }
        let started = process_started_ticks(pid)?;
        if self.process_start_cache.len() >= 256 {
            self.process_start_cache.clear();
        }
        self.process_start_cache.insert(pid, (started, now));
        Ok(started)
    }

    pub fn register_window(&mut self, hwnd: isize) -> AgyResult<WindowEntry> {
        let (_, pid) = window_thread_pid(hwnd);
        let started = process_started_ticks(pid)?;
        let id = format!("w-{pid}-{started:x}-{hwnd:x}");
        let entry = WindowEntry {
            id: id.clone(),
            handle: hwnd,
            pid,
            started,
        };
        self.windows.insert(id, entry.clone());
        Ok(entry)
    }

    pub fn get_window(&self, id: Option<&str>) -> AgyResult<WindowEntry> {
        let Some(id_str) = id else {
            return Err(AgyError::new(
                "WINDOW_NOT_FOUND",
                "Choose a window_id returned by desktop_windows in this server session.",
            ));
        };
        let Some(entry) = self.windows.get(id_str).cloned() else {
            return Err(AgyError::new(
                "WINDOW_NOT_FOUND",
                "Choose a window_id returned by desktop_windows in this server session.",
            ));
        };
        if !is_window(entry.handle) {
            return Err(AgyError::new(
                "WINDOW_NOT_FOUND",
                "The window has closed. List windows again.",
            ));
        }
        let (_, pid) = window_thread_pid(entry.handle);
        if pid != entry.pid {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "The window owner changed. List windows again.",
            ));
        }
        let current_started = process_started_ticks(entry.pid).map_err(|_| {
            AgyError::new(
                "WINDOW_CHANGED",
                "The window owner changed. List windows again.",
            )
        })?;
        if current_started != entry.started {
            return Err(AgyError::new(
                "WINDOW_CHANGED",
                "The window owner changed. List windows again.",
            ));
        }
        Ok(entry)
    }

    pub fn valid_window(&self, entry: &WindowEntry) -> bool {
        self.get_window(Some(&entry.id)).is_ok()
    }

    pub fn ancestry_chain_from(
        &self,
        elem: &UiaElem,
        window: &WindowEntry,
    ) -> Option<Rc<AncestryNode>> {
        let mut parts = Vec::new();
        let mut parent = self.uia.parent(elem);
        for _ in 0..64 {
            let Some(p) = parent else { break };
            let rid = p.runtime_id().unwrap_or_default();
            let ct = p.control_type_id().unwrap_or(0);
            let aid = p.automation_id().unwrap_or_default();
            let nm = p.name().unwrap_or_default();
            parts.push(format!("{rid}:{ct}:{aid}:{nm}"));
            if p.native_window_handle().unwrap_or(0) == window.handle {
                break;
            }
            parent = self.uia.parent(&p);
        }
        let mut chain: Option<Rc<AncestryNode>> = None;
        for part in parts.into_iter().rev() {
            chain = Some(Rc::new(AncestryNode { part, next: chain }));
        }
        chain
    }

    pub fn ancestry_string(&self, elem: &UiaElem, window: &WindowEntry) -> String {
        let mut parts = Vec::new();
        let mut parent = self.uia.parent(elem);
        for _ in 0..64 {
            let Some(p) = parent else { break };
            let rid = p.runtime_id().unwrap_or_default();
            let ct = p.control_type_id().unwrap_or(0);
            let aid = p.automation_id().unwrap_or_default();
            let nm = p.name().unwrap_or_default();
            parts.push(format!("{rid}:{ct}:{aid}:{nm}"));
            if p.native_window_handle().unwrap_or(0) == window.handle {
                break;
            }
            parent = self.uia.parent(&p);
        }
        parts.join("|")
    }

    pub fn add_ref(&mut self, window: &WindowEntry, elem: &UiaElem) -> AgyResult<String> {
        let runtime = elem
            .runtime_id()
            .map_err(|e| e.into_agy_error("not_sent"))?;
        let pid = elem
            .process_id()
            .map_err(|e| e.into_agy_error("not_sent"))?;
        let started = process_started_ticks(pid)?;
        let ct = elem
            .control_type_id()
            .map_err(|e| e.into_agy_error("not_sent"))?;
        let name = elem.name().map_err(|e| e.into_agy_error("not_sent"))?;
        let auto_id = elem
            .automation_id()
            .map_err(|e| e.into_agy_error("not_sent"))?;
        let ancestry = self.ancestry_string(elem, window);
        let seq = self.next_seq();
        let reference = format!("@{}:{seq}", self.epoch);
        self.references.insert(
            reference.clone(),
            ElementEntry {
                reference: reference.clone(),
                window: window.clone(),
                element: elem.clone(),
                runtime_id: runtime,
                element_pid: pid,
                element_started: started,
                control_type_id: ct,
                name,
                automation_id: auto_id,
                ancestry,
                expires: Instant::now() + REF_LIFETIME,
            },
        );
        Ok(reference)
    }

    pub fn add_ref_cached(
        &mut self,
        window: &WindowEntry,
        elem: &UiaElem,
        snap: &CachedSnapshot,
        ancestry: String,
    ) -> AgyResult<String> {
        let started = self.process_started_cached(snap.process_id)?;
        let seq = self.next_seq();
        let reference = format!("@{}:{seq}", self.epoch);
        self.references.insert(
            reference.clone(),
            ElementEntry {
                reference: reference.clone(),
                window: window.clone(),
                element: elem.clone(),
                runtime_id: snap.runtime_id.clone(),
                element_pid: snap.process_id,
                element_started: started,
                control_type_id: snap.control_type_id,
                name: snap.name.clone(),
                automation_id: snap.automation_id.clone(),
                ancestry,
                expires: Instant::now() + REF_LIFETIME,
            },
        );
        Ok(reference)
    }

    pub fn read_item_live(
        &self,
        reference: String,
        elem: &UiaElem,
        context: &str,
        more: bool,
        window: &WindowEntry,
        include_bounds: bool,
    ) -> AgyResult<UiItem> {
        let cached = elem
            .build_updated_cache(&self.uia)
            .and_then(|c| c.read_cached())
            .map_err(|e| e.into_agy_error("not_sent"))?;
        Ok(self.read_item(
            reference,
            elem,
            &cached,
            context,
            more,
            window,
            include_bounds,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn read_item(
        &self,
        reference: String,
        elem: &UiaElem,
        snap: &CachedSnapshot,
        context: &str,
        more: bool,
        window: &WindowEntry,
        include_bounds: bool,
    ) -> UiItem {
        let value = if !snap.is_password {
            elem.try_read_value_str().map(|v| trim_ellipsis(&v, 180))
        } else {
            None
        };
        let checked = elem.try_checked_bool();
        let selected = elem.try_selected_bool();
        let expanded = elem.try_expanded_str().map(str::to_string);
        let bounds = if include_bounds {
            window_rect(window.handle).and_then(|wrect| {
                let area = snap.bounding_rect;
                if area.is_empty() {
                    None
                } else {
                    Some(ItemBounds {
                        x: (area.x as i32) - wrect.left,
                        y: (area.y as i32) - wrect.top,
                        width: area.width as i32,
                        height: area.height as i32,
                    })
                }
            })
        } else {
            None
        };

        UiItem {
            reference,
            role: snap.role.to_string(),
            name: trim_ellipsis(&snap.name, 180),
            context: if context.is_empty() {
                None
            } else {
                Some(context.to_string())
            },
            value,
            enabled: if snap.is_enabled { None } else { Some(false) },
            offscreen: if snap.is_offscreen { Some(true) } else { None },
            password: if snap.is_password { Some(true) } else { None },
            checked,
            selected,
            expanded,
            more: if more { Some(true) } else { None },
            bounds,
        }
    }

    pub fn resolve_ref(
        &mut self,
        reference: Option<&str>,
        check_name: bool,
        delivery_on_stale: &str,
    ) -> AgyResult<ElementEntry> {
        let Some(ref_key) = reference else {
            return Err(AgyError::with_details(
                "STALE_REF",
                "Ref is missing or expired. Observe again.",
                json!({ "delivery": delivery_on_stale }),
            ));
        };
        let Some(entry) = self.references.get(ref_key).cloned() else {
            return Err(AgyError::with_details(
                "STALE_REF",
                "Ref is missing or expired. Observe again.",
                json!({ "delivery": delivery_on_stale }),
            ));
        };
        if entry.expires < Instant::now() {
            let details = self.build_stale_ref_details(&entry, "expired", delivery_on_stale);
            return Err(AgyError::with_details(
                "STALE_REF",
                "Ref is missing or expired. Observe again.",
                details,
            ));
        }

        self.get_window(Some(&entry.window.id))?;

        let live_props = (|| -> Result<(u32, i32, String, String, String, String), ()> {
            let pid = entry.element.process_id().map_err(|_| ())?;
            let ct = entry.element.control_type_id().map_err(|_| ())?;
            let aid = entry.element.automation_id().map_err(|_| ())?;
            let nm = entry.element.name().map_err(|_| ())?;
            let rid = entry.element.runtime_id().map_err(|_| ())?;
            let anc = self.ancestry_string(&entry.element, &entry.window);
            Ok((pid, ct, aid, nm, rid, anc))
        })();

        let Ok((cur_pid, cur_type, cur_auto_id, cur_name, cur_runtime, cur_ancestry)) = live_props
        else {
            let details =
                self.build_stale_ref_details(&entry, "element_unavailable", delivery_on_stale);
            return Err(AgyError::with_details(
                "STALE_REF",
                "Element is no longer available. Observe again or use rebind_candidates.",
                details,
            ));
        };

        let cur_started = process_started_ticks(entry.element_pid)?;
        let reason = if cur_pid != entry.element_pid || cur_started != entry.element_started {
            Some("process_changed")
        } else if cur_runtime != entry.runtime_id {
            Some("runtime_id_changed")
        } else if cur_type != entry.control_type_id {
            Some("control_type_changed")
        } else if cur_auto_id != entry.automation_id {
            Some("automation_id_changed")
        } else if cur_ancestry != entry.ancestry {
            Some("ancestry_changed")
        } else if check_name && cur_name != entry.name {
            Some("name_changed")
        } else {
            None
        };

        if let Some(r) = reason {
            let details = self.build_stale_ref_details(&entry, r, delivery_on_stale);
            return Err(AgyError::with_details(
                "STALE_REF",
                "Element identity changed. Observe again or use rebind_candidates.",
                details,
            ));
        }

        Ok(entry)
    }

    pub fn build_stale_ref_details(
        &mut self,
        stale: &ElementEntry,
        reason: &str,
        delivery: &str,
    ) -> Value {
        let candidates = if self.valid_window(&stale.window) && !is_iconic(stale.window.handle) {
            let found = self.find_rebind_candidates(stale, reason);
            if found.is_empty() {
                Value::Null
            } else {
                serde_json::to_value(found).unwrap_or(Value::Null)
            }
        } else {
            Value::Null
        };

        let prev_auto = if stale.automation_id.is_empty() {
            Value::Null
        } else {
            Value::String(stale.automation_id.clone())
        };

        let mut obj = serde_json::Map::new();
        obj.insert("delivery".to_string(), json!(delivery));
        obj.insert("stale_reason".to_string(), json!(reason));
        obj.insert("window_id".to_string(), json!(stale.window.id));
        let mut prev = serde_json::Map::new();
        prev.insert(
            "role".to_string(),
            json!(stale_ref_role_name(stale.control_type_id)),
        );
        prev.insert("name".to_string(), json!(trim_ellipsis(&stale.name, 120)));
        if !prev_auto.is_null() {
            prev.insert("automation_id".to_string(), prev_auto);
        }
        obj.insert("previous".to_string(), Value::Object(prev));
        if !candidates.is_null() {
            obj.insert("rebind_candidates".to_string(), candidates);
        }
        Value::Object(obj)
    }

    pub fn find_rebind_candidates(&mut self, stale: &ElementEntry, reason: &str) -> Vec<UiItem> {
        if matches!(reason, "name_changed" | "ancestry_changed") {
            let ok_fast = !stale.element.is_password().unwrap_or(true)
                && stale.element.control_type_id().ok() == Some(stale.control_type_id)
                && stale.element.runtime_id().ok().as_deref() == Some(stale.runtime_id.as_str());
            if ok_fast {
                if let Ok(fresh_ref) = self.add_ref(&stale.window, &stale.element) {
                    if let Ok(item) = self.read_item_live(
                        fresh_ref,
                        &stale.element,
                        "",
                        false,
                        &stale.window,
                        false,
                    ) {
                        return vec![item];
                    }
                }
            }
        }

        if stale.automation_id.is_empty() && stale.name.is_empty() {
            return Vec::new();
        }
        let Ok(root) = self.uia.from_handle_cached(stale.window.handle) else {
            return Vec::new();
        };

        let sw = Instant::now();
        let mut visited = 0usize;
        type RebindCandidate = (
            UiaElem,
            CachedSnapshot,
            String,
            Option<Rc<AncestryNode>>,
            i32,
        );
        let mut raw_matches: Vec<RebindCandidate> = Vec::new();
        let mut queue: VecDeque<(UiaElem, usize, String, Option<Rc<AncestryNode>>)> =
            VecDeque::new();
        queue.push_back((root, 0, String::new(), None));

        while let Some((el, level, ctx, chain)) = queue.pop_front() {
            if visited >= 250 || sw.elapsed() >= Duration::from_millis(120) {
                break;
            }
            visited += 1;
            let Ok(snap) = el.read_cached() else {
                continue;
            };
            if level > 0 && !snap.is_password && snap.control_type_id == stale.control_type_id {
                let same_auto =
                    !stale.automation_id.is_empty() && snap.automation_id == stale.automation_id;
                let exact_name = !stale.name.is_empty() && eq_ignore_case(&snap.name, &stale.name);
                let loose_name =
                    !exact_name && !stale.name.is_empty() && matches_loose(&snap.name, &stale.name);
                if same_auto || exact_name || loose_name {
                    let score = (if same_auto { 400 } else { 0 })
                        + (if exact_name {
                            200
                        } else if loose_name {
                            80
                        } else {
                            0
                        })
                        + (if !snap.is_offscreen { 100 } else { 0 })
                        + (if snap.is_enabled { 50 } else { 0 });
                    raw_matches.push((el.clone(), snap.clone(), ctx.clone(), chain.clone(), score));
                }
            }
            if level >= 10 {
                continue;
            }
            let next_ctx = if snap.name.trim().is_empty() || level == 0 {
                ctx
            } else if ctx.is_empty() {
                trim_ellipsis(&snap.name, 160)
            } else {
                trim_ellipsis(&format!("{ctx} / {}", snap.name), 160)
            };
            let self_part = format!(
                "{}:{}:{}:{}",
                snap.runtime_id, snap.control_type_id, snap.automation_id, snap.name
            );
            let child_chain = if snap.native_window_handle == stale.window.handle {
                Some(Rc::new(AncestryNode {
                    part: self_part,
                    next: None,
                }))
            } else {
                let base = if level == 0 && chain.is_none() {
                    self.ancestry_chain_from(&el, &stale.window)
                } else {
                    chain
                };
                Some(Rc::new(AncestryNode {
                    part: self_part,
                    next: base,
                }))
            };

            if let Ok(mut child_opt) = self.uia.first_child_cached(&el) {
                while let Some(child) = child_opt {
                    if queue.len() + visited >= 250 || sw.elapsed() >= Duration::from_millis(120) {
                        break;
                    }
                    queue.push_back((
                        child.clone(),
                        level + 1,
                        next_ctx.clone(),
                        child_chain.clone(),
                    ));
                    child_opt = self.uia.next_sibling_cached(&child).ok().flatten();
                }
            }
        }

        raw_matches.sort_by_key(|a| std::cmp::Reverse(a.4));
        let mut results = Vec::new();
        for (el, snap, ctx, chain, _) in raw_matches.into_iter().take(3) {
            if let Ok(r) = self.add_ref_cached(
                &stale.window,
                &el,
                &snap,
                format_ancestry_chain(chain.as_ref()),
            ) {
                results.push(self.read_item(r, &el, &snap, &ctx, false, &stale.window, false));
            }
        }
        results
    }

    pub fn clear_desktop_state(&mut self, hooks: &dyn VisionHooks) {
        self.readers.clear();
        let _ = hooks.control_request("control_end", &json!({ "operation": "control_end" }));
        self.windows.clear();
        self.references.clear();
        self.observations.clear();
        self.observation_order.clear();
        self.captures.clear();
        self.capture_order.clear();
        self.window_geometry.clear();
        self.clipboard_snapshots.clear();
        self.cursor_profiles.clear();
        self.cursor_agent = "default".to_string();
        self.cursor_require_agent = false;
        self.notification_identities.clear();
        self.clear_watches();
    }

    pub fn clear_watches(&mut self) {
        for (_, mut w) in self.watches.drain() {
            w.stop_and_cleanup();
        }
    }
}
