use crate::cdp::{
    read_devtools_active_port_file, CdpConnection, CdpPage, CdpPageCallbacks, ElementInfo,
    FrameRecord, IntBounds, IsolatedBrowserProcess, RectBox, RemoteElementHandle,
};
use crate::extension_hub::{ExtensionHubClient, HubInfo};
use crate::js_snippets::{
    CAPTURE_MARKS_FN, CHECK_ACTIONABLE_FN, CLICK_HITTABILITY_OR_FALLBACK_FN, ELEMENT_CUE_METRICS_FN,
    IFRAME_SNAPSHOT_FN, INTERACTIVE_SELECTOR, LOCATOR_QUERY_FN, NOT_FOUND_CANDIDATES_FN,
    OBSERVE_SETTLE_FN, PAGE_CUE_METRICS_FN, PASTE_VIRTUAL_FN, PROGRAMMATIC_CLICK_FN,
    READ_TEXT_AND_SCROLL_FN, RESOLVE_EDITABLE_FN, SELECT_OPTION_FN, SELECT_TEXT_FN,
    SET_INPUT_VALUE_FN, SNAPSHOT_WALK_FN, STAMP_DISCONNECT_FN, STAMP_INIT_FN, STAMP_READ_FN,
};
use crate::util::{
    agy_app_data_dir, agy_extension_dir, bounded, build_diacritic_regex_pattern,
    find_chrome_executable, find_chrome_profiles_with_extension, fold_ocr, has_any_test_scope,
    is_chrome_profile_dir_name, is_extension_installed_in_chrome_profile, is_test_scope,
    spawn_detached_no_inherit, validate_profile_name, AGY_EXTENSION_ORIGIN, DEFAULT_BANNER_CAPTION,
};
use agy_protocol::{
    annotate_png, browser_url, err_envelope, fit_png, js_math_round, ok_envelope, AgyError,
    AgyResult, HostBridge, SomBounds, SomMark,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::net::TcpStream as StdTcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;
use url::Url;
use uuid::Uuid;

type CreatedTargetSlot = Arc<Mutex<Option<(Arc<CdpConnection>, String)>>>;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PageStamp {
    revision: i64,
    x: i64,
    y: i64,
    width: i64,
    height: i64,
    url: String,
}

#[derive(Debug, Clone)]
struct SavedRef {
    handle: RemoteElementHandle,
    identity: String,
    expires_at_ms: u64,
    revision: u64,
}

#[derive(Debug, Clone)]
struct CaptureMarkEntry {
    x: f64,
    y: f64,
    #[expect(dead_code, reason = "Retained for mark metadata parity")]
    role: String,
    name: String,
    bounds: IntBounds,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OcrPhrase {
    #[serde(default)]
    text: String,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    bounds: Option<IntBounds>,
}

#[derive(Debug, Clone)]
struct SavedCapture {
    state: PageStamp,
    revision: u64,
    width: u32,
    height: u32,
    scale_x: f64,
    scale_y: f64,
    expires_at_ms: u64,
    marks: Option<HashMap<u32, CaptureMarkEntry>>,
    ocr_phrases: Option<Vec<OcrPhrase>>,
}

#[derive(Debug, Clone)]
struct LastSnapshot {
    url: String,
    items: HashMap<String, Value>,
}

struct TabMutState {
    managed: bool,
    claimed_user_tab: bool,
    keep_open: bool,
    initial_url: Option<String>,
    extension_tab_id: Option<i64>,
    refs: HashMap<String, SavedRef>,
    ref_order: Vec<String>,
    captures: HashMap<String, SavedCapture>,
    uncertain_code: Option<String>,
    fresh_read: bool,
    stamp_object_id: Option<String>,
    last_snapshot: Option<LastSnapshot>,
    live: Option<crate::live::Sample>,
    pending_dialog_action: Option<JoinHandle<AgyResult<()>>>,
}

struct TabEntry {
    id: String,
    page: Arc<CdpPage>,
    revision: AtomicU64,
    tab_visible: AtomicBool,
    state: Mutex<TabMutState>,
}

impl TabEntry {
    fn new(id: String, page: Arc<CdpPage>, managed: bool) -> Arc<Self> {
        Arc::new(Self {
            id,
            page,
            revision: AtomicU64::new(0),
            tab_visible: AtomicBool::new(true),
            state: Mutex::new(TabMutState {
                managed,
                claimed_user_tab: false,
                keep_open: false,
                initial_url: None,
                extension_tab_id: None,
                refs: HashMap::new(),
                ref_order: Vec::new(),
                captures: HashMap::new(),
                uncertain_code: None,
                fresh_read: false,
                stamp_object_id: None,
                last_snapshot: None,
                live: None,
                pending_dialog_action: None,
            }),
        })
    }

    fn invalidate_sync(&self) -> Option<String> {
        self.revision.fetch_add(1, Ordering::SeqCst);
        let mut st = self.state.lock().ok()?;
        st.fresh_read = false;
        st.last_snapshot = None;
        st.live = None;
        st.refs.clear();
        st.ref_order.clear();
        st.captures.clear();
        st.stamp_object_id.take()
    }

    async fn invalidate(&self) {
        let old_stamp = self.invalidate_sync();
        self.page.release_ref_group().await;
        if let Some(stamp_oid) = old_stamp {
            let sid = self.page.main_session_id.clone();
            let _ = self
                .page
                .call_on_object_raw(
                    &sid,
                    &stamp_oid,
                    STAMP_DISCONNECT_FN,
                    None,
                    true,
                    false,
                    None,
                    1200,
                )
                .await;
            self.page.release_object(&sid, &stamp_oid).await;
        }
    }
}

#[derive(Debug, Clone)]
enum UserTabCandidate {
    ExtensionTab { chrome_tab_id: i64 },
    CdpTarget { target_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChromeProfileInfo {
    pub dir: String,
    pub name: String,
    pub gaia_name: String,
    pub email: String,
    pub label: String,
    pub is_last_used: bool,
    pub was_active: bool,
    pub extension_installed: bool,
}

#[derive(Clone)]
struct CachedAttachedConn {
    conn: Arc<CdpConnection>,
    endpoint_key: String,
    extension_backed: bool,
    hub_client: Option<ExtensionHubClient>,
    hub_session_token: Option<String>,
    attached_sessions: Arc<Mutex<HashMap<String, String>>>,
}

/// Optional test hook allowing unit tests to inject a custom CDP connector or mock endpoint
/// without touching real Chrome processes.
pub type CustomConnectHook =
    Arc<dyn Fn(&str, bool) -> Result<Arc<CdpConnection>, AgyError> + Send + Sync>;

struct ControllerState {
    conn: Option<Arc<CdpConnection>>,
    isolated_proc: Option<Arc<IsolatedBrowserProcess>>,
    scoped: bool,
    session_id: Option<String>,
    tabs_order: Vec<String>,
    tabs: HashMap<String, Arc<TabEntry>>,
    target_to_tab: HashMap<String, String>,
    interrupted: Option<String>,
    persistent_profile: Option<String>,
    starter_target_id: Option<String>,
    handoff: Option<Value>,
    context_closed: bool,
    headless: bool,
    channel: Option<String>,
    attached: bool,
    connection_mode: String,
    workflow_activity_token: Option<String>,
    workflow_activity_gen: u64,
    presented_tab_id: Option<String>,
    extension_backed: bool,
    hub_client: Option<ExtensionHubClient>,
    hub_session_token: Option<String>,
    attached_sessions: Arc<Mutex<HashMap<String, String>>>,
    cached_attached: Option<CachedAttachedConn>,
    user_candidates: HashMap<String, UserTabCandidate>,
    target_candidate_ids: HashMap<String, String>,
    ext_tab_candidate_ids: HashMap<i64, String>,
    candidate_seq: u64,
    event_watcher_cancel: Option<CancellationToken>,
}

impl Default for ControllerState {
    fn default() -> Self {
        Self {
            conn: None,
            isolated_proc: None,
            scoped: false,
            session_id: None,
            tabs_order: Vec::new(),
            tabs: HashMap::new(),
            target_to_tab: HashMap::new(),
            interrupted: None,
            persistent_profile: None,
            starter_target_id: None,
            handoff: None,
            context_closed: false,
            headless: false,
            channel: None,
            attached: false,
            connection_mode: "existing".to_string(),
            workflow_activity_token: None,
            workflow_activity_gen: 0,
            presented_tab_id: None,
            extension_backed: false,
            hub_client: None,
            hub_session_token: None,
            attached_sessions: Arc::new(Mutex::new(HashMap::new())),
            cached_attached: None,
            user_candidates: HashMap::new(),
            target_candidate_ids: HashMap::new(),
            ext_tab_candidate_ids: HashMap::new(),
            candidate_seq: 0,
            event_watcher_cancel: None,
        }
    }
}

pub struct BrowserController {
    bridge: Arc<dyn HostBridge>,
    live_desktop_host: bool,
    auto_start_on_tabs: AtomicBool,
    state: Arc<Mutex<ControllerState>>,
    dispose_lock: tokio::sync::Mutex<()>,
    generation: AtomicU64,
    ref_seq: AtomicU64,
    mutating_tab_count: Arc<AtomicUsize>,
    last_tab_action_at_ms: Arc<AtomicU64>,
    creating_tab: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    custom_connect_hook: Mutex<Option<CustomConnectHook>>,
}

impl BrowserController {
    pub fn new(bridge: Arc<dyn HostBridge>) -> Self {
        Self::with_options(bridge, true)
    }

    pub fn with_options(bridge: Arc<dyn HostBridge>, live_desktop_host: bool) -> Self {
        Self {
            bridge,
            live_desktop_host,
            auto_start_on_tabs: AtomicBool::new(live_desktop_host),
            state: Arc::new(Mutex::new(ControllerState::default())),
            dispose_lock: tokio::sync::Mutex::new(()),
            generation: AtomicU64::new(0),
            ref_seq: AtomicU64::new(0),
            mutating_tab_count: Arc::new(AtomicUsize::new(0)),
            last_tab_action_at_ms: Arc::new(AtomicU64::new(0)),
            creating_tab: Arc::new(AtomicBool::new(false)),
            stop_notify: Arc::new(Notify::new()),
            custom_connect_hook: Mutex::new(None),
        }
    }

    pub fn set_auto_start_on_tabs(&self, enabled: bool) {
        self.auto_start_on_tabs.store(enabled, Ordering::SeqCst);
    }

    fn should_auto_start_existing_session(&self, name: &str, op: &str) -> bool {
        if name != "browser_tabs" || !matches!(op, "new" | "list" | "list_user_tabs") {
            return false;
        }
        if !self.auto_start_on_tabs.load(Ordering::SeqCst) || self.bridge.is_user_stopped() {
            return false;
        }
        if self.live_desktop_host && has_any_test_scope() {
            return false;
        }
        let Ok(s) = self.state.lock() else {
            return false;
        };
        !s.scoped && s.interrupted.is_none()
    }

    pub fn set_custom_connect_hook(&self, hook: Option<CustomConnectHook>) {
        if let Ok(mut g) = self.custom_connect_hook.lock() {
            *g = hook;
        }
    }

    pub fn scoped(&self) -> bool {
        self.state.lock().map(|s| s.scoped).unwrap_or(false)
    }

    pub fn active(&self) -> bool {
        let Ok(s) = self.state.lock() else {
            return false;
        };
        Self::is_active_locked(&s)
    }

    fn is_active_locked(s: &ControllerState) -> bool {
        match &s.conn {
            Some(c) => c.is_connected() && !s.context_closed,
            None => false,
        }
    }

    fn profiles_root() -> PathBuf {
        agy_app_data_dir().join("profiles")
    }

    fn profile_dir(name: &str) -> AgyResult<PathBuf> {
        validate_profile_name(name)?;
        Ok(Self::profiles_root().join(name))
    }

    fn list_profiles() -> Vec<String> {
        let root = Self::profiles_root();
        let Ok(entries) = fs::read_dir(&root) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| validate_profile_name(n).is_ok())
            .collect();
        names.sort();
        names
    }

    fn clear_profile(&self, name: &str) -> AgyResult<Value> {
        let dir = Self::profile_dir(name)?;
        {
            let Ok(s) = self.state.lock() else {
                return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
            };
            if Self::is_active_locked(&s) && s.persistent_profile.as_deref() == Some(name) {
                return Err(AgyError::new(
                    "PROFILE_IN_USE",
                    "End the active session using this profile before clearing it.",
                ));
            }
        }
        let existed = dir.exists();
        if existed {
            let _ = fs::remove_dir_all(&dir);
        }
        Ok(json!({
            "profile": name,
            "cleared": true,
            "existed": existed
        }))
    }

    fn summary(&self) -> Value {
        let Ok(s) = self.state.lock() else {
            return json!({});
        };
        Self::summary_locked(&s)
    }

    fn summary_locked(s: &ControllerState) -> Value {
        let active = Self::is_active_locked(s);
        let open_tabs: Vec<&Arc<TabEntry>> = s
            .tabs_order
            .iter()
            .filter_map(|id| s.tabs.get(id))
            .filter(|t| !t.page.is_closed())
            .collect();
        let tab_count = open_tabs.len();
        let personal_exposed = open_tabs.iter().any(|t| {
            t.state
                .lock()
                .map(|ts| ts.claimed_user_tab)
                .unwrap_or(false)
        });
        let transport = if s.attached {
            if s.extension_backed {
                "AGY Chrome Extension bridge; existing login (Antigravity tab group)"
            } else {
                "Chrome user-approved CDP; existing login"
            }
        } else if s.persistent_profile.is_some() {
            "Playwright pipe; isolated agent work profile"
        } else {
            "Playwright pipe; owned temporary browser profile"
        };

        let mut map = Map::new();
        map.insert(
            "session_id".to_string(),
            s.session_id
                .as_ref()
                .map(|v| Value::String(v.clone()))
                .unwrap_or(Value::Null),
        );
        map.insert("active".to_string(), Value::Bool(active));
        map.insert("scoped".to_string(), Value::Bool(s.scoped));
        if let Some(ref ch) = s.channel {
            map.insert("browser".to_string(), Value::String(ch.clone()));
        }
        map.insert(
            "connection".to_string(),
            Value::String(s.connection_mode.clone()),
        );
        map.insert("headless".to_string(), Value::Bool(s.headless));
        map.insert(
            "profile".to_string(),
            s.persistent_profile
                .as_ref()
                .map(|v| Value::String(v.clone()))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "persistent_profile".to_string(),
            Value::Bool(s.persistent_profile.is_some()),
        );
        map.insert(
            "handoff".to_string(),
            s.handoff.clone().unwrap_or(Value::Null),
        );
        map.insert("tab_count".to_string(), json!(tab_count));
        map.insert(
            "stop_reason".to_string(),
            s.interrupted
                .as_ref()
                .map(|v| Value::String(v.clone()))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "transport".to_string(),
            Value::String(transport.to_string()),
        );
        if s.attached {
            map.insert(
                "extension_bridge".to_string(),
                Value::Bool(s.extension_backed),
            );
            if s.extension_backed {
                map.insert(
                    "tab_group".to_string(),
                    Value::String("Antigravity".to_string()),
                );
            }
        }
        map.insert(
            "personal_profile_attached".to_string(),
            Value::Bool(s.attached && active),
        );
        map.insert(
            "existing_personal_tabs_exposed".to_string(),
            Value::Bool(personal_exposed),
        );
        map.insert("desktop_fallback".to_string(), Value::Bool(false));
        map.insert("memory_only_content".to_string(), Value::Bool(true));
        Value::Object(map)
    }

    async fn call_bridge(&self, method: &str, params: Value) -> Result<Value, AgyError> {
        let bridge = Arc::clone(&self.bridge);
        let m = method.to_string();
        tokio::task::spawn_blocking(move || bridge.request(&m, &params))
            .await
            .map_err(|e| AgyError::new("NATIVE_ERROR", format!("HostBridge join error: {e}")))?
    }

    fn has_workflow_lease(&self) -> bool {
        let Ok(s) = self.state.lock() else {
            return false;
        };
        s.workflow_activity_token.is_some() && s.workflow_activity_gen == self.bridge.generation()
    }

    pub async fn begin_workflow_activity(&self, cancel: Option<CancellationToken>) {
        let headless_or_inactive = {
            let Ok(s) = self.state.lock() else {
                return;
            };
            s.headless || !Self::is_active_locked(&s)
        };
        if headless_or_inactive || self.has_workflow_lease() {
            return;
        }
        if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return;
        }
        if let Ok(data) = self
            .call_bridge("presentation", json!({ "operation": "begin" }))
            .await
        {
            if let Some(tok) = data.get("token").and_then(Value::as_str) {
                if !tok.is_empty() {
                    let gen = self.bridge.generation();
                    if let Ok(mut s) = self.state.lock() {
                        s.workflow_activity_token = Some(tok.to_string());
                        s.workflow_activity_gen = gen;
                    }
                }
            }
        }
    }

    pub async fn end_workflow_activity(&self) {
        let (tok_opt, gen) = {
            let Ok(mut s) = self.state.lock() else {
                return;
            };
            let t = s.workflow_activity_token.take();
            let g = s.workflow_activity_gen;
            s.workflow_activity_gen = 0;
            (t, g)
        };
        if let Some(token) = tok_opt {
            if self.bridge.generation() == gen {
                let _ = self
                    .call_bridge(
                        "presentation",
                        json!({ "operation": "end", "token": token }),
                    )
                    .await;
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Direct mapping to visual cue parameters"
    )]
    async fn visual_cue(
        &self,
        entry: &Arc<TabEntry>,
        box_rect: Option<RectBox>,
        point: Option<(f64, f64)>,
        pulse: bool,
        immediate: bool,
        wait_glide: bool,
        label: Option<&str>,
        cue: Option<&str>,
        pre_metrics: Option<&Value>,
        promote_window: bool,
    ) -> bool {
        let (headless, channel, isolated_pid) = self
            .state
            .lock()
            .map(|s| {
                let ch = s
                    .channel
                    .clone()
                    .unwrap_or_else(|| "chrome".to_string());
                let pid = s.isolated_proc.as_ref().and_then(|p| p.pid());
                (s.headless, ch, pid)
            })
            .unwrap_or((true, "chrome".to_string(), None));
        if headless || entry.page.is_closed() {
            return false;
        }

        let owned_metrics;
        let metrics = match pre_metrics {
            Some(m) => m,
            None => {
                let Ok(m) = entry.page.eval_main_json(PAGE_CUE_METRICS_FN, 1200).await else {
                    return false;
                };
                owned_metrics = m;
                &owned_metrics
            }
        };

        let vw = metrics.get("vw").and_then(Value::as_f64).unwrap_or(0.0);
        let vh = metrics.get("vh").and_then(Value::as_f64).unwrap_or(0.0);
        if vw <= 0.0 || vh <= 0.0 {
            return false;
        }

        let vis = metrics.get("vis").and_then(Value::as_bool).unwrap_or(true);
        if !vis || !entry.tab_visible.load(Ordering::SeqCst) {
            let was_presented = self
                .state
                .lock()
                .map(|s| s.presented_tab_id.as_deref() == Some(entry.id.as_str()))
                .unwrap_or(false);
            if was_presented {
                let _ = self
                    .call_bridge(
                        "presentation",
                        json!({
                            "operation": "tab_visibility",
                            "tab_id": entry.id,
                            "visible": false
                        }),
                    )
                    .await;
            }
            return false;
        }

        if let Ok(mut s) = self.state.lock() {
            s.presented_tab_id = Some(entry.id.clone());
        }

        let mut payload = Map::new();
        payload.insert("operation".to_string(), Value::String("cue".to_string()));
        payload.insert("tab_id".to_string(), Value::String(entry.id.clone()));
        payload.insert("tab_visible".to_string(), Value::Bool(true));
        payload.insert("browser".to_string(), Value::String(channel));
        if let Some(pid) = isolated_pid {
            payload.insert("pid".to_string(), json!(pid));
        }
        if promote_window {
            payload.insert("promote_window".to_string(), Value::Bool(true));
        }
        if let Some(title) = metrics
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            payload.insert("title".to_string(), Value::String(bounded(title, 280)));
        }
        payload.insert(
            "window_x".to_string(),
            json!(js_math_round(
                metrics.get("wx").and_then(Value::as_f64).unwrap_or(0.0)
            )),
        );
        payload.insert(
            "window_y".to_string(),
            json!(js_math_round(
                metrics.get("wy").and_then(Value::as_f64).unwrap_or(0.0)
            )),
        );
        payload.insert(
            "window_width".to_string(),
            json!(js_math_round(
                metrics.get("ww").and_then(Value::as_f64).unwrap_or(0.0)
            )),
        );
        payload.insert(
            "window_height".to_string(),
            json!(js_math_round(
                metrics.get("wh").and_then(Value::as_f64).unwrap_or(0.0)
            )),
        );
        payload.insert("viewport_width".to_string(), json!(js_math_round(vw)));
        payload.insert("viewport_height".to_string(), json!(js_math_round(vh)));
        payload.insert(
            "emulated_viewport".to_string(),
            Value::Bool(entry.page.emulate_isolated_viewport),
        );
        if let Some((px, py)) = point {
            payload.insert("x".to_string(), json!(js_math_round(px)));
            payload.insert("y".to_string(), json!(js_math_round(py)));
        }
        if let Some(b) = box_rect {
            if b.width > 0.0 && b.height > 0.0 {
                payload.insert("box_x".to_string(), json!(js_math_round(b.x)));
                payload.insert("box_y".to_string(), json!(js_math_round(b.y)));
                payload.insert("box_width".to_string(), json!(js_math_round(b.width)));
                payload.insert("box_height".to_string(), json!(js_math_round(b.height)));
            }
        }
        payload.insert("pulse".to_string(), Value::Bool(pulse));
        payload.insert("immediate".to_string(), Value::Bool(immediate));
        payload.insert("wait_glide".to_string(), Value::Bool(wait_glide));
        if let Some(c) = cue {
            payload.insert("cue".to_string(), Value::String(c.to_string()));
        }
        if let Some(l) = label {
            payload.insert("label".to_string(), Value::String(l.to_string()));
        }

        self.call_bridge("presentation", Value::Object(payload))
            .await
            .ok()
            .and_then(|v| v.get("cued").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    /// Executes one browser tool call and returns `{ "ok": true, "data": ... }` or `{ "ok": false, "error": ... }`.
    pub async fn request(
        &self,
        name: &str,
        args: &Value,
        cancel: Option<CancellationToken>,
    ) -> Value {
        match self.request_result(name, args, cancel).await {
            Ok(data) => ok_envelope(data),
            Err(err) => err_envelope(&err),
        }
    }

    /// Executes one browser tool call and returns `AgyResult<Value>`.
    pub async fn request_result(
        &self,
        name: &str,
        args: &Value,
        cancel: Option<CancellationToken>,
    ) -> AgyResult<Value> {
        let op = args.get("operation").and_then(Value::as_str).unwrap_or("");

        // Fast lifecycle & read-only session queries that run before arming control_start
        if name == "browser_session" {
            match op {
                "info" => return Ok(self.summary()),
                "end" => {
                    self.close(false).await?;
                    let mut sum = self.summary();
                    if let Some(obj) = sum.as_object_mut() {
                        obj.insert("ended".to_string(), Value::Bool(true));
                    }
                    return Ok(sum);
                }
                "list_profiles" => {
                    return Ok(json!({
                        "profiles": Self::list_profiles(),
                        "personal_profile_attached": false
                    }));
                }
                "list_chrome_profiles" => {
                    let (profiles, show_picker) = Self::read_chrome_local_profiles();
                    return Ok(json!({
                        "chrome_profiles": profiles,
                        "count": profiles.len(),
                        "show_picker_on_startup": show_picker
                    }));
                }
                "clear_profile" => {
                    let prof = args.get("profile").and_then(Value::as_str).unwrap_or("");
                    return self.clear_profile(prof);
                }
                _ => {}
            }
        }

        if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(AgyError::with_details(
                "CANCELLED",
                "Browser request cancelled before execution.",
                json!({ "delivery": "not_sent" }),
            ));
        }

        if self.should_auto_start_existing_session(name, op) {
            Box::pin(self.request_result(
                "browser_session",
                &json!({ "operation": "start" }),
                cancel.clone(),
            ))
            .await?;
        }

        if name == "browser_tabs" && op == "list" {
            self.ensure_connected()?;
            let open_entries = self.open_tab_entries();
            let mut tab_infos = Vec::with_capacity(open_entries.len());
            for t in &open_entries {
                tab_infos.push(self.tab_info(t).await);
            }
            let mut sum = self.summary();
            if let Some(obj) = sum.as_object_mut() {
                obj.insert("tabs".to_string(), Value::Array(tab_infos));
            }
            return Ok(sum);
        }

        if name == "browser_tabs" && op == "list_user_tabs" {
            return self.handle_list_user_tabs().await;
        }

        let mut entry: Option<Arc<TabEntry>> = None;
        if let Some(tab_id) = args.get("tab_id").and_then(Value::as_str) {
            let allow_unmanaged =
                name == "browser_tabs" && matches!(op, "adopt" | "close" | "info");
            let allow_non_http = allow_unmanaged
                || (name == "browser_tabs"
                    && matches!(op, "navigate" | "back" | "forward" | "reload" | "reconcile"));
            entry = Some(self.get_tab(tab_id, allow_unmanaged, allow_non_http)?);
        }

        let is_headless = if name == "browser_session" && op == "start" {
            args.get("headless").and_then(Value::as_bool) == Some(true)
        } else {
            self.state.lock().map(|s| s.headless).unwrap_or(false)
        };

        if !self.has_workflow_lease() || self.bridge.is_user_stopped() {
            if let Err(err) = self
                .call_bridge("system", json!({ "operation": "control_start" }))
                .await
            {
                if err.code == "USER_STOPPED" {
                    self.stop("USER_STOPPED").await;
                    return Err(err);
                }
                if !(is_headless && err.code == "DESKTOP_UNAVAILABLE") {
                    return Err(err);
                }
            }
        }

        if self.bridge.is_user_stopped() {
            return Err(AgyError::user_stopped(
                "Control was stopped; resume only after a new explicit user request.",
            ));
        }
        {
            if let Ok(mut s) = self.state.lock() {
                if s.interrupted.as_deref() == Some("USER_STOPPED") {
                    s.interrupted = None;
                }
            }
        }

        let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(
            if name == "browser_read" && op == "live" {
                6000
            } else if name == "browser_session" {
                35000
            } else if name == "browser_tabs" && matches!(op, "new" | "navigate") {
                12000
            } else {
                5000
            },
        );

        let finishing = Arc::new(AtomicBool::new(false));
        let cancelled_code: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let mutating = Arc::new(AtomicBool::new(false));
        let tab_mutation_counted = Arc::new(AtomicBool::new(false));
        let activity_slot: Arc<Mutex<Option<(String, u64)>>> = Arc::new(Mutex::new(None));
        let created_page_slot: Arc<Mutex<Option<Arc<CdpPage>>>> = Arc::new(Mutex::new(None));
        let created_target_slot: CreatedTargetSlot = Arc::new(Mutex::new(None));
        let cancel_token = cancel.unwrap_or_default();

        let release_activity = || async {
            let taken = activity_slot.lock().ok().and_then(|mut g| g.take());
            if let Some((token, gen)) = taken {
                if self.bridge.generation() == gen {
                    let _ = self
                        .call_bridge(
                            "presentation",
                            json!({ "operation": "end", "token": token }),
                        )
                        .await;
                }
            }
        };

        // If `work` is dropped mid-`presentation begin` by timeout/cancellation, the `spawn_blocking` task
        // checks `finishing` immediately when `bridge.request("presentation", begin)` returns and calls
        // `bridge.request("presentation", end)` so no presentation lease is ever leaked.
        let finishing_for_begin = Arc::clone(&finishing);
        let cancelled_for_begin = Arc::clone(&cancelled_code);
        let mutating_for_begin = Arc::clone(&mutating);
        let counted_for_begin = Arc::clone(&tab_mutation_counted);
        let slot_for_begin = Arc::clone(&activity_slot);
        let cancel_for_begin = cancel_token.clone();
        let has_entry = entry.is_some();

        let dispatched_fn = |label: Option<String>| {
            let finishing = Arc::clone(&finishing_for_begin);
            let cancelled_code = Arc::clone(&cancelled_for_begin);
            let mutating = Arc::clone(&mutating_for_begin);
            let tab_mutation_counted = Arc::clone(&counted_for_begin);
            let activity_slot = Arc::clone(&slot_for_begin);
            let cancel_token = cancel_for_begin.clone();

            async move {
                let current_cancel = cancelled_code.lock().ok().and_then(|g| g.clone());
                if finishing.load(Ordering::SeqCst)
                    || current_cancel.is_some()
                    || cancel_token.is_cancelled()
                {
                    return Err(AgyError::with_details(
                        current_cancel.unwrap_or_else(|| "CANCELLED".to_string()),
                        "Request expired before input.",
                        json!({ "delivery": "not_sent" }),
                    ));
                }

                let headless_now = self.state.lock().map(|s| s.headless).unwrap_or(false);
                let already_has_act = activity_slot.lock().map(|g| g.is_some()).unwrap_or(false);
                if !headless_now && !already_has_act && !self.has_workflow_lease() {
                    let mut req_body = Map::new();
                    req_body.insert("operation".to_string(), Value::String("begin".to_string()));
                    if let Some(lbl) = label {
                        req_body.insert("label".to_string(), Value::String(lbl));
                    }
                    let bridge_clone = Arc::clone(&self.bridge);
                    let gen_before = self.bridge.generation();
                    let finishing_watch = Arc::clone(&finishing);
                    let cancelled_watch = Arc::clone(&cancelled_code);
                    let slot_watch = Arc::clone(&activity_slot);

                    let begin_handle = tokio::task::spawn_blocking(move || {
                        let res = bridge_clone.request("presentation", &Value::Object(req_body));
                        if let Ok(ref d) = res {
                            if let Some(tok) = d
                                .get("token")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                let expired = finishing_watch.load(Ordering::SeqCst)
                                    || cancelled_watch.lock().map(|g| g.is_some()).unwrap_or(false);
                                if expired {
                                    if bridge_clone.generation() == gen_before {
                                        let _ = bridge_clone.request(
                                            "presentation",
                                            &json!({ "operation": "end", "token": tok }),
                                        );
                                    }
                                } else if let Ok(mut g) = slot_watch.lock() {
                                    *g = Some((tok.to_string(), gen_before));
                                }
                            }
                        }
                        res
                    });

                    let activity_res = begin_handle
                        .await
                        .map_err(|e| AgyError::new("PRESENTATION_UNAVAILABLE", e.to_string()))?;
                    if let Err(err) = activity_res {
                        return Err(AgyError::new(
                            if err.code.is_empty() {
                                "PRESENTATION_UNAVAILABLE".to_string()
                            } else {
                                err.code
                            },
                            err.message,
                        ));
                    }

                    let post_cancel = cancelled_code.lock().ok().and_then(|g| g.clone());
                    if finishing.load(Ordering::SeqCst)
                        || post_cancel.is_some()
                        || cancel_token.is_cancelled()
                    {
                        return Err(AgyError::with_details(
                            post_cancel.unwrap_or_else(|| "CANCELLED".to_string()),
                            "Request expired before input.",
                            json!({ "delivery": "not_sent" }),
                        ));
                    }
                }

                let interrupted_stop = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|s| s.interrupted.clone())
                    .as_deref()
                    == Some("USER_STOPPED");
                if self.bridge.is_user_stopped() || interrupted_stop {
                    return Err(AgyError::with_details(
                        "USER_STOPPED",
                        "Escape stopped control; no new input was sent.",
                        json!({ "delivery": "not_sent" }),
                    ));
                }
                if cancel_token.is_cancelled() || finishing.load(Ordering::SeqCst) {
                    return Err(AgyError::with_details(
                        "CANCELLED",
                        "Request cancelled before input.",
                        json!({ "delivery": "not_sent" }),
                    ));
                }

                mutating.store(true, Ordering::SeqCst);
                if has_entry && !tab_mutation_counted.swap(true, Ordering::SeqCst) {
                    self.mutating_tab_count.fetch_add(1, Ordering::SeqCst);
                    self.last_tab_action_at_ms
                        .store(now_epoch_ms(), Ordering::SeqCst);
                }
                Ok(())
            }
        };

        let watch_entry_close = entry.is_some() && !(name == "browser_tabs" && op == "close");
        let entry_ref = entry.clone();
        let created_slot_clone = Arc::clone(&created_page_slot);
        let created_target_clone = Arc::clone(&created_target_slot);
        let cancel_token_work = cancel_token.clone();

        let work = async {
            if cancel_token_work.is_cancelled() {
                return Err(AgyError::with_details(
                    "CANCELLED",
                    "Browser request cancelled before execution.",
                    json!({ "delivery": "not_sent" }),
                ));
            }
            if name == "browser_session" {
                return match op {
                    "start" => self.handle_start(args, timeout_ms).await,
                    "handoff" => self.handle_handoff(args).await,
                    "resume_handoff" => self.handle_resume_handoff().await,
                    _ => Err(AgyError::invalid_argument(
                        "Unsupported browser_session operation.",
                    )),
                };
            }

            self.ensure_connected()?;

            if name == "browser_tabs" {
                return self
                    .handle_tabs(
                        args,
                        entry_ref.as_ref(),
                        timeout_ms,
                        &dispatched_fn,
                        &created_slot_clone,
                        &created_target_clone,
                        &finishing,
                        &cancelled_code,
                        &cancel_token_work,
                    )
                    .await;
            }

            let tab = entry_ref.as_ref().ok_or_else(|| {
                AgyError::invalid_argument("tab_id is required for this browser tool.")
            })?;

            if tab.page.has_dialog() && name != "browser_dialog" {
                return Err(AgyError::new(
                    "BROWSER_DIALOG_OPEN",
                    "Resolve this tab dialog explicitly before another page operation.",
                ));
            }

            match name {
                "browser_read" => self.handle_read(tab, args, timeout_ms).await,
                "browser_capture" => self.handle_capture(tab, args, timeout_ms).await,
                "browser_wait" => self.handle_wait(tab, args, timeout_ms).await,
                "browser_dialog" => {
                    let handoff_active = self
                        .state
                        .lock()
                        .map(|s| {
                            s.handoff
                                .as_ref()
                                .and_then(|h| h.get("active"))
                                .and_then(Value::as_bool)
                                == Some(true)
                        })
                        .unwrap_or(false);
                    if handoff_active && matches!(op, "accept" | "dismiss") {
                        return Err(AgyError::new(
                            "USER_HANDOFF_ACTIVE",
                            "User handoff is active. Call browser_session resume_handoff after user finishes.",
                        ));
                    }
                    self.handle_dialog(tab, args, &dispatched_fn).await
                }
                "browser_act" => {
                    let handoff_active = self
                        .state
                        .lock()
                        .map(|s| {
                            s.handoff
                                .as_ref()
                                .and_then(|h| h.get("active"))
                                .and_then(Value::as_bool)
                                == Some(true)
                        })
                        .unwrap_or(false);
                    if handoff_active {
                        return Err(AgyError::new(
                            "USER_HANDOFF_ACTIVE",
                            "User handoff is active. Call browser_session resume_handoff after user finishes.",
                        ));
                    }
                    let is_uncertain = tab
                        .state
                        .lock()
                        .map(|ts| ts.uncertain_code.is_some())
                        .unwrap_or(false);
                    if is_uncertain {
                        return Err(AgyError::with_details(
                            "RECONCILIATION_REQUIRED",
                            "Read this tab and explicitly reconcile before new input.",
                            json!({ "delivery": "not_sent" }),
                        ));
                    }
                    match self.handle_act(tab, args, timeout_ms, &dispatched_fn).await {
                        Ok(val) => Ok(val),
                        Err(mut err)
                            if err.code == "STALE_BROWSER_REF"
                                && !tab.page.is_closed()
                                && !tab.page.has_dialog() =>
                        {
                            if let Ok(snap) = self
                                .handle_read(
                                    tab,
                                    &json!({
                                        "operation": "snapshot",
                                        "limit": 25,
                                        "include_text": false
                                    }),
                                    1000,
                                )
                                .await
                            {
                                let fresh = json!({
                                    "url": snap.get("url").cloned().unwrap_or(Value::Null),
                                    "title": snap.get("title").cloned().unwrap_or(Value::Null),
                                    "items": snap.get("items").cloned().unwrap_or_else(|| json!([])),
                                });
                                let mut details = err.details.unwrap_or_else(|| json!({}));
                                if let Some(obj) = details.as_object_mut() {
                                    obj.insert("fresh_snapshot".to_string(), fresh);
                                }
                                err.details = Some(details);
                            }
                            Err(err)
                        }
                        Err(err) => Err(err),
                    }
                }
                _ => Err(AgyError::new("UNKNOWN_TOOL", "Unknown browser tool.")),
            }
        };

        let watchdog_ms = if name == "browser_tabs" && op == "new" {
            // In JS, presentation begin timeout is `timeout + 1000`, except when testing short timeout_ms like 100ms
            // Wait: strict URL & candidate check
            // `controller.request('browser_tabs', { operation: 'new', timeout_ms: 100 })`
            // In JS line 326: `timer = setTimeout(() => cancel('BROWSER_TIMEOUT'), timeout + 1000);` (1100ms).
            timeout_ms + 1000
        } else {
            timeout_ms + 1000
        };

        let entry_close_fut = async {
            if watch_entry_close {
                if let Some(ref e) = entry {
                    if e.page.is_closed() {
                        return;
                    }
                    e.page.close_notify.notified().await;
                    return;
                }
            }
            std::future::pending::<()>().await
        };

        let stop_fut = async {
            loop {
                let notified = self.stop_notify.notified();
                let interrupted = self.state.lock().ok().and_then(|s| s.interrupted.clone());
                if let Some(code) = interrupted {
                    return code;
                }
                if self.bridge.is_user_stopped() {
                    return "USER_STOPPED".to_string();
                }
                notified.await;
            }
        };

        let outcome: Result<Value, (String, bool)> = tokio::select! {
            res = work => {
                match res {
                    Ok(v) => Ok(v),
                    Err(e) => Err((String::new(), false)).map_err(|_| e).map_err(|e| (format!("__ERR__:{}", serde_json::to_string(&e).unwrap_or_default()), false)),
                }
            }
            stop_code = stop_fut => {
                Err((stop_code, true))
            }
            _ = cancel_token.cancelled() => {
                Err(("CANCELLED".to_string(), true))
            }
            _ = entry_close_fut => {
                Err(("TAB_CLOSED".to_string(), true))
            }
            _ = tokio::time::sleep(Duration::from_millis(watchdog_ms)) => {
                Err(("BROWSER_TIMEOUT".to_string(), true))
            }
        };

        finishing.store(true, Ordering::SeqCst);

        let final_res: AgyResult<Value> = match outcome {
            Ok(data) => Ok(data),
            Err((raw_code, from_watchdog_or_cancel)) => {
                if from_watchdog_or_cancel {
                    if let Ok(mut g) = cancelled_code.lock() {
                        *g = Some(raw_code.clone());
                    }
                    let was_mutating = mutating.load(Ordering::SeqCst);
                    let already_stopping = self
                        .state
                        .lock()
                        .ok()
                        .and_then(|s| s.interrupted.clone())
                        .is_some();
                    if raw_code != "TAB_CLOSED" && !already_stopping {
                        if let Some(ref e) = entry {
                            let claimed = e
                                .state
                                .lock()
                                .map(|ts| ts.claimed_user_tab)
                                .unwrap_or(false);
                            if !claimed && (was_mutating || raw_code == "USER_STOPPED") {
                                let _ = self.close_tab_safely(e).await;
                            }
                        } else if let Some(created) =
                            created_page_slot.lock().ok().and_then(|mut g| g.take())
                        {
                            let _ = created.close_page().await;
                        } else if let Some((raw_conn, raw_tid)) =
                            created_target_slot.lock().ok().and_then(|mut g| g.take())
                        {
                            let _ = raw_conn
                                .send(
                                    None,
                                    "Target.closeTarget",
                                    json!({ "targetId": raw_tid }),
                                    2500,
                                )
                                .await;
                        } else if name == "browser_session" || raw_code == "USER_STOPPED" {
                            self.stop(&raw_code).await;
                        }
                    }
                    let msg = if raw_code == "TAB_CLOSED" {
                        "This tab is closed. It was not replaced with the active tab."
                    } else if raw_code == "BROWSER_TIMEOUT" {
                        "Browser operation exceeded its time budget; no action was replayed."
                    } else {
                        "Browser operation was cancelled; no action was replayed."
                    };
                    Err(AgyError::with_details(
                        raw_code,
                        msg,
                        json!({ "delivery": if was_mutating { "unknown" } else { "not_sent" }, "replayed_actions": 0 }),
                    ))
                } else {
                    let serialized = raw_code.strip_prefix("__ERR__:").unwrap_or("{}");
                    let err: AgyError = serde_json::from_str(serialized).unwrap_or_else(|_| {
                        AgyError::new(
                            "BROWSER_ERROR",
                            "Browser operation failed or timed out. Inspect the same tab before any retry.",
                        )
                    });
                    Err(err)
                }
            }
        };

        if tab_mutation_counted.load(Ordering::SeqCst) {
            let _ = self
                .mutating_tab_count
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |c| {
                    Some(c.saturating_sub(1))
                });
            self.last_tab_action_at_ms
                .store(now_epoch_ms(), Ordering::SeqCst);
        }

        release_activity().await;

        match final_res {
            Ok(data) => Ok(data),
            Err(mut error) => {
                let was_mutating = mutating.load(Ordering::SeqCst);
                let (interrupted, disconnected) = {
                    let Ok(s) = self.state.lock() else {
                        return Err(error);
                    };
                    let disc = s.conn.as_ref().is_some_and(|c| !c.is_connected());
                    (s.interrupted.clone(), disc)
                };

                let effective_code = if interrupted.as_deref() == Some("USER_STOPPED")
                    || self.bridge.is_user_stopped()
                {
                    "USER_STOPPED".to_string()
                } else if interrupted.as_deref() == Some("NATIVE_CONTROL_LOST") {
                    "NATIVE_CONTROL_LOST".to_string()
                } else if !error.code.is_empty() && error.code != "CDP_ERROR" {
                    error.code.clone()
                } else if disconnected {
                    "BROWSER_DISCONNECTED".to_string()
                } else {
                    "BROWSER_ERROR".to_string()
                };

                if let Some(ref e) = entry {
                    if was_mutating && effective_code != "TAB_CLOSED" {
                        if let Ok(mut ts) = e.state.lock() {
                            ts.uncertain_code = Some(effective_code.clone());
                            ts.fresh_read = false;
                        }
                    }
                }

                error.code = effective_code.clone();
                if effective_code == "BROWSER_DISCONNECTED" && error.message.contains("CDP") {
                    error.message = "Owned browser disconnected. Start a new session explicitly; no fallback was used.".to_string();
                }
                if error.details.is_none() {
                    error.details = Some(json!({
                        "delivery": if was_mutating { "unknown" } else { "not_sent" },
                        "replayed_actions": 0
                    }));
                }
                Err(error)
            }
        }
    }

    fn ensure_connected(&self) -> AgyResult<()> {
        let Ok(s) = self.state.lock() else {
            return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
        };
        if s.interrupted.as_deref() == Some("NATIVE_CONTROL_LOST") {
            return Err(AgyError::new(
                "NATIVE_CONTROL_LOST",
                "Native Escape/control helper was lost. The owned browser was stopped; explicitly end/start the session.",
            ));
        }
        if !Self::is_active_locked(&s) {
            let code = if s.interrupted.as_deref() == Some("USER_STOPPED") {
                "USER_STOPPED"
            } else {
                "BROWSER_DISCONNECTED"
            };
            return Err(AgyError::new(
                code,
                "No connected owned browser session. Start one explicitly; there is no desktop fallback.",
            ));
        }
        Ok(())
    }

    fn open_tab_entries(&self) -> Vec<Arc<TabEntry>> {
        let Ok(s) = self.state.lock() else {
            return Vec::new();
        };
        s.tabs_order
            .iter()
            .filter_map(|id| s.tabs.get(id))
            .filter(|t| !t.page.is_closed())
            .cloned()
            .collect()
    }

    fn get_tab(
        &self,
        tab_id: &str,
        allow_unmanaged: bool,
        allow_non_http_url: bool,
    ) -> AgyResult<Arc<TabEntry>> {
        self.ensure_connected()?;
        let entry = {
            let Ok(s) = self.state.lock() else {
                return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
            };
            s.tabs.get(tab_id).cloned()
        };
        let Some(entry) = entry else {
            return Err(AgyError::new(
                "TAB_NOT_OWNED",
                "tab_id does not belong to this browser session.",
            ));
        };
        if entry.page.is_closed() {
            return Err(AgyError::new(
                "TAB_CLOSED",
                "This tab is closed. It was not replaced with the active tab.",
            ));
        }
        let is_managed = entry.state.lock().map(|ts| ts.managed).unwrap_or(false);
        if !is_managed && !allow_unmanaged {
            return Err(AgyError::new(
                "POPUP_NOT_ADOPTED",
                "Popup is quarantined. Adopt its returned tab_id explicitly before controlling it.",
            ));
        }
        if !allow_non_http_url {
            let _ = browser_url(&entry.page.url())?;
        }
        Ok(entry)
    }

    async fn tab_info(&self, entry: &Arc<TabEntry>) -> Value {
        let raw_url = entry.page.url();
        let has_dlg = entry.page.has_dialog();
        let title = if has_dlg {
            String::new()
        } else {
            bounded(&entry.page.title().await, 300)
        };
        let (managed, claimed, keep_open, uncertain) = entry
            .state
            .lock()
            .map(|ts| {
                (
                    ts.managed,
                    ts.claimed_user_tab,
                    ts.keep_open,
                    ts.uncertain_code.is_some(),
                )
            })
            .unwrap_or((false, false, false, false));

        let mut map = Map::new();
        map.insert("tab_id".to_string(), Value::String(entry.id.clone()));
        map.insert("url".to_string(), Value::String(bounded(&raw_url, 4000)));
        map.insert("title".to_string(), Value::String(title));
        map.insert("managed".to_string(), Value::Bool(managed));
        if claimed {
            map.insert("claimed_user_tab".to_string(), Value::Bool(true));
        }
        if keep_open {
            map.insert("keep_open".to_string(), Value::Bool(true));
        }
        map.insert("closed".to_string(), Value::Bool(entry.page.is_closed()));
        map.insert("dialog".to_string(), Value::Bool(has_dlg));
        map.insert("uncertain_delivery".to_string(), Value::Bool(uncertain));
        Value::Object(map)
    }

    fn ensure_tab_ready(entry: &Arc<TabEntry>) -> AgyResult<()> {
        if entry.page.has_dialog() {
            return Err(AgyError::new(
                "BROWSER_DIALOG_OPEN",
                "Resolve this tab dialog first.",
            ));
        }
        let uncertain = entry
            .state
            .lock()
            .map(|ts| ts.uncertain_code.is_some())
            .unwrap_or(false);
        if uncertain {
            return Err(AgyError::new(
                "RECONCILIATION_REQUIRED",
                "Read this tab and reconcile its uncertain delivery first.",
            ));
        }
        Ok(())
    }

    async fn register_page(&self, page: Arc<CdpPage>, managed: bool) -> Option<Arc<TabEntry>> {
        let mut to_close = false;
        let entry = {
            let Ok(mut s) = self.state.lock() else {
                return None;
            };
            if let Some(existing_id) = s.target_to_tab.get(&page.target_id).cloned() {
                if let Some(existing) = s.tabs.get(&existing_id).cloned() {
                    if managed {
                        if let Ok(mut ts) = existing.state.lock() {
                            ts.managed = true;
                        }
                    }
                    return Some(existing);
                }
            }

            if s.tabs.len() >= 64 {
                let closed_ids: Vec<String> = s
                    .tabs
                    .iter()
                    .filter(|(_, t)| t.page.is_closed())
                    .map(|(id, _)| id.clone())
                    .collect();
                for cid in closed_ids {
                    if let Some(removed) = s.tabs.remove(&cid) {
                        s.target_to_tab.remove(&removed.page.target_id);
                    }
                    s.tabs_order.retain(|x| x != &cid);
                }
            }

            let open_count = s.tabs.values().filter(|t| !t.page.is_closed()).count();
            if open_count >= 16 {
                to_close = true;
                None
            } else {
                let tab_id = format!("tab-{}", Uuid::new_v4());
                let entry = TabEntry::new(tab_id.clone(), Arc::clone(&page), managed);
                s.target_to_tab
                    .insert(page.target_id.clone(), tab_id.clone());
                s.tabs_order.push(tab_id.clone());
                s.tabs.insert(tab_id, Arc::clone(&entry));
                Some(entry)
            }
        };

        if to_close {
            let _ = page.close_page().await;
            return None;
        }
        entry
    }

    fn build_page_callbacks(
        &self,
        tab_id_slot: Arc<Mutex<Option<String>>>,
        entry_slot: Arc<Mutex<Option<Arc<TabEntry>>>>,
    ) -> CdpPageCallbacks {
        let entry_nav = Arc::clone(&entry_slot);
        let entry_close = Arc::clone(&entry_slot);
        let entry_crash = Arc::clone(&entry_slot);
        let entry_vis = Arc::clone(&entry_slot);

        let state_close = Arc::clone(&self.state);
        let bridge_close = Arc::clone(&self.bridge);
        let tab_id_close = Arc::clone(&tab_id_slot);

        let state_vis = Arc::clone(&self.state);
        let bridge_vis = Arc::clone(&self.bridge);
        let tab_id_vis = tab_id_slot;

        CdpPageCallbacks {
            on_navigated: Box::new(move || {
                let e_opt = entry_nav.lock().ok().and_then(|g| g.clone());
                if let Some(e) = e_opt {
                    let _ = e.invalidate_sync();
                }
            }),
            on_closed: Box::new(move || {
                let e_opt = entry_close.lock().ok().and_then(|g| g.clone());
                if let Some(e) = e_opt {
                    let _ = e.invalidate_sync();
                }
                let tid_opt = tab_id_close.lock().ok().and_then(|g| g.clone());
                if let Some(tid) = tid_opt {
                    let should_hide = state_vis_clear(&state_close, &tid);
                    if should_hide {
                        let b = Arc::clone(&bridge_close);
                        tokio::spawn(async move {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = b.request(
                                    "presentation",
                                    &json!({
                                        "operation": "tab_visibility",
                                        "tab_id": tid,
                                        "visible": false
                                    }),
                                );
                            })
                            .await;
                        });
                    }
                }
            }),
            on_crashed: Box::new(move || {
                let e_opt = entry_crash.lock().ok().and_then(|g| g.clone());
                if let Some(e) = e_opt {
                    let _ = e.invalidate_sync();
                    if let Ok(mut ts) = e.state.lock() {
                        ts.uncertain_code = Some("TAB_CRASHED".to_string());
                    }
                }
            }),
            on_visibility: Box::new(move |vis| {
                let e_opt = entry_vis.lock().ok().and_then(|g| g.clone());
                if let Some(e) = e_opt {
                    e.tab_visible.store(vis, Ordering::SeqCst);
                }
                let tid_opt = tab_id_vis.lock().ok().and_then(|g| g.clone());
                if let Some(tid) = tid_opt {
                    let is_presented = state_vis
                        .lock()
                        .map(|s| s.presented_tab_id.as_deref() == Some(tid.as_str()))
                        .unwrap_or(false);
                    if is_presented {
                        let b = Arc::clone(&bridge_vis);
                        tokio::spawn(async move {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = b.request(
                                    "presentation",
                                    &json!({
                                        "operation": "tab_visibility",
                                        "tab_id": tid,
                                        "visible": vis
                                    }),
                                );
                            })
                            .await;
                        });
                    }
                }
            }),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn attach_and_register_target(
        &self,
        conn: Arc<CdpConnection>,
        target_id: String,
        existing_session_id: Option<String>,
        initial_url: String,
        emulate_isolated_viewport: bool,
        headless: bool,
        managed: bool,
    ) -> AgyResult<Option<Arc<TabEntry>>> {
        let tab_id_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let entry_slot: Arc<Mutex<Option<Arc<TabEntry>>>> = Arc::new(Mutex::new(None));
        let cbs = self.build_page_callbacks(Arc::clone(&tab_id_slot), Arc::clone(&entry_slot));

        let page = CdpPage::attach_and_init(
            conn,
            target_id,
            existing_session_id,
            initial_url,
            emulate_isolated_viewport,
            headless,
            cbs,
        )
        .await?;

        let entry_opt = self.register_page(page, managed).await;
        if let Some(ref entry) = entry_opt {
            if let Ok(mut g) = tab_id_slot.lock() {
                *g = Some(entry.id.clone());
            }
            if let Ok(mut g) = entry_slot.lock() {
                *g = Some(Arc::clone(entry));
            }
        }
        Ok(entry_opt)
    }

    async fn handle_start(&self, args: &Value, timeout_ms: u64) -> AgyResult<Value> {
        {
            let Ok(mut s) = self.state.lock() else {
                return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
            };
            if s.scoped {
                return Err(AgyError::new(
                    "BROWSER_SESSION_EXISTS",
                    "End the existing browser session before starting another.",
                ));
            }
            s.scoped = true;
            s.interrupted = None;
            s.handoff = None;
            s.context_closed = false;
            s.channel = Some(
                args.get("browser")
                    .and_then(Value::as_str)
                    .unwrap_or("chrome")
                    .to_string(),
            );
            s.headless = args
                .get("headless")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            s.connection_mode = args
                .get("connection")
                .and_then(Value::as_str)
                .unwrap_or("existing")
                .to_string();
            s.attached = s.connection_mode == "existing";
            s.persistent_profile = args
                .get("profile")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            s.extension_backed = false;
            s.starter_target_id = None;
        }

        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let start_attempt = self.start_inner(args, gen, timeout_ms).await;
        match start_attempt {
            Ok(val) => Ok(val),
            Err(err) => {
                if let Ok(mut s) = self.state.lock() {
                    if let Some(tok) = s.event_watcher_cancel.take() {
                        tok.cancel();
                    }
                    s.conn = None;
                    s.isolated_proc = None;
                    s.scoped = false;
                    s.session_id = None;
                    s.persistent_profile = None;
                    s.starter_target_id = None;
                    s.attached = false;
                    s.extension_backed = false;
                    s.tabs.clear();
                    s.tabs_order.clear();
                    s.target_to_tab.clear();
                }
                Err(err)
            }
        }
    }

    async fn start_inner(&self, args: &Value, gen: u64, timeout_ms: u64) -> AgyResult<Value> {
        let (attached, channel, headless, persistent_profile) = {
            let Ok(s) = self.state.lock() else {
                return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
            };
            (
                s.attached,
                s.channel.clone().unwrap_or_else(|| "chrome".to_string()),
                s.headless,
                s.persistent_profile.clone(),
            )
        };

        let mut reused_attached = false;
        let mut selected_chrome_account: Option<ChromeProfileInfo> = None;
        let conn: Arc<CdpConnection>;
        let attached_sessions: Arc<Mutex<HashMap<String, String>>>;

        let custom_hook = self.custom_connect_hook.lock().ok().and_then(|g| g.clone());

        if attached {
            selected_chrome_account = self.ensure_running_chrome(args).await?;

            let test_scope = is_test_scope();
            let ext_test_url = env::var("AGY_EXTENSION_HUB_TEST_URL").unwrap_or_default();
            let ext_test_token = env::var("AGY_EXTENSION_HUB_TEST_TOKEN").unwrap_or_default();
            let has_ext_test_hub =
                test_scope && !ext_test_url.is_empty() && !ext_test_token.is_empty();
            let can_use_extension_hub = has_ext_test_hub
                || (!has_any_test_scope() && self.live_desktop_host && custom_hook.is_none());

            let mut endpoint =
                Self::resolve_chrome_active_ws_url().unwrap_or_else(|| "chrome".to_string());
            if test_scope {
                if let Ok(test_ep) = env::var("AGY_CHROME_CDP_TEST_ENDPOINT") {
                    if !test_ep.is_empty() {
                        let parsed = Url::parse(&test_ep).map_err(|_| {
                            AgyError::invalid_argument("Test CDP endpoint must be loopback HTTP.")
                        })?;
                        let host = parsed.host_str().unwrap_or("");
                        if parsed.scheme() != "http"
                            || !matches!(host, "127.0.0.1" | "localhost" | "[::1]")
                            || !parsed.username().is_empty()
                            || parsed.password().is_some()
                        {
                            return Err(AgyError::invalid_argument(
                                "Test CDP endpoint must be loopback HTTP.",
                            ));
                        }
                        endpoint = parsed.to_string();
                    }
                }
            }

            let want_email = selected_chrome_account
                .as_ref()
                .map(|a| a.email.trim().to_lowercase())
                .unwrap_or_default();
            let ext_pool_key = format!(
                "agy-extension:{}",
                if want_email.is_empty() {
                    "default"
                } else {
                    &want_email
                }
            );

            let cached = self
                .state
                .lock()
                .ok()
                .and_then(|s| s.cached_attached.clone());

            let mut ext_cached_healthy = false;
            if let Some(c) = cached.as_ref().filter(|c| {
                can_use_extension_hub
                    && c.extension_backed
                    && c.conn.is_connected()
                    && c.endpoint_key == ext_pool_key
            }) {
                if c.conn
                    .send(None, "Browser.getVersion", json!({}), 2000)
                    .await
                    .is_ok()
                {
                    ext_cached_healthy = true;
                } else {
                    c.conn.close().await;
                    if let Ok(mut s) = self.state.lock() {
                        s.cached_attached = None;
                    }
                }
            }

            if let Some(c) = cached.as_ref().filter(|_| ext_cached_healthy) {
                conn = Arc::clone(&c.conn);
                attached_sessions = Arc::clone(&c.attached_sessions);
                reused_attached = true;
                if let Ok(mut s) = self.state.lock() {
                    s.extension_backed = true;
                    s.hub_client = c.hub_client.clone();
                    s.hub_session_token = c.hub_session_token.clone();
                }
            } else {
                let mut ext_conn_opt = None;
                if can_use_extension_hub {
                    ext_conn_opt = self
                        .try_connect_extension_bridge(
                            selected_chrome_account.as_ref(),
                            has_ext_test_hub,
                        )
                        .await;
                }

                let mut cdp_cached_healthy = false;
                if ext_conn_opt.is_none() {
                    if let Some(c) = cached.as_ref().filter(|c| {
                        !c.extension_backed && c.conn.is_connected() && c.endpoint_key == endpoint
                    }) {
                        cdp_cached_healthy = c
                            .conn
                            .send(None, "Browser.getVersion", json!({}), 2000)
                            .await
                            .is_ok();
                    }
                }

                if let Some((client, sess_token, cdp_ws_url)) = ext_conn_opt {
                    if let Some(stale) = cached {
                        stale.conn.close().await;
                    }
                    let new_conn = if let Some(ref hook) = custom_hook {
                        hook(&cdp_ws_url, true)?
                    } else {
                        CdpConnection::connect(&cdp_ws_url, 15000).await?
                    };
                    if gen != self.generation.load(Ordering::SeqCst) {
                        new_conn.close().await;
                        return Err(AgyError::new(
                            "CANCELLED",
                            "Chrome extension connection was cancelled.",
                        ));
                    }
                    let sess_map = Arc::new(Mutex::new(HashMap::new()));
                    let _ = new_conn
                        .send(None, "Browser.getVersion", json!({}), 5000)
                        .await?;
                    if let Ok(mut s) = self.state.lock() {
                        s.extension_backed = true;
                        s.hub_client = Some(client.clone());
                        s.hub_session_token = Some(sess_token.clone());
                        s.cached_attached = Some(CachedAttachedConn {
                            conn: Arc::clone(&new_conn),
                            endpoint_key: ext_pool_key,
                            extension_backed: true,
                            hub_client: Some(client),
                            hub_session_token: Some(sess_token),
                            attached_sessions: Arc::clone(&sess_map),
                        });
                    }
                    conn = new_conn;
                    attached_sessions = sess_map;
                } else if let Some(c) = cached.as_ref().filter(|_| cdp_cached_healthy) {
                    conn = Arc::clone(&c.conn);
                    attached_sessions = Arc::clone(&c.attached_sessions);
                    reused_attached = true;
                } else {
                    if let Some(stale) = cached {
                        stale.conn.close().await;
                    }
                    if !has_any_test_scope()
                        && self.live_desktop_host
                        && custom_hook.is_none()
                        && endpoint.starts_with("ws://")
                    {
                        if let Ok(win_res) = self
                            .call_bridge("windows", json!({ "query": "chrome", "limit": 12 }))
                            .await
                        {
                            let (tab_wins, _) = Self::classify_chrome_windows(&win_res);
                            if let Some(first_win) = tab_wins.first() {
                                if let Some(wid) = first_win.get("id").and_then(Value::as_str) {
                                    let _ = self
                                        .call_bridge(
                                            "system",
                                            json!({ "operation": "focus_window", "window_id": wid }),
                                        )
                                        .await;
                                    let _ = self
                                        .call_bridge(
                                            "system",
                                            json!({ "operation": "control_end" }),
                                        )
                                        .await;
                                }
                            }
                        }
                    }

                    let connect_res = if let Some(ref hook) = custom_hook {
                        hook(&endpoint, true)
                    } else if endpoint == "chrome" {
                        Err(AgyError::new(
                            "BROWSER_DISCONNECTED",
                            "Chrome DevToolsActivePort not available.",
                        ))
                    } else {
                        CdpConnection::connect(&endpoint, 35000).await
                    };

                    let new_conn = match connect_res {
                        Ok(c) => c,
                        Err(_) => {
                            let ext_dir = agy_extension_dir().to_string_lossy().to_string();
                            return Err(AgyError::with_details(
                                "CHROME_CONNECTION_REQUIRED",
                                format!(
                                    "Load the AGY Computer Use extension once at chrome://extensions (Developer mode -> Load unpacked -> {ext_dir}) for permanent zero-prompt access, or enable chrome://inspect/#remote-debugging and approve Chrome's connection prompt. No separate browser/profile was opened."
                                ),
                                json!({
                                    "extension_dir": ext_dir,
                                    "extensions_url": "chrome://extensions",
                                    "settings_url": "chrome://inspect/#remote-debugging",
                                    "fallback_opened": false
                                }),
                            ));
                        }
                    };

                    if gen != self.generation.load(Ordering::SeqCst) {
                        new_conn.close().await;
                        return Err(AgyError::new(
                            "CANCELLED",
                            "Chrome connection was cancelled.",
                        ));
                    }

                    let _ = new_conn
                        .send(
                            None,
                            "Target.setDiscoverTargets",
                            json!({ "discover": true }),
                            5000,
                        )
                        .await;

                    let sess_map = Arc::new(Mutex::new(HashMap::new()));
                    if let Ok(mut s) = self.state.lock() {
                        s.extension_backed = false;
                        s.cached_attached = Some(CachedAttachedConn {
                            conn: Arc::clone(&new_conn),
                            endpoint_key: endpoint,
                            extension_backed: false,
                            hub_client: None,
                            hub_session_token: None,
                            attached_sessions: Arc::clone(&sess_map),
                        });
                    }
                    conn = new_conn;
                    attached_sessions = sess_map;
                }
            }
        } else {
            // Isolated mode (`connection: "isolated"`)
            let persistent_dir = match &persistent_profile {
                Some(name) => Some(Self::profile_dir(name)?),
                None => None,
            };
            if let Some(ref hook) = custom_hook {
                conn = hook(&channel, false)?;
                attached_sessions = Arc::new(Mutex::new(HashMap::new()));
            } else {
                let proc = IsolatedBrowserProcess::launch(
                    &channel,
                    headless,
                    persistent_dir,
                    timeout_ms.min(18000),
                )
                .await?;
                if gen != self.generation.load(Ordering::SeqCst) {
                    proc.close_and_cleanup().await;
                    return Err(AgyError::new("CANCELLED", "Browser launch was cancelled."));
                }
                conn = Arc::clone(&proc.conn);
                attached_sessions = Arc::new(Mutex::new(HashMap::new()));
                if let Ok(mut s) = self.state.lock() {
                    s.isolated_proc = Some(proc);
                }
            }

            let _ = conn
                .send(
                    None,
                    "Target.setDiscoverTargets",
                    json!({ "discover": true }),
                    5000,
                )
                .await;

            // Capture starter `about:blank` target and close any extra restored pages > 1
            if let Ok(targets_res) = conn.send(None, "Target.getTargets", json!({}), 5000).await {
                if let Some(arr) = targets_res.get("targetInfos").and_then(Value::as_array) {
                    let page_tids: Vec<String> = arr
                        .iter()
                        .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                        .filter_map(|t| t.get("targetId").and_then(Value::as_str))
                        .map(ToString::to_string)
                        .collect();
                    if let Some(first_tid) = page_tids.first() {
                        if let Ok(mut s) = self.state.lock() {
                            s.starter_target_id = Some(first_tid.clone());
                        }
                        for extra_tid in page_tids.iter().skip(1) {
                            let _ = conn
                                .send(
                                    None,
                                    "Target.closeTarget",
                                    json!({ "targetId": extra_tid }),
                                    2000,
                                )
                                .await;
                        }
                    }
                }
            }
        }

        let watcher_cancel = CancellationToken::new();
        {
            let Ok(mut s) = self.state.lock() else {
                return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
            };
            s.conn = Some(Arc::clone(&conn));
            s.attached_sessions = Arc::clone(&attached_sessions);
            s.session_id = Some(format!("browser-{}", Uuid::new_v4()));
            s.event_watcher_cancel = Some(watcher_cancel.clone());
        }

        self.spawn_session_event_watcher(Arc::clone(&conn), attached_sessions, gen, watcher_cancel);

        let mut out = self.summary();
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "reused_connection".to_string(),
                Value::Bool(reused_attached),
            );
            if let Some(acct) = selected_chrome_account {
                if let Ok(acct_val) = serde_json::to_value(acct) {
                    obj.insert("selected_chrome_profile".to_string(), acct_val);
                }
            }
        }
        Ok(out)
    }

    fn spawn_session_event_watcher(
        &self,
        conn: Arc<CdpConnection>,
        attached_sessions: Arc<Mutex<HashMap<String, String>>>,
        gen: u64,
        watcher_cancel: CancellationToken,
    ) {
        let mut rx = conn.subscribe();
        let state = Arc::clone(&self.state);
        let creating_tab = Arc::clone(&self.creating_tab);
        let mutating_count = Arc::clone(&self.mutating_tab_count);
        let last_action_ms = Arc::clone(&self.last_tab_action_at_ms);
        let generation_ref = self.generation.load(Ordering::SeqCst);
        let _ = generation_ref;
        let bridge = Arc::clone(&self.bridge);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = watcher_cancel.cancelled() => {
                        break;
                    }
                    ev_res = rx.recv() => {
                        match ev_res {
                            Ok(ev) => {
                                if ev.method == "__agy.disconnected" {
                                    let tabs_to_inv: Vec<Arc<TabEntry>> = {
                                        let Ok(mut s) = state.lock() else { break; };
                                        if s.conn.as_ref().is_some_and(|c| Arc::ptr_eq(c, &conn)) {
                                            if s.interrupted.is_none() {
                                                s.interrupted = Some("BROWSER_DISCONNECTED".to_string());
                                            }
                                            if s.cached_attached.as_ref().is_some_and(|ca| Arc::ptr_eq(&ca.conn, &conn)) {
                                                s.cached_attached = None;
                                            }
                                            s.tabs.values().cloned().collect()
                                        } else {
                                            break;
                                        }
                                    };
                                    for t in tabs_to_inv {
                                        let _ = t.invalidate_sync();
                                    }
                                    break;
                                }

                                // Only process root-level Target discovery / auto-attach events
                                if ev.session_id.is_some() {
                                    continue;
                                }

                                if ev.method == "Target.attachedToTarget" {
                                    let Some(sid) = ev.params.get("sessionId").and_then(Value::as_str) else {
                                        continue;
                                    };
                                    let ti = ev.params.get("targetInfo").cloned().unwrap_or_default();
                                    let t_type = ti.get("type").and_then(Value::as_str).unwrap_or("");
                                    let tid = ti.get("targetId").and_then(Value::as_str).unwrap_or("");
                                    let url = ti.get("url").and_then(Value::as_str).unwrap_or("about:blank").to_string();
                                    if t_type == "page" && !tid.is_empty() && !sid.is_empty() {
                                        if let Ok(mut map) = attached_sessions.lock() {
                                            map.insert(tid.to_string(), sid.to_string());
                                        }
                                        if creating_tab.load(Ordering::SeqCst) {
                                            continue;
                                        }
                                        let (should_attach_popup, headless, isolated) = {
                                            let Ok(s) = state.lock() else { continue; };
                                            if !s.scoped || s.conn.as_ref().is_none_or(|c| !Arc::ptr_eq(c, &conn)) {
                                                continue;
                                            }
                                            let known = s.target_to_tab.contains_key(tid)
                                                || s.starter_target_id.as_deref() == Some(tid);
                                            (!known && s.extension_backed, s.headless, !s.attached)
                                        };
                                        if should_attach_popup {
                                            spawn_popup_registration(
                                                Arc::clone(&state),
                                                Arc::clone(&bridge),
                                                Arc::clone(&conn),
                                                tid.to_string(),
                                                Some(sid.to_string()),
                                                url,
                                                isolated,
                                                headless,
                                            );
                                        }
                                    }
                                } else if ev.method == "Target.targetCreated" {
                                    if creating_tab.load(Ordering::SeqCst) {
                                        continue;
                                    }
                                    let ti = ev.params.get("targetInfo").cloned().unwrap_or_default();
                                    let t_type = ti.get("type").and_then(Value::as_str).unwrap_or("");
                                    let tid = ti.get("targetId").and_then(Value::as_str).unwrap_or("");
                                    let opener_id = ti.get("openerId").and_then(Value::as_str);
                                    let url = ti.get("url").and_then(Value::as_str).unwrap_or("about:blank").to_string();
                                    if t_type != "page" || tid.is_empty() {
                                        continue;
                                    }
                                    if url.starts_with("devtools://") || url.starts_with("chrome-extension://") {
                                        continue;
                                    }

                                    let (should_attach, headless, isolated) = {
                                        let Ok(s) = state.lock() else { continue; };
                                        if !s.scoped || s.extension_backed || s.conn.as_ref().is_none_or(|c| !Arc::ptr_eq(c, &conn)) {
                                            continue;
                                        }
                                        if s.target_to_tab.contains_key(tid) || s.starter_target_id.as_deref() == Some(tid) {
                                            continue;
                                        }
                                        if !s.attached {
                                            (true, s.headless, true)
                                        } else {
                                            let opener_owned = opener_id.is_some_and(|op| s.target_to_tab.contains_key(op));
                                            let last_ms = last_action_ms.load(Ordering::SeqCst);
                                            let during_action = mutating_count.load(Ordering::SeqCst) > 0
                                                || (last_ms > 0 && now_epoch_ms().saturating_sub(last_ms) < 280);
                                            (opener_owned || during_action, s.headless, false)
                                        }
                                    };
                                    let _ = gen;
                                    if should_attach {
                                        spawn_popup_registration(
                                            Arc::clone(&state),
                                            Arc::clone(&bridge),
                                            Arc::clone(&conn),
                                            tid.to_string(),
                                            None,
                                            url,
                                            isolated,
                                            headless,
                                        );
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });
    }

    async fn handle_handoff(&self, args: &Value) -> AgyResult<Value> {
        self.ensure_connected()?;
        let open = self.open_tab_entries();
        let focus_tab = open
            .iter()
            .rev()
            .find(|t| t.state.lock().map(|ts| ts.managed).unwrap_or(false))
            .or_else(|| open.last())
            .cloned();
        let headless = self.state.lock().map(|s| s.headless).unwrap_or(false);
        if let Some(tab) = focus_tab {
            if !headless {
                let _ = tab.page.bring_to_front().await;
            }
        }
        self.end_workflow_activity().await;
        let _ = self
            .call_bridge("system", json!({ "operation": "control_end" }))
            .await;

        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("User handoff active");
        if let Ok(mut s) = self.state.lock() {
            s.handoff = Some(json!({
                "active": true,
                "reason": reason
            }));
        }
        let _ = self
            .call_bridge("system", json!({ "operation": "control_end" }))
            .await;

        let mut out = self.summary();
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "instructions".to_string(),
                Value::String(
                    "User handoff active. Wait for the user to finish, then call browser_session resume_handoff."
                        .to_string(),
                ),
            );
        }
        Ok(out)
    }

    async fn handle_resume_handoff(&self) -> AgyResult<Value> {
        self.ensure_connected()?;
        let all_tabs: Vec<Arc<TabEntry>> = {
            let Ok(mut s) = self.state.lock() else {
                return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
            };
            s.handoff = None;
            s.tabs_order
                .iter()
                .filter_map(|id| s.tabs.get(id))
                .cloned()
                .collect()
        };
        for t in &all_tabs {
            t.invalidate().await;
        }
        let mut tab_infos = Vec::new();
        for t in all_tabs.iter().filter(|t| !t.page.is_closed()) {
            tab_infos.push(self.tab_info(t).await);
        }
        let mut out = self.summary();
        if let Some(obj) = out.as_object_mut() {
            obj.insert("handoff_resumed".to_string(), Value::Bool(true));
            obj.insert("tabs".to_string(), Value::Array(tab_infos));
        }
        Ok(out)
    }

    async fn handle_list_user_tabs(&self) -> AgyResult<Value> {
        self.ensure_connected()?;
        let (attached, ext_backed, hub_client, hub_token, conn_opt) = {
            let Ok(s) = self.state.lock() else {
                return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
            };
            (
                s.attached,
                s.extension_backed,
                s.hub_client.clone(),
                s.hub_session_token.clone(),
                s.conn.clone(),
            )
        };

        if !attached {
            let mut sum = self.summary();
            if let Some(obj) = sum.as_object_mut() {
                obj.insert("user_tabs".to_string(), json!([]));
            }
            return Ok(sum);
        }

        if ext_backed {
            if let (Some(client), Some(sess_tok)) = (hub_client, hub_token) {
                let reply = client.list_user_tabs(&sess_tok).await?;
                if reply.get("ok").and_then(Value::as_bool) != Some(true) {
                    let err_obj = reply.get("error");
                    let code = err_obj
                        .and_then(|e| e.get("code"))
                        .and_then(Value::as_str)
                        .unwrap_or("BROWSER_ERROR");
                    let msg = err_obj
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("Failed to list open Chrome tabs via extension.");
                    return Err(AgyError::new(code, msg));
                }

                let mut user_tabs = Vec::new();
                if let Some(arr) = reply.get("tabs").and_then(Value::as_array) {
                    for t in arr.iter().take(60) {
                        let raw_url = t.get("url").and_then(Value::as_str).unwrap_or("");
                        let Ok(clean_url) = browser_url(raw_url) else {
                            continue;
                        };
                        if clean_url == "about:blank" {
                            continue;
                        }
                        let Some(chrome_tab_id) = t.get("tabId").and_then(Value::as_i64) else {
                            continue;
                        };
                        let title = t.get("title").and_then(Value::as_str).unwrap_or("");
                        let group_title = t
                            .get("groupTitle")
                            .and_then(Value::as_str)
                            .filter(|g| !g.is_empty());

                        let cid = {
                            let Ok(mut s) = self.state.lock() else {
                                continue;
                            };
                            let cid = match s.ext_tab_candidate_ids.get(&chrome_tab_id).cloned() {
                                Some(existing) => existing,
                                None => {
                                    s.candidate_seq += 1;
                                    let fresh = format!("utab-{}", s.candidate_seq);
                                    s.ext_tab_candidate_ids.insert(chrome_tab_id, fresh.clone());
                                    fresh
                                }
                            };
                            s.user_candidates.insert(
                                cid.clone(),
                                UserTabCandidate::ExtensionTab { chrome_tab_id },
                            );
                            cid
                        };

                        let mut item = Map::new();
                        item.insert("candidate_id".to_string(), Value::String(cid));
                        item.insert("url".to_string(), Value::String(bounded(&clean_url, 4000)));
                        item.insert("title".to_string(), Value::String(bounded(title, 300)));
                        if let Some(grp) = group_title {
                            item.insert("tab_group".to_string(), Value::String(bounded(grp, 80)));
                        }
                        user_tabs.push(Value::Object(item));
                    }
                }
                let mut sum = self.summary();
                if let Some(obj) = sum.as_object_mut() {
                    obj.insert("user_tabs".to_string(), Value::Array(user_tabs));
                }
                return Ok(sum);
            }
        }

        // Direct CDP Target.getTargets listing without attaching debugger to user tabs
        let Some(conn) = conn_opt else {
            return Err(AgyError::new(
                "BROWSER_DISCONNECTED",
                "Browser connection is not active.",
            ));
        };
        let res = conn
            .send(None, "Target.getTargets", json!({}), 5000)
            .await?;
        let mut user_tabs = Vec::new();
        if let Some(arr) = res.get("targetInfos").and_then(Value::as_array) {
            for ti in arr.iter().take(60) {
                if ti.get("type").and_then(Value::as_str) != Some("page") {
                    continue;
                }
                let Some(tid) = ti.get("targetId").and_then(Value::as_str) else {
                    continue;
                };
                let raw_url = ti.get("url").and_then(Value::as_str).unwrap_or("");
                let Ok(clean_url) = browser_url(raw_url) else {
                    continue;
                };
                if clean_url == "about:blank" {
                    continue;
                }
                let title = ti.get("title").and_then(Value::as_str).unwrap_or("");

                let cid_opt = {
                    let Ok(mut s) = self.state.lock() else {
                        continue;
                    };
                    if s.target_to_tab.contains_key(tid) {
                        None
                    } else {
                        let cid = match s.target_candidate_ids.get(tid).cloned() {
                            Some(existing) => existing,
                            None => {
                                s.candidate_seq += 1;
                                let fresh = format!("utab-{}", s.candidate_seq);
                                s.target_candidate_ids
                                    .insert(tid.to_string(), fresh.clone());
                                fresh
                            }
                        };
                        s.user_candidates.insert(
                            cid.clone(),
                            UserTabCandidate::CdpTarget {
                                target_id: tid.to_string(),
                            },
                        );
                        Some(cid)
                    }
                };
                if let Some(cid) = cid_opt {
                    user_tabs.push(json!({
                        "candidate_id": cid,
                        "url": bounded(&clean_url, 4000),
                        "title": bounded(title, 300)
                    }));
                }
            }
        }

        let mut sum = self.summary();
        if let Some(obj) = sum.as_object_mut() {
            obj.insert("user_tabs".to_string(), Value::Array(user_tabs));
        }
        Ok(sum)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Internal tab dispatcher carrying cancellation slots"
    )]
    async fn handle_tabs<F, Fut>(
        &self,
        args: &Value,
        entry_opt: Option<&Arc<TabEntry>>,
        timeout_ms: u64,
        dispatched: &F,
        created_page_slot: &Arc<Mutex<Option<Arc<CdpPage>>>>,
        created_target_slot: &CreatedTargetSlot,
        finishing: &Arc<AtomicBool>,
        cancelled_code: &Arc<Mutex<Option<String>>>,
        cancel_token: &CancellationToken,
    ) -> AgyResult<Value>
    where
        F: Fn(Option<String>) -> Fut,
        Fut: std::future::Future<Output = AgyResult<()>>,
    {
        let op = args.get("operation").and_then(Value::as_str).unwrap_or("");

        if op == "claim_tab" {
            let (attached, ext_backed, hub_client, hub_token, conn, headless, attached_sessions) = {
                let Ok(s) = self.state.lock() else {
                    return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
                };
                let Some(ref c) = s.conn else {
                    return Err(AgyError::new("BROWSER_DISCONNECTED", "Not connected."));
                };
                (
                    s.attached,
                    s.extension_backed,
                    s.hub_client.clone(),
                    s.hub_session_token.clone(),
                    Arc::clone(c),
                    s.headless,
                    Arc::clone(&s.attached_sessions),
                )
            };
            if !attached {
                return Err(AgyError::invalid_argument(
                    "claim_tab applies only when attached to existing Chrome.",
                ));
            }
            if self.open_tab_entries().len() >= 16 {
                return Err(AgyError::new(
                    "TAB_LIMIT",
                    "Close an owned tab before claiming another.",
                ));
            }

            let cid = args
                .get("candidate_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let candidate = self
                .state
                .lock()
                .ok()
                .and_then(|s| s.user_candidates.get(cid).cloned());
            let expected_url = browser_url(
                args.get("expected_url")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )?;
            let expected_title = args
                .get("expected_title")
                .and_then(Value::as_str)
                .unwrap_or("");

            match candidate {
                Some(UserTabCandidate::ExtensionTab { chrome_tab_id }) => {
                    let (Some(client), Some(sess_tok)) = (hub_client, hub_token) else {
                        return Err(AgyError::new(
                            "BROWSER_DISCONNECTED",
                            "Extension bridge session is not active.",
                        ));
                    };
                    let already_claimed = self.open_tab_entries().iter().any(|t| {
                        t.state
                            .lock()
                            .map(|ts| ts.extension_tab_id == Some(chrome_tab_id))
                            .unwrap_or(false)
                    });
                    if already_claimed {
                        return Err(AgyError::new(
                            "TAB_ALREADY_CLAIMED",
                            "This tab is already registered in the current browser session.",
                        ));
                    }

                    self.creating_tab.store(true, Ordering::SeqCst);
                    let claim_res = client
                        .claim_user_tab(&sess_tok, chrome_tab_id, &expected_url, expected_title)
                        .await;
                    self.creating_tab.store(false, Ordering::SeqCst);

                    let claim_val = claim_res?;
                    if claim_val.get("ok").and_then(Value::as_bool) != Some(true) {
                        let err_obj = claim_val.get("error");
                        let code = err_obj
                            .and_then(|e| e.get("code"))
                            .and_then(Value::as_str)
                            .unwrap_or("CLAIM_MISMATCH")
                            .to_string();
                        let msg = err_obj
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or(
                                "User tab URL or title changed before claim. Verify with list_user_tabs; fail-closed without claiming.",
                            )
                            .to_string();
                        let details = err_obj.and_then(|e| e.get("details")).cloned();
                        return Err(AgyError {
                            code,
                            message: msg,
                            details,
                        });
                    }

                    dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;

                    let target_id = claim_val
                        .get("targetId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let url_str = claim_val
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or(&expected_url)
                        .to_string();

                    let existing_sid = attached_sessions
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&target_id).cloned());
                    let claimed_entry = self
                        .attach_and_register_target(
                            conn,
                            target_id,
                            existing_sid,
                            url_str,
                            false,
                            headless,
                            true,
                        )
                        .await?
                        .ok_or_else(|| {
                            AgyError::new("TAB_LIMIT", "Owned-tab limit was reached.")
                        })?;

                    if let Ok(mut ts) = claimed_entry.state.lock() {
                        ts.claimed_user_tab = true;
                        ts.keep_open = true;
                        ts.extension_tab_id = Some(chrome_tab_id);
                    }
                    let mut info = self.tab_info(&claimed_entry).await;
                    if let Some(obj) = info.as_object_mut() {
                        obj.insert(
                            "verification".to_string(),
                            Value::String("passed".to_string()),
                        );
                        obj.insert("delivery".to_string(), Value::String("sent".to_string()));
                    }
                    return Ok(info);
                }
                Some(UserTabCandidate::CdpTarget { target_id }) if !ext_backed => {
                    let already = self
                        .state
                        .lock()
                        .map(|s| s.target_to_tab.contains_key(&target_id))
                        .unwrap_or(false);
                    if already {
                        return Err(AgyError::new(
                            "TAB_ALREADY_CLAIMED",
                            "This tab is already registered in the current browser session.",
                        ));
                    }

                    let targets_res = conn
                        .send(None, "Target.getTargets", json!({}), 5000)
                        .await?;
                    let live_ti = targets_res
                        .get("targetInfos")
                        .and_then(Value::as_array)
                        .and_then(|arr| {
                            arr.iter().find(|t| {
                                t.get("targetId").and_then(Value::as_str)
                                    == Some(target_id.as_str())
                            })
                        })
                        .ok_or_else(|| {
                            AgyError::new(
                                "CLAIM_MISMATCH",
                                "Candidate user tab is missing or closed. Call list_user_tabs again.",
                            )
                        })?;

                    let raw_live_url = live_ti.get("url").and_then(Value::as_str).unwrap_or("");
                    let live_url = browser_url(raw_live_url).map_err(|_| {
                        AgyError::new(
                            "CLAIM_MISMATCH",
                            "Candidate user tab is not on a supported HTTP(S) URL.",
                        )
                    })?;
                    let live_title = live_ti.get("title").and_then(Value::as_str).unwrap_or("");

                    if live_url != expected_url || live_title != expected_title {
                        return Err(AgyError::with_details(
                            "CLAIM_MISMATCH",
                            "User tab URL or title changed before claim. Verify with list_user_tabs; fail-closed without claiming.",
                            json!({
                                "live_url": bounded(&live_url, 4000),
                                "live_title": bounded(live_title, 300)
                            }),
                        ));
                    }

                    dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;

                    let claimed_entry = self
                        .attach_and_register_target(
                            conn, target_id, None, live_url, false, headless, true,
                        )
                        .await?
                        .ok_or_else(|| {
                            AgyError::new("TAB_LIMIT", "Owned-tab limit was reached.")
                        })?;

                    if let Ok(mut ts) = claimed_entry.state.lock() {
                        ts.claimed_user_tab = true;
                        ts.keep_open = true;
                    }
                    let mut info = self.tab_info(&claimed_entry).await;
                    if let Some(obj) = info.as_object_mut() {
                        obj.insert(
                            "verification".to_string(),
                            Value::String("passed".to_string()),
                        );
                        obj.insert("delivery".to_string(), Value::String("sent".to_string()));
                    }
                    return Ok(info);
                }
                _ => {
                    return Err(AgyError::new(
                        "CLAIM_MISMATCH",
                        "Candidate user tab is missing or closed. Call list_user_tabs again.",
                    ));
                }
            }
        }

        if op == "new" {
            let target_url = browser_url(
                args.get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("about:blank"),
            )?;
            let want_keep_open = args.get("keep_open").and_then(Value::as_bool) == Some(true);

            // Reuse an already-open managed work tab in the same session when retrying the same HTTP(S) URL
            // (prevents duplicate tabs if a desktop_run workflow fails midway and retries `browser.openTab`).
            if let Some(want_norm) = normalize_dedup_url(&target_url) {
                let existing = self.open_tab_entries().into_iter().find(|entry| {
                    if entry.page.is_closed() {
                        return false;
                    }
                    let Ok(ts) = entry.state.lock() else {
                        return false;
                    };
                    if !ts.managed || ts.claimed_user_tab {
                        return false;
                    }
                    normalize_dedup_url(&entry.page.url()).as_deref() == Some(want_norm.as_str())
                        || ts
                            .initial_url
                            .as_deref()
                            .and_then(normalize_dedup_url)
                            .as_deref()
                            == Some(want_norm.as_str())
                });
                if let Some(reused) = existing {
                    dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
                    if want_keep_open {
                        if let Ok(mut ts) = reused.state.lock() {
                            ts.keep_open = true;
                        }
                    }
                    let _ = reused.page.bring_to_front().await;
                    let mut info = self.tab_info(&reused).await;
                    if let Some(obj) = info.as_object_mut() {
                        obj.insert("reused_tab".to_string(), Value::Bool(true));
                    }
                    return Ok(info);
                }
            }

            if self.open_tab_entries().len() >= 16 {
                return Err(AgyError::new(
                    "TAB_LIMIT",
                    "Close an owned tab before opening another.",
                ));
            }
            dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;

            let (conn, starter_tid, attached, headless, attached_sessions) = {
                let Ok(mut s) = self.state.lock() else {
                    return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
                };
                let Some(ref c) = s.conn else {
                    return Err(AgyError::new("BROWSER_DISCONNECTED", "Not connected."));
                };
                (
                    Arc::clone(c),
                    s.starter_target_id.take(),
                    s.attached,
                    s.headless,
                    Arc::clone(&s.attached_sessions),
                )
            };

            self.creating_tab.store(true, Ordering::SeqCst);
            let target_res: AgyResult<(String, Option<String>)> = match starter_tid {
                Some(tid) => Ok((tid, None)),
                None => conn
                    .send(
                        None,
                        "Target.createTarget",
                        json!({ "url": "about:blank" }),
                        timeout_ms,
                    )
                    .await
                    .and_then(|res| {
                        let tid = res
                            .get("targetId")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .ok_or_else(|| {
                                AgyError::new("CDP_ERROR", "Missing targetId from createTarget")
                            })?;
                        let direct_sid = res
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        if let Ok(mut g) = created_target_slot.lock() {
                            *g = Some((Arc::clone(&conn), tid.clone()));
                        }
                        if let Some(ref sid) = direct_sid {
                            if let Ok(mut map) = attached_sessions.lock() {
                                map.insert(tid.clone(), sid.clone());
                            }
                        }
                        Ok((tid, direct_sid))
                    }),
            };
            self.creating_tab.store(false, Ordering::SeqCst);

            let (tid, direct_sid) = target_res?;
            let effective_sid = direct_sid.or_else(|| {
                attached_sessions
                    .lock()
                    .ok()
                    .and_then(|m| m.get(&tid).cloned())
            });

            let tab_id_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let entry_slot: Arc<Mutex<Option<Arc<TabEntry>>>> = Arc::new(Mutex::new(None));
            let cbs = self.build_page_callbacks(Arc::clone(&tab_id_slot), Arc::clone(&entry_slot));

            let page = match CdpPage::attach_and_init(
                Arc::clone(&conn),
                tid.clone(),
                effective_sid,
                "about:blank".to_string(),
                !attached,
                headless,
                cbs,
            )
            .await
            {
                Ok(p) => p,
                Err(err) => {
                    if let Ok(mut g) = created_target_slot.lock() {
                        *g = None;
                    }
                    let _ = conn
                        .send(
                            None,
                            "Target.closeTarget",
                            json!({ "targetId": tid }),
                            3000,
                        )
                        .await;
                    return Err(err);
                }
            };

            if let Ok(mut g) = created_page_slot.lock() {
                *g = Some(Arc::clone(&page));
            }
            if let Ok(mut g) = created_target_slot.lock() {
                *g = None;
            }
            let cur_cancel = cancelled_code.lock().ok().and_then(|g| g.clone());
            if finishing.load(Ordering::SeqCst)
                || cur_cancel.is_some()
                || cancel_token.is_cancelled()
            {
                let _ = page.close_page().await;
                return Err(AgyError::new(
                    cur_cancel.unwrap_or_else(|| "CANCELLED".to_string()),
                    "Tab creation expired; the late work tab was closed.",
                ));
            }

            let Some(new_entry) = self.register_page(Arc::clone(&page), true).await else {
                return Err(AgyError::new(
                    "TAB_LIMIT",
                    "This new tab was closed because the owned-tab limit was reached.",
                ));
            };
            if let Ok(mut g) = tab_id_slot.lock() {
                *g = Some(new_entry.id.clone());
            }
            if let Ok(mut g) = entry_slot.lock() {
                *g = Some(Arc::clone(&new_entry));
            }
            if let Ok(mut g) = created_page_slot.lock() {
                *g = None;
            }

            if let Ok(mut ts) = new_entry.state.lock() {
                ts.initial_url = Some(target_url.clone());
                if args.get("keep_open").and_then(Value::as_bool) == Some(true) {
                    ts.keep_open = true;
                }
            }

            if target_url != "about:blank"
                && new_entry.page.goto(&target_url, timeout_ms).await.is_err()
            {
                if let Ok(mut ts) = new_entry.state.lock() {
                    ts.uncertain_code = Some("NAVIGATION_FAILED".to_string());
                }
                let mut info = self.tab_info(&new_entry).await;
                if let Some(obj) = info.as_object_mut() {
                    obj.insert(
                        "verification".to_string(),
                        Value::String("failed".to_string()),
                    );
                    obj.insert("delivery".to_string(), Value::String("sent".to_string()));
                    obj.insert(
                        "reason".to_string(),
                        Value::String(
                            "Navigation was not confirmed. Inspect this exact tab; it was not recreated."
                                .to_string(),
                        ),
                    );
                }
                return Ok(info);
            }

            let attached_now = self.state.lock().map(|s| s.attached).unwrap_or(false);
            if !headless && !attached_now {
                if let Ok(m) = new_entry
                    .page
                    .eval_main_json(PAGE_CUE_METRICS_FN, 1200)
                    .await
                {
                    let mut req = Map::new();
                    req.insert(
                        "operation".to_string(),
                        Value::String("promote_window".to_string()),
                    );
                    if let Some(t) = m
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                    {
                        req.insert("title".to_string(), Value::String(bounded(t, 280)));
                    }
                    req.insert(
                        "window_x".to_string(),
                        json!(js_math_round(
                            m.get("wx").and_then(Value::as_f64).unwrap_or(0.0)
                        )),
                    );
                    req.insert(
                        "window_y".to_string(),
                        json!(js_math_round(
                            m.get("wy").and_then(Value::as_f64).unwrap_or(0.0)
                        )),
                    );
                    req.insert(
                        "window_width".to_string(),
                        json!(js_math_round(
                            m.get("ww").and_then(Value::as_f64).unwrap_or(0.0)
                        )),
                    );
                    req.insert(
                        "window_height".to_string(),
                        json!(js_math_round(
                            m.get("wh").and_then(Value::as_f64).unwrap_or(0.0)
                        )),
                    );
                    let _ = self.call_bridge("presentation", Value::Object(req)).await;
                }
            }

            let mut info = self.tab_info(&new_entry).await;
            if let Some(obj) = info.as_object_mut() {
                obj.insert(
                    "verification".to_string(),
                    Value::String("passed".to_string()),
                );
                obj.insert("delivery".to_string(), Value::String("sent".to_string()));
            }
            return Ok(info);
        }

        let entry = entry_opt.ok_or_else(|| {
            AgyError::invalid_argument("tab_id is required for this browser_tabs operation.")
        })?;

        if op == "mark_deliverable" {
            let keep = args
                .get("keep_open")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if let Ok(mut ts) = entry.state.lock() {
                ts.keep_open = keep;
            }
            let mut info = self.tab_info(entry).await;
            if let Some(obj) = info.as_object_mut() {
                obj.insert("deliverable".to_string(), Value::Bool(keep));
                obj.insert(
                    "verification".to_string(),
                    Value::String("passed".to_string()),
                );
            }
            return Ok(info);
        }

        if op == "info" {
            return Ok(self.tab_info(entry).await);
        }
        if op == "adopt" {
            let _ = browser_url(&entry.page.url())?;
            if let Ok(mut ts) = entry.state.lock() {
                ts.managed = true;
            }
            return Ok(self.tab_info(entry).await);
        }
        if op == "close" {
            dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
            self.close_tab_safely(entry).await?;
            return Ok(json!({
                "tab_id": entry.id,
                "closed": true,
                "verification": "passed"
            }));
        }
        if op == "reconcile" {
            let can_reconcile = entry
                .state
                .lock()
                .map(|ts| ts.uncertain_code.is_some() && ts.fresh_read)
                .unwrap_or(false);
            if !can_reconcile {
                return Err(AgyError::new(
                    "FRESH_READ_REQUIRED",
                    "Inspect this tab after its uncertain action before reconciling.",
                ));
            }
            if let Ok(mut ts) = entry.state.lock() {
                ts.uncertain_code = None;
            }
            let note = args
                .get("recovery_note")
                .and_then(Value::as_str)
                .unwrap_or("");
            return Ok(json!({
                "tab_id": entry.id,
                "reconciled": true,
                "note": note
            }));
        }

        Self::ensure_tab_ready(entry)?;

        if op == "activate" {
            dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
            let prev_presented = self
                .state
                .lock()
                .ok()
                .and_then(|s| s.presented_tab_id.clone());
            if let Some(prev_id) = prev_presented {
                if prev_id != entry.id {
                    let _ = self
                        .call_bridge(
                            "presentation",
                            json!({
                                "operation": "tab_visibility",
                                "tab_id": prev_id,
                                "visible": false
                            }),
                        )
                        .await;
                }
            }
            let (headless_now, attached_now, ext_backed_now, conn_opt) = self
                .state
                .lock()
                .map(|s| (s.headless, s.attached, s.extension_backed, s.conn.clone()))
                .unwrap_or((false, false, false, None));
            if ext_backed_now {
                if let Some(c) = conn_opt {
                    let _ = c
                        .send(
                            None,
                            "Target.activateTarget",
                            json!({ "targetId": entry.page.target_id }),
                            4000,
                        )
                        .await;
                }
            } else {
                entry.page.bring_to_front().await?;
                entry.tab_visible.store(true, Ordering::SeqCst);
            }
            if !headless_now && !attached_now {
                if let Ok(m) = entry.page.eval_main_json(PAGE_CUE_METRICS_FN, 1200).await {
                    let mut req = Map::new();
                    req.insert(
                        "operation".to_string(),
                        Value::String("promote_window".to_string()),
                    );
                    if let Some(t) = m
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                    {
                        req.insert("title".to_string(), Value::String(bounded(t, 280)));
                    }
                    req.insert(
                        "window_x".to_string(),
                        json!(js_math_round(
                            m.get("wx").and_then(Value::as_f64).unwrap_or(0.0)
                        )),
                    );
                    req.insert(
                        "window_y".to_string(),
                        json!(js_math_round(
                            m.get("wy").and_then(Value::as_f64).unwrap_or(0.0)
                        )),
                    );
                    req.insert(
                        "window_width".to_string(),
                        json!(js_math_round(
                            m.get("ww").and_then(Value::as_f64).unwrap_or(0.0)
                        )),
                    );
                    req.insert(
                        "window_height".to_string(),
                        json!(js_math_round(
                            m.get("wh").and_then(Value::as_f64).unwrap_or(0.0)
                        )),
                    );
                    let _ = self.call_bridge("presentation", Value::Object(req)).await;
                }
            }
            let mut info = self.tab_info(entry).await;
            if let Some(obj) = info.as_object_mut() {
                obj.insert("activation_requested".to_string(), Value::Bool(true));
            }
            return Ok(info);
        }

        match op {
            "navigate" => {
                let url = browser_url(args.get("url").and_then(Value::as_str).unwrap_or(""))?;
                dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
                entry.page.goto(&url, timeout_ms).await?;
            }
            "back" => {
                dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
                entry.page.go_back(timeout_ms).await?;
            }
            "forward" => {
                dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
                entry.page.go_forward(timeout_ms).await?;
            }
            "reload" => {
                dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
                entry.page.reload(timeout_ms).await?;
            }
            _ => {
                return Err(AgyError::invalid_argument(
                    "Unsupported browser_tabs operation.",
                ));
            }
        }

        entry.invalidate().await;
        let mut info = self.tab_info(entry).await;
        if let Some(obj) = info.as_object_mut() {
            obj.insert(
                "verification".to_string(),
                Value::String("passed".to_string()),
            );
            obj.insert("delivery".to_string(), Value::String("sent".to_string()));
        }
        Ok(info)
    }

    async fn close_tab_safely(&self, entry: &Arc<TabEntry>) -> AgyResult<()> {
        // In isolated mode, if closing the last remaining open tab, keep a blank starter target alive so Chrome doesn't exit!
        let need_standby = {
            let Ok(s) = self.state.lock() else {
                return entry.page.close_page().await;
            };
            let open_cnt = s.tabs.values().filter(|t| !t.page.is_closed()).count();
            !s.attached && s.starter_target_id.is_none() && open_cnt <= 1
        };
        if need_standby {
            self.creating_tab.store(true, Ordering::SeqCst);
            if let Ok(res) = entry
                .page
                .conn
                .send(
                    None,
                    "Target.createTarget",
                    json!({ "url": "about:blank" }),
                    3000,
                )
                .await
            {
                if let Some(tid) = res.get("targetId").and_then(Value::as_str) {
                    if let Ok(mut s) = self.state.lock() {
                        s.starter_target_id = Some(tid.to_string());
                    }
                }
            }
            self.creating_tab.store(false, Ordering::SeqCst);
        }
        entry.page.close_page().await
    }

    fn save_ref(
        &self,
        entry: &Arc<TabEntry>,
        handle: RemoteElementHandle,
        info: &ElementInfo,
    ) -> String {
        let seq = self.ref_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let ref_id = format!("b{seq}");
        let rev = entry.revision.load(Ordering::SeqCst);
        let saved = SavedRef {
            handle,
            identity: info.identity(),
            expires_at_ms: now_epoch_ms() + 60_000,
            revision: rev,
        };
        if let Ok(mut ts) = entry.state.lock() {
            ts.refs.insert(ref_id.clone(), saved);
            ts.ref_order.push(ref_id.clone());
        }
        ref_id
    }

    async fn prune_refs(&self, entry: &Arc<TabEntry>) {
        let now = now_epoch_ms();
        let mut to_release = Vec::new();
        if let Ok(mut ts) = entry.state.lock() {
            let expired: Vec<String> = ts
                .refs
                .iter()
                .filter(|(_, r)| r.expires_at_ms < now)
                .map(|(k, _)| k.clone())
                .collect();
            for k in expired {
                if let Some(r) = ts.refs.remove(&k) {
                    to_release.push(r.handle);
                }
                ts.ref_order.retain(|x| x != &k);
            }
            while ts.refs.len() >= 400 && !ts.ref_order.is_empty() {
                let oldest_k = ts.ref_order.remove(0);
                if let Some(r) = ts.refs.remove(&oldest_k) {
                    to_release.push(r.handle);
                }
            }
        }
        for h in to_release {
            entry.page.release_handle(&h).await;
        }
    }

    async fn collect_not_found_candidates(
        &self,
        entry: &Arc<TabEntry>,
        frame: &FrameRecord,
        spec: &Value,
    ) -> Vec<Value> {
        let hint = spec
            .get("name")
            .or_else(|| spec.get("text"))
            .or_else(|| spec.get("test_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let want_role = spec
            .get("role")
            .and_then(Value::as_str)
            .map(Value::from)
            .unwrap_or(Value::Null);

        let Ok(res) = entry
            .page
            .call_in_frame(
                frame,
                NOT_FOUND_CANDIDATES_FN,
                &json!({
                    "selector": INTERACTIVE_SELECTOR,
                    "wantRole": want_role,
                    "hint": hint
                }),
                false,
                false,
                Some("agy-refs"),
                3500,
            )
            .await
        else {
            return Vec::new();
        };
        let Some(arr_oid) = res.get("objectId").and_then(Value::as_str) else {
            return Vec::new();
        };
        let handles = entry
            .page
            .unpack_element_array(frame, arr_oid)
            .await
            .unwrap_or_default();
        entry
            .page
            .release_object(&frame.cdp_session_id, arr_oid)
            .await;
        self.prune_refs(entry).await;

        let mut out = Vec::new();
        for h in handles {
            match entry.page.element_info(&h).await {
                Ok(Some(info)) if !info.password => {
                    let ref_id = self.save_ref(entry, h, &info);
                    out.push(json!({
                        "ref": ref_id,
                        "role": info.role,
                        "name": info.name,
                        "bounds": info.bounds
                    }));
                }
                _ => {
                    entry.page.release_handle(&h).await;
                }
            }
        }
        out
    }

    async fn resolve_target(
        &self,
        entry: &Arc<TabEntry>,
        args: &Value,
        allow_body_root: bool,
        include_candidates: bool,
    ) -> AgyResult<(RemoteElementHandle, ElementInfo, bool)> {
        if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
            let cur_rev = entry.revision.load(Ordering::SeqCst);
            let saved = entry
                .state
                .lock()
                .ok()
                .and_then(|ts| ts.refs.get(ref_id).cloned());
            let Some(saved) = saved else {
                return Err(AgyError::new(
                    "STALE_BROWSER_REF",
                    "Reference is expired or belongs to another tab/navigation. Read the chosen tab again.",
                ));
            };
            if saved.expires_at_ms < now_epoch_ms() || saved.revision != cur_rev {
                return Err(AgyError::new(
                    "STALE_BROWSER_REF",
                    "Reference is expired or belongs to another tab/navigation. Read the chosen tab again.",
                ));
            }
            let current = entry.page.element_info(&saved.handle).await.ok().flatten();
            let Some(current) = current else {
                return Err(AgyError::new(
                    "STALE_BROWSER_REF",
                    "Element identity changed; no replacement target was selected.",
                ));
            };
            if current.identity() != saved.identity {
                return Err(AgyError::new(
                    "STALE_BROWSER_REF",
                    "Element identity changed; no replacement target was selected.",
                ));
            }
            return Ok((saved.handle, current, false));
        }

        let spec_opt = args.get("locator");
        let frame_id = spec_opt
            .and_then(|s| s.get("frame_id"))
            .and_then(Value::as_str);
        let frame = entry.page.resolve_frame_record(frame_id).await?;
        let exact = spec_opt
            .and_then(|s| s.get("exact"))
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let query_spec = match spec_opt {
            None => {
                if !allow_body_root {
                    return Err(AgyError::invalid_argument("An element target is required."));
                }
                json!({ "mode": "body" })
            }
            Some(s) => {
                if let Some(role) = s.get("role").and_then(Value::as_str) {
                    json!({
                        "mode": "role",
                        "role": role,
                        "name": s.get("name").cloned().unwrap_or(Value::Null),
                        "exact": exact
                    })
                } else if let Some(tid) = s.get("test_id").and_then(Value::as_str) {
                    json!({
                        "mode": "test_id",
                        "test_id": tid
                    })
                } else if let Some(txt) = s.get("text").and_then(Value::as_str) {
                    json!({
                        "mode": "text",
                        "text": txt,
                        "exact": exact
                    })
                } else if let Some(sel) = s.get("selector").and_then(Value::as_str) {
                    json!({
                        "mode": "selector",
                        "selector": sel
                    })
                } else {
                    return Err(AgyError::invalid_argument("Invalid locator specification."));
                }
            }
        };

        let mut handles = self
            .query_locator_handles(entry, &frame, &query_spec)
            .await?;

        // Fallback matching for Vietnamese diacritics (`!exact`) or NFC/NFD normalization (`exact`)
        if handles.is_empty() {
            if let Some(s) = spec_opt {
                let raw_text = s
                    .get("name")
                    .or_else(|| s.get("text"))
                    .and_then(Value::as_str);
                if let Some(raw) = raw_text {
                    if !exact {
                        if let Some(rx_pat) = build_diacritic_regex_pattern(raw) {
                            let mut fb_spec = query_spec.clone();
                            fb_spec["regex_pattern"] = Value::String(rx_pat);
                            let fb_handles =
                                self.query_locator_handles(entry, &frame, &fb_spec).await?;
                            if !fb_handles.is_empty() {
                                handles = fb_handles;
                            }
                        }
                    } else {
                        let nfc: String = raw.nfc().collect();
                        let alt: String = if raw == nfc { raw.nfd().collect() } else { nfc };
                        if alt != raw {
                            let mut alt_spec = query_spec.clone();
                            if s.get("role").is_some() {
                                alt_spec["name"] = Value::String(alt);
                            } else {
                                alt_spec["text"] = Value::String(alt);
                            }
                            let alt_handles =
                                self.query_locator_handles(entry, &frame, &alt_spec).await?;
                            if !alt_handles.is_empty() {
                                handles = alt_handles;
                            }
                        }
                    }
                }
            }
        }

        let count = handles.len();
        if count != 1 {
            if count > 1 {
                let mut candidates = Vec::new();
                if include_candidates {
                    self.prune_refs(entry).await;
                    let mut iter = handles.into_iter();
                    for h in iter.by_ref().take(8) {
                        match entry.page.element_info(&h).await {
                            Ok(Some(info)) if !info.password => {
                                let ref_id = self.save_ref(entry, h, &info);
                                candidates.push(json!({
                                    "ref": ref_id,
                                    "role": info.role,
                                    "name": info.name,
                                    "bounds": info.bounds
                                }));
                            }
                            _ => {
                                entry.page.release_handle(&h).await;
                            }
                        }
                    }
                    for rest in iter {
                        entry.page.release_handle(&rest).await;
                    }
                } else {
                    for h in handles {
                        entry.page.release_handle(&h).await;
                    }
                }

                let mut det = Map::new();
                det.insert(
                    "delivery".to_string(),
                    Value::String("not_sent".to_string()),
                );
                det.insert("replayed_actions".to_string(), json!(0));
                det.insert("match_count".to_string(), json!(count));
                if !candidates.is_empty() {
                    det.insert("candidates".to_string(), Value::Array(candidates));
                }
                return Err(AgyError::with_details(
                    "AMBIGUOUS_TARGET",
                    "Several elements match; choose a specific candidate ref or narrow the locator. No first/nth target was silently chosen.",
                    Value::Object(det),
                ));
            }

            let candidates = if include_candidates {
                if let Some(s) = spec_opt {
                    self.collect_not_found_candidates(entry, &frame, s).await
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            let mut det = Map::new();
            det.insert(
                "delivery".to_string(),
                Value::String("not_sent".to_string()),
            );
            det.insert("replayed_actions".to_string(), json!(0));
            det.insert("match_count".to_string(), json!(0));
            if !candidates.is_empty() {
                det.insert("candidates".to_string(), Value::Array(candidates));
            }
            return Err(AgyError::with_details(
                "TARGET_NOT_FOUND",
                "No element matches this locator in the selected tab/frame.",
                Value::Object(det),
            ));
        }

        let Some(handle) = handles.into_iter().next() else {
            return Err(AgyError::new(
                "TARGET_NOT_FOUND",
                "No element matches this locator in the selected tab/frame.",
            ));
        };
        let Some(info) = entry.page.element_info(&handle).await? else {
            entry.page.release_handle(&handle).await;
            return Err(AgyError::new("STALE_BROWSER_REF", "Target detached."));
        };
        Ok((handle, info, true))
    }

    async fn query_locator_handles(
        &self,
        entry: &Arc<TabEntry>,
        frame: &FrameRecord,
        query_spec: &Value,
    ) -> AgyResult<Vec<RemoteElementHandle>> {
        let res = entry
            .page
            .call_in_frame(
                frame,
                LOCATOR_QUERY_FN,
                query_spec,
                false,
                false,
                Some("agy-refs"),
                5000,
            )
            .await?;
        let Some(arr_oid) = res.get("objectId").and_then(Value::as_str) else {
            return Ok(Vec::new());
        };
        let handles = entry.page.unpack_element_array(frame, arr_oid).await?;
        entry
            .page
            .release_object(&frame.cdp_session_id, arr_oid)
            .await;
        Ok(handles)
    }

    async fn read_stamp(&self, entry: &Arc<TabEntry>) -> AgyResult<PageStamp> {
        let existing_oid = entry
            .state
            .lock()
            .ok()
            .and_then(|ts| ts.stamp_object_id.clone());
        let sid = entry.page.main_session_id.clone();

        if let Some(oid) = existing_oid {
            if let Ok(remote) = entry
                .page
                .call_on_object_raw(&sid, &oid, STAMP_READ_FN, None, true, false, None, 2500)
                .await
            {
                if let Some(val) = remote.get("value") {
                    if let Ok(stamp) = serde_json::from_value::<PageStamp>(val.clone()) {
                        return Ok(stamp);
                    }
                }
            }
        }

        let main_frame = entry.page.resolve_frame_record(None).await?;
        let new_oid = entry
            .page
            .eval_in_frame_handle(&main_frame, STAMP_INIT_FN, "agy-stamp", 2500)
            .await?;
        if let Ok(mut ts) = entry.state.lock() {
            ts.stamp_object_id = Some(new_oid.clone());
        }
        let remote = entry
            .page
            .call_on_object_raw(&sid, &new_oid, STAMP_READ_FN, None, true, false, None, 2500)
            .await?;
        let val = remote.get("value").cloned().unwrap_or(Value::Null);
        serde_json::from_value::<PageStamp>(val)
            .map_err(|e| AgyError::new("BROWSER_ERROR", format!("Failed reading page stamp: {e}")))
    }

    async fn run_tab_ocr(
        &self,
        entry: &Arc<TabEntry>,
        language: Option<&str>,
        timeout_ms: u64,
    ) -> AgyResult<(PageStamp, u64, Value)> {
        let state = self.read_stamp(entry).await?;
        let revision = entry.revision.load(Ordering::SeqCst);
        let bytes = entry.page.capture_css_screenshot(timeout_ms).await?;
        let after_state = self.read_stamp(entry).await?;
        if entry.revision.load(Ordering::SeqCst) != revision || state != after_state {
            return Err(AgyError::new(
                "CAPTURE_CHANGED",
                "The page changed during OCR capture. Read again.",
            ));
        }

        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let mut req = Map::new();
        req.insert("png_base64".to_string(), Value::String(b64));
        if let Some(lang) = language {
            req.insert("language".to_string(), Value::String(lang.to_string()));
        }
        req.insert("timeout_ms".to_string(), json!(timeout_ms.clamp(500, 8000)));

        let scan = self
            .call_bridge("ocr", Value::Object(req))
            .await
            .map_err(|e| AgyError {
                code: if e.code.is_empty() {
                    "OCR_FAILED".to_string()
                } else {
                    e.code
                },
                message: if e.message.is_empty() {
                    "Local Windows OCR failed on tab.".to_string()
                } else {
                    e.message
                },
                details: e.details,
            })?;
        Ok((state, revision, scan))
    }

    fn match_ocr_phrases(
        phrases: &[OcrPhrase],
        query: &str,
        exact: bool,
    ) -> Vec<(usize, OcrPhrase)> {
        let clean_q: String = query.split_whitespace().collect::<Vec<_>>().join(" ");
        if clean_q.is_empty() {
            return Vec::new();
        }
        let lower_q = clean_q.to_lowercase();
        let folded_q = fold_ocr(&clean_q);

        let direct: Vec<OcrPhrase> = phrases
            .iter()
            .filter(|p| {
                let clean_p: String = p.text.split_whitespace().collect::<Vec<_>>().join(" ");
                if exact {
                    clean_p.to_lowercase() == lower_q
                } else {
                    clean_p.to_lowercase().contains(&lower_q)
                        || (!folded_q.is_empty() && fold_ocr(&clean_p).contains(&folded_q))
                }
            })
            .cloned()
            .collect();

        if !direct.is_empty() || !exact || folded_q.is_empty() {
            return direct.into_iter().enumerate().collect();
        }

        phrases
            .iter()
            .filter(|p| fold_ocr(&p.text) == folded_q)
            .cloned()
            .enumerate()
            .collect()
    }

    async fn read_live(entry: &Arc<TabEntry>, args: &Value, timeout_ms: u64) -> AgyResult<Value> {
        let started = Instant::now();
        let epoch = entry.revision.load(Ordering::SeqCst);
        let url = entry.page.url();
        let limit = args["max_chars"].as_u64().unwrap_or(1800).clamp(100, 50000) as usize;
        let tail = args["tail"].as_bool().unwrap_or(false);
        let after = args["after"].as_str();
        let old = entry.state.lock().ok().and_then(|st| {
            st.live
                .as_ref()
                .filter(|s| {
                    Some(s.id.as_str()) == after
                        && s.limit == limit
                        && s.tail == tail
                        && s.url == url
                })
                .cloned()
        });
        let wait = args["wait_ms"]
            .as_u64()
            .unwrap_or(0)
            .min(5000)
            .min(timeout_ms.saturating_sub(100));
        let frame = entry.page.resolve_frame_record(None).await?;
        let result = entry
            .page
            .call_in_frame(
                &frame,
                crate::live::READ,
                &json!({"limit":limit, "tail":tail, "signal":old.as_ref().map(|s| s.signal),
                    "wait":if old.is_some() {wait} else {0}}),
                true,
                true,
                None,
                timeout_ms,
            )
            .await?;
        let data = &result["value"];
        let bad = || AgyError::new("BROWSER_ERROR", "Invalid live text response.");
        let text = data["text"]
            .as_str()
            .filter(|s| s.len() <= limit * 4)
            .ok_or_else(bad)?;
        let mut current = crate::live::Sample::new(
            text.to_owned(),
            data["clipped"].as_bool().ok_or_else(bad)?,
            data["signal"].as_u64().ok_or_else(bad)?,
            tail,
            limit,
            url,
        );
        let mut out = current.reply(old.as_ref());
        out["revision"] = json!(current.id);
        if current.clipped {
            out["truncated"] = json!(true);
        }
        if after.is_some() && old.is_none() {
            out["reset"] = json!(true);
        }
        out["elapsed_ms"] = json!(started.elapsed().as_millis());
        let mut state = entry.state.lock().map_err(|_| bad())?;
        if epoch != entry.revision.load(Ordering::SeqCst) || current.url != entry.page.url() {
            return Err(AgyError::new(
                "STALE_BROWSER_REF",
                "Page changed during live read. Read again.",
            ));
        }
        state.live = Some(current);
        Ok(out)
    }

    async fn handle_read(
        &self,
        entry: &Arc<TabEntry>,
        args: &Value,
        timeout_ms: u64,
    ) -> AgyResult<Value> {
        if args["operation"] == "live" {
            return Self::read_live(entry, args, timeout_ms).await;
        }
        self.prune_refs(entry).await;
        let op = args.get("operation").and_then(Value::as_str).unwrap_or("");
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
        let max_chars = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .unwrap_or(16000) as usize;
        let include_text = args
            .get("include_text")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        if op == "ocr" {
            let language = args.get("language").and_then(Value::as_str);
            let (state, revision, scan) = self.run_tab_ocr(entry, language, timeout_ms).await?;
            let raw_phrases = scan
                .get("phrases")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let phrases: Vec<OcrPhrase> = raw_phrases
                .iter()
                .filter_map(|v| serde_json::from_value::<OcrPhrase>(v.clone()).ok())
                .collect();

            let max_marks = args
                .get("max_marks")
                .or_else(|| args.get("limit"))
                .and_then(Value::as_u64)
                .unwrap_or(100) as usize;

            let mut marks_map = HashMap::new();
            let mut marks_json = Vec::new();
            for (i, p) in phrases.iter().take(max_marks).enumerate() {
                let mark_num = (i + 1) as u32;
                let b = p.bounds.unwrap_or(IntBounds {
                    x: js_math_round(p.x),
                    y: js_math_round(p.y),
                    width: 8,
                    height: 8,
                });
                marks_map.insert(
                    mark_num,
                    CaptureMarkEntry {
                        x: p.x,
                        y: p.y,
                        role: "ocr_text".to_string(),
                        name: p.text.clone(),
                        bounds: b,
                    },
                );
                marks_json.push(json!({
                    "mark": mark_num,
                    "text": p.text,
                    "bounds": p.bounds
                }));
            }

            let sw = (state.width.max(1)) as u32;
            let sh = (state.height.max(1)) as u32;
            let fitted_w = sw.min(1600);
            let scale = (fitted_w as f64) / (sw as f64);
            let fitted_h = 1u32.max(js_math_round((sh as f64) * scale) as u32);
            let capture_id = format!("bcap-{}", Uuid::new_v4());

            if let Ok(mut ts) = entry.state.lock() {
                ts.captures.clear();
                ts.captures.insert(
                    capture_id.clone(),
                    SavedCapture {
                        state,
                        revision,
                        width: fitted_w,
                        height: fitted_h,
                        scale_x: (sw as f64) / (fitted_w as f64),
                        scale_y: (sh as f64) / (fitted_h as f64),
                        expires_at_ms: now_epoch_ms() + 10_000,
                        marks: Some(marks_map),
                        ocr_phrases: Some(phrases.clone()),
                    },
                );
                ts.fresh_read = true;
            }

            let full_text = scan.get("text").and_then(Value::as_str).unwrap_or("");
            let mut out = self.tab_info(entry).await;
            if let Some(obj) = out.as_object_mut() {
                obj.insert(
                    "source".to_string(),
                    Value::String("windows_ocr".to_string()),
                );
                obj.insert("capture_id".to_string(), Value::String(capture_id));
                obj.insert("expires_in_ms".to_string(), json!(10000));
                obj.insert(
                    "language".to_string(),
                    scan.get("language").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "available_languages".to_string(),
                    scan.get("available_languages")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                );
                obj.insert(
                    "text".to_string(),
                    Value::String(if include_text {
                        bounded(full_text, max_chars)
                    } else {
                        String::new()
                    }),
                );
                obj.insert(
                    "text_complete".to_string(),
                    Value::Bool(
                        include_text
                            && full_text.encode_utf16().count() <= max_chars
                            && phrases.len() <= max_marks,
                    ),
                );
                obj.insert(
                    "line_count".to_string(),
                    scan.get("line_count").cloned().unwrap_or_else(|| json!(0)),
                );
                obj.insert(
                    "word_count".to_string(),
                    scan.get("word_count").cloned().unwrap_or_else(|| json!(0)),
                );
                obj.insert("marks".to_string(), Value::Array(marks_json));
                obj.insert("image_count".to_string(), json!(0));
                obj.insert(
                    "ocr_ms".to_string(),
                    scan.get("elapsed_ms").cloned().unwrap_or_else(|| json!(0)),
                );
                obj.insert(
                    "elapsed_ms".to_string(),
                    scan.get("elapsed_ms").cloned().unwrap_or_else(|| json!(0)),
                );
                obj.insert(
                    "scope".to_string(),
                    Value::String(
                        "local Windows.Media.Ocr on owned tab viewport in RAM (zero image tokens)"
                            .to_string(),
                    ),
                );
            }
            return Ok(out);
        }

        // Refresh frame tree so cross-origin & same-origin iframes are up to date
        entry.page.refresh_frame_tree().await;

        let (root_handle, root_info, root_owned) =
            self.resolve_target(entry, args, true, true).await?;

        let read_outcome = async {
            if root_info.password {
                return Err(AgyError::new(
                    "PASSWORD_FIELD",
                    "Password content is excluded.",
                ));
            }
            let text_data = entry
                .page
                .call_on_handle_json(
                    &root_handle,
                    READ_TEXT_AND_SCROLL_FN,
                    Some(&json!({ "max": max_chars, "includeText": include_text })),
                    false,
                    timeout_ms,
                )
                .await?;

            let raw_text = text_data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let text_len = text_data
                .get("length")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let scroll = text_data.get("scroll").cloned().unwrap_or_else(|| json!({}));

            let (frame_recs, total_frames) = entry.page.list_frames();
            let frames_json: Vec<Value> = frame_recs
                .iter()
                .map(|f| {
                    json!({
                        "frame_id": f.agy_frame_id,
                        "name": bounded(&f.name, 100),
                        "url": bounded(&f.url, 2000),
                        "main": f.is_main
                    })
                })
                .collect();

            let mut result = self.tab_info(entry).await;
            if let Some(obj) = result.as_object_mut() {
                obj.insert("source".to_string(), Value::String("dom".to_string()));
                obj.insert(
                    "text".to_string(),
                    Value::String(if include_text {
                        bounded(raw_text, max_chars)
                    } else {
                        String::new()
                    }),
                );
                obj.insert(
                    "text_complete".to_string(),
                    Value::Bool(include_text && text_len <= max_chars),
                );
                if !include_text {
                    obj.insert("text_omitted".to_string(), Value::Bool(true));
                }
                obj.insert("scroll".to_string(), scroll);
                obj.insert("frames".to_string(), Value::Array(frames_json));
                obj.insert(
                    "frames_complete".to_string(),
                    Value::Bool(total_frames <= 80),
                );
                obj.insert(
                    "scope".to_string(),
                    Value::String(
                        "selected DOM root/frame; bounds are relative to that frame viewport; other frames are listed, not flattened"
                            .to_string(),
                    ),
                );
                obj.insert("image_count".to_string(), json!(0));
            }

            if op == "snapshot" {
                let mut batch_remote = entry
                    .page
                    .call_on_object_raw(
                        &root_handle.cdp_session_id,
                        &root_handle.object_id,
                        SNAPSHOT_WALK_FN,
                        Some(&json!({
                            "selector": INTERACTIVE_SELECTOR,
                            "limit": limit
                        })),
                        false,
                        false,
                        Some("agy-tmp"),
                        timeout_ms,
                    )
                    .await?;

                let mut batch_oid = batch_remote
                    .get("objectId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AgyError::new("BROWSER_ERROR", "Missing snapshot batch objectId"))?
                    .to_string();

                let mut meta_remote = entry
                    .page
                    .call_on_object_raw(
                        &root_handle.cdp_session_id,
                        &batch_oid,
                        "function() { return this.meta; }",
                        None,
                        true,
                        false,
                        None,
                        3500,
                    )
                    .await?;
                let mut meta_val = meta_remote.get("value").cloned().unwrap_or_default();
                let mut complete = meta_val
                    .get("complete")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let mut infos_arr = meta_val
                    .get("infos")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();

                // Sparse-DOM hydration probe: if a SPA page has substantial text or is still loading
                // yet yielded < 5 interactive controls, pause 90ms and re-snapshot once.
                if infos_arr.len() < 5
                    && args.get("ref").is_none()
                    && args.get("locator").is_none()
                    && !entry.page.has_dialog()
                {
                    let probe = entry
                        .page
                        .eval_main_json(
                            "({ rs: document.readyState, len: (document.body?.innerText || '').length })",
                            400,
                        )
                        .await
                        .ok();
                    let sparse_spa = probe.as_ref().is_some_and(|p| {
                        p.get("rs").and_then(Value::as_str) != Some("complete")
                            || p.get("len").and_then(Value::as_u64).unwrap_or(0) >= 2000
                    });
                    if sparse_spa {
                        entry
                            .page
                            .release_object(&root_handle.cdp_session_id, &batch_oid)
                            .await;
                        tokio::time::sleep(Duration::from_millis(90)).await;
                        batch_remote = entry
                            .page
                            .call_on_object_raw(
                                &root_handle.cdp_session_id,
                                &root_handle.object_id,
                                SNAPSHOT_WALK_FN,
                                Some(&json!({
                                    "selector": INTERACTIVE_SELECTOR,
                                    "limit": limit
                                })),
                                false,
                                false,
                                Some("agy-tmp"),
                                timeout_ms,
                            )
                            .await?;
                        batch_oid = batch_remote
                            .get("objectId")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                AgyError::new("BROWSER_ERROR", "Missing snapshot batch objectId")
                            })?
                            .to_string();
                        meta_remote = entry
                            .page
                            .call_on_object_raw(
                                &root_handle.cdp_session_id,
                                &batch_oid,
                                "function() { return this.meta; }",
                                None,
                                true,
                                false,
                                None,
                                3500,
                            )
                            .await?;
                        meta_val = meta_remote.get("value").cloned().unwrap_or_default();
                        complete = meta_val
                            .get("complete")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        infos_arr = meta_val
                            .get("infos")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                    }
                }

                let els_remote = entry
                    .page
                    .call_on_object_raw(
                        &root_handle.cdp_session_id,
                        &batch_oid,
                        "function() { return this.elements; }",
                        None,
                        false,
                        false,
                        Some("agy-refs"),
                        3500,
                    )
                    .await?;
                let els_oid = els_remote
                    .get("objectId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();

                let root_frame = FrameRecord {
                    cdp_frame_id: root_handle.cdp_frame_id.clone(),
                    agy_frame_id: root_handle.agy_frame_id.clone(),
                    parent_cdp_id: None,
                    cdp_session_id: root_handle.cdp_session_id.clone(),
                    default_context_id: None,
                    name: String::new(),
                    url: String::new(),
                    is_main: false,
                    detached: false,
                };
                let el_handles = if els_oid.is_empty() {
                    Vec::new()
                } else {
                    entry.page.unpack_element_array(&root_frame, &els_oid).await?
                };

                entry
                    .page
                    .release_object(&root_handle.cdp_session_id, &els_oid)
                    .await;
                entry
                    .page
                    .release_object(&root_handle.cdp_session_id, &batch_oid)
                    .await;

                let mut items = Vec::new();
                let mut item_depths: Vec<(usize, Option<String>)> = Vec::new();
                let mut snap_map: HashMap<String, Value> = HashMap::new();

                for (i, h) in el_handles.into_iter().enumerate() {
                    let Some(info_val) = infos_arr.get(i) else {
                        entry.page.release_handle(&h).await;
                        continue;
                    };
                    let Ok(parsed_info) = serde_json::from_value::<ElementInfo>(info_val.clone())
                    else {
                        entry.page.release_handle(&h).await;
                        continue;
                    };
                    let occluded = info_val
                        .get("occluded")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let depth = info_val
                        .get("depth")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;

                    let ref_id = self.save_ref(entry, h, &parsed_info);
                    let mut item_map = Map::new();
                    item_map.insert("ref".to_string(), Value::String(ref_id));
                    item_map.insert("role".to_string(), Value::String(parsed_info.role.clone()));
                    item_map.insert("name".to_string(), Value::String(parsed_info.name.clone()));
                    if let Some(ref val) = parsed_info.value {
                        item_map.insert("value".to_string(), Value::String(val.clone()));
                    }
                    if let Some(chk) = parsed_info.checked {
                        item_map.insert("checked".to_string(), Value::Bool(chk));
                    }
                    if parsed_info.disabled {
                        item_map.insert("disabled".to_string(), Value::Bool(true));
                    }
                    if occluded {
                        item_map.insert("occluded".to_string(), Value::Bool(true));
                    }
                    if parsed_info.password {
                        item_map.insert("password".to_string(), Value::Bool(true));
                    }
                    item_map.insert(
                        "bounds".to_string(),
                        serde_json::to_value(parsed_info.bounds).unwrap_or_default(),
                    );

                    let item_val = Value::Object(item_map);
                    let key = format!(
                        "{}|{}|{},{}",
                        parsed_info.role,
                        parsed_info.name,
                        parsed_info.bounds.x,
                        parsed_info.bounds.y
                    );
                    snap_map.entry(key).or_insert_with(|| item_val.clone());
                    items.push(item_val);
                    item_depths.push((depth, None));
                }

                let mut iframes_complete = true;
                if args.get("include_iframes").and_then(Value::as_bool) == Some(true)
                    && args.get("ref").is_none()
                    && args.get("locator").is_none()
                    && items.len() < limit
                {
                    let child_frames: Vec<FrameRecord> = frame_recs
                        .into_iter()
                        .filter(|f| !f.is_main && !f.detached)
                        .take(10)
                        .collect();

                    for cf in child_frames {
                        if items.len() >= limit {
                            iframes_complete = false;
                            break;
                        }
                        let Some(fbox) = entry.page.frame_viewport_box(&cf.cdp_frame_id).await
                        else {
                            continue;
                        };
                        if fbox.width < 4.0 || fbox.height < 4.0 {
                            continue;
                        }
                        let Ok(cf_resolved) =
                            entry.page.resolve_frame_record(Some(&cf.agy_frame_id)).await
                        else {
                            continue;
                        };
                        let rem = limit - items.len();
                        let Ok(f_batch) = entry
                            .page
                            .call_in_frame(
                                &cf_resolved,
                                IFRAME_SNAPSHOT_FN,
                                &json!({
                                    "selector": INTERACTIVE_SELECTOR,
                                    "rem": rem
                                }),
                                false,
                                false,
                                Some("agy-refs"),
                                2500,
                            )
                            .await
                        else {
                            continue;
                        };
                        let Some(f_oid) = f_batch.get("objectId").and_then(Value::as_str) else {
                            continue;
                        };
                        let f_handles = entry
                            .page
                            .unpack_element_array(&cf_resolved, f_oid)
                            .await
                            .unwrap_or_default();
                        entry
                            .page
                            .release_object(&cf_resolved.cdp_session_id, f_oid)
                            .await;

                        let f_label = if !cf_resolved.name.is_empty() {
                            cf_resolved.name.clone()
                        } else if !cf_resolved.url.is_empty() {
                            bounded(&cf_resolved.url, 80)
                        } else {
                            cf_resolved.agy_frame_id.clone()
                        };

                        for fh in f_handles {
                            if items.len() >= limit {
                                entry.page.release_handle(&fh).await;
                                continue;
                            }
                            let Ok(Some(f_info)) = entry.page.element_info(&fh).await else {
                                entry.page.release_handle(&fh).await;
                                continue;
                            };
                            let adj_bounds = IntBounds {
                                x: js_math_round(fbox.x + (f_info.bounds.x as f64)),
                                y: js_math_round(fbox.y + (f_info.bounds.y as f64)),
                                width: f_info.bounds.width,
                                height: f_info.bounds.height,
                            };
                            let ref_id = self.save_ref(entry, fh, &f_info);
                            let mut f_item = Map::new();
                            f_item.insert("ref".to_string(), Value::String(ref_id));
                            f_item.insert("role".to_string(), Value::String(f_info.role.clone()));
                            f_item.insert("name".to_string(), Value::String(f_info.name.clone()));
                            f_item.insert(
                                "frame_id".to_string(),
                                Value::String(cf_resolved.agy_frame_id.clone()),
                            );
                            if let Some(ref val) = f_info.value {
                                f_item.insert("value".to_string(), Value::String(val.clone()));
                            }
                            if let Some(chk) = f_info.checked {
                                f_item.insert("checked".to_string(), Value::Bool(chk));
                            }
                            if f_info.disabled {
                                f_item.insert("disabled".to_string(), Value::Bool(true));
                            }
                            if f_info.password {
                                f_item.insert("password".to_string(), Value::Bool(true));
                            }
                            f_item.insert(
                                "bounds".to_string(),
                                serde_json::to_value(adj_bounds).unwrap_or_default(),
                            );

                            let f_val = Value::Object(f_item);
                            let key = format!(
                                "{}|{}|{},{}",
                                f_info.role, f_info.name, adj_bounds.x, adj_bounds.y
                            );
                            snap_map.entry(key).or_insert_with(|| f_val.clone());
                            items.push(f_val);
                            item_depths.push((1, Some(f_label.clone())));
                        }
                    }
                }

                let tree_opt = if args.get("format").and_then(Value::as_str) == Some("tree") {
                    Some(format_snapshot_tree(&items, &item_depths))
                } else {
                    None
                };

                if let Some(obj) = result.as_object_mut() {
                    obj.insert("items".to_string(), Value::Array(items));
                    obj.insert(
                        "controls_complete".to_string(),
                        Value::Bool(complete && iframes_complete),
                    );
                    if let Some(tree_str) = tree_opt {
                        obj.insert("tree".to_string(), Value::String(tree_str));
                    }
                }

                if let Ok(mut ts) = entry.state.lock() {
                    ts.last_snapshot = Some(LastSnapshot {
                        url: entry.page.url(),
                        items: snap_map,
                    });
                }
            }

            if let Ok(mut ts) = entry.state.lock() {
                ts.fresh_read = true;
            }
            Ok(result)
        }
        .await;

        if root_owned {
            entry.page.release_handle(&root_handle).await;
        }
        read_outcome
    }

    async fn observe_after(
        &self,
        entry: &Arc<TabEntry>,
        args: &Value,
        before_stamp: Option<&PageStamp>,
    ) -> Map<String, Value> {
        let mut extra = Map::new();
        let Some(mode) = args.get("observe_after").and_then(Value::as_str) else {
            return extra;
        };
        if mode != "diff" && mode != "snapshot" {
            return extra;
        }

        let settle_ms_opt = args.get("settle_ms").and_then(Value::as_u64);
        if settle_ms_opt != Some(0) && !entry.page.is_closed() && !entry.page.has_dialog() {
            let max_ms = settle_ms_opt.unwrap_or(110);
            let recent_paint = {
                let lp = entry.page.last_paint_ms();
                lp > 0 && now_epoch_ms().saturating_sub(lp) <= 40
            };
            let quiet_ms = if recent_paint {
                20.min(max_ms)
            } else {
                24.min(max_ms)
            };
            let initial_wait_ms = max_ms.min(settle_ms_opt.unwrap_or(52));
            let mut already_changed = false;
            if let Some(before) = before_stamp {
                let cur = self.read_stamp(entry).await.ok();
                already_changed = cur.as_ref() != Some(before);
            }
            if let Ok(main_frame) = entry.page.resolve_frame_record(None).await {
                let settle_res = entry
                    .page
                    .call_in_frame(
                        &main_frame,
                        OBSERVE_SETTLE_FN,
                        &json!({
                            "maxMs": max_ms,
                            "quietMs": quiet_ms,
                            "initialWaitMs": initial_wait_ms,
                            "alreadyChanged": already_changed
                        }),
                        true,
                        true,
                        None,
                        max_ms + 800,
                    )
                    .await;
                if settle_res.is_err() {
                    tokio::time::sleep(Duration::from_millis(40.min(max_ms))).await;
                }
            }
        }

        if entry.page.is_closed() || entry.page.has_dialog() {
            return extra;
        }

        let obs_res: AgyResult<Value> = async {
            let _ = browser_url(&entry.page.url())?;
            let prev = entry
                .state
                .lock()
                .ok()
                .and_then(|ts| ts.last_snapshot.clone());
            let snap = self
                .handle_read(
                    entry,
                    &json!({
                        "operation": "snapshot",
                        "limit": 50,
                        "include_text": false
                    }),
                    4000,
                )
                .await?;
            let snap_url = snap.get("url").and_then(Value::as_str).unwrap_or("");
            let snap_title = snap.get("title").cloned().unwrap_or(Value::Null);
            let snap_scroll = snap.get("scroll").cloned().unwrap_or(Value::Null);
            let controls_complete = snap
                .get("controls_complete")
                .cloned()
                .unwrap_or(Value::Bool(true));
            let snap_items = snap
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            if mode == "diff" {
                if let Some(prev) = prev {
                    if prev.url == snap_url {
                        let mut added = Vec::new();
                        let mut changed = Vec::new();
                        let mut seen_keys = std::collections::HashSet::new();

                        for item in &snap_items {
                            let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                            let bx = item
                                .get("bounds")
                                .and_then(|b| b.get("x"))
                                .and_then(Value::as_i64)
                                .unwrap_or(0);
                            let by = item
                                .get("bounds")
                                .and_then(|b| b.get("y"))
                                .and_then(Value::as_i64)
                                .unwrap_or(0);
                            let key = format!("{role}|{name}|{bx},{by}");
                            seen_keys.insert(key.clone());

                            match prev.items.get(&key) {
                                None => added.push(item.clone()),
                                Some(old) => {
                                    let val_diff = old.get("value") != item.get("value");
                                    let chk_diff = old.get("checked") != item.get("checked");
                                    let dis_diff = old
                                        .get("disabled")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false)
                                        != item
                                            .get("disabled")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                    let occ_diff = old
                                        .get("occluded")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false)
                                        != item
                                            .get("occluded")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                    if val_diff || chk_diff || dis_diff || occ_diff {
                                        changed.push(item.clone());
                                    }
                                }
                            }
                        }

                        let removed_count = prev
                            .items
                            .keys()
                            .filter(|k| !seen_keys.contains(*k))
                            .count();
                        let unchanged_count =
                            snap_items.len().saturating_sub(added.len() + changed.len());

                        return Ok(json!({
                            "mode": "diff",
                            "url": snap_url,
                            "title": snap_title,
                            "scroll": snap_scroll,
                            "added": added,
                            "changed": changed,
                            "removed_count": removed_count,
                            "unchanged_count": unchanged_count,
                            "controls_complete": controls_complete
                        }));
                    }
                }
            }

            Ok(json!({
                "mode": "full",
                "url": snap_url,
                "title": snap_title,
                "scroll": snap_scroll,
                "items": snap_items,
                "controls_complete": controls_complete
            }))
        }
        .await;

        match obs_res {
            Ok(obs) => {
                extra.insert("observation".to_string(), obs);
            }
            Err(err) => {
                extra.insert(
                    "observation_error".to_string(),
                    Value::String(if err.code.is_empty() {
                        "OBSERVATION_FAILED".to_string()
                    } else {
                        err.code
                    }),
                );
            }
        }
        extra
    }

    async fn wait_for_actionable(
        &self,
        entry: &Arc<TabEntry>,
        handle: &RemoteElementHandle,
        require_enabled: bool,
        require_editable: bool,
        force: bool,
        timeout_ms: u64,
    ) -> AgyResult<RectBox> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if entry.page.is_closed() {
                return Err(AgyError::new(
                    "TAB_CLOSED",
                    "This tab is closed. It was not replaced with the active tab.",
                ));
            }
            if force {
                if let Some(b) = entry.page.scroll_into_view_and_box(handle, 1000).await? {
                    return Ok(b);
                }
                return Err(AgyError::new("STALE_BROWSER_REF", "Target detached."));
            }

            let check = entry
                .page
                .call_on_handle_json(
                    handle,
                    CHECK_ACTIONABLE_FN,
                    Some(&json!({
                        "requireEnabled": require_enabled,
                        "requireEditable": require_editable
                    })),
                    false,
                    1500,
                )
                .await?;
            let state_str = check.get("state").and_then(Value::as_str).unwrap_or("");
            if state_str == "detached" {
                return Err(AgyError::new("STALE_BROWSER_REF", "Target detached."));
            }
            if state_str == "ready" {
                if let Some(b) = entry.page.scroll_into_view_and_box(handle, 1000).await? {
                    if b.width > 0.0 && b.height > 0.0 {
                        return Ok(b);
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(AgyError::with_details(
                    "BROWSER_TIMEOUT",
                    "Browser operation exceeded its time budget; no action was replayed.",
                    json!({ "delivery": "unknown", "replayed_actions": 0 }),
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn resolve_editable_subhandle(
        &self,
        entry: &Arc<TabEntry>,
        handle: &RemoteElementHandle,
    ) -> AgyResult<(Option<RemoteElementHandle>, bool)> {
        let res = entry
            .page
            .call_on_object_raw(
                &handle.cdp_session_id,
                &handle.object_id,
                RESOLVE_EDITABLE_FN,
                None,
                false,
                false,
                Some("agy-tmp"),
                2000,
            )
            .await?;
        let is_node = res.get("subtype").and_then(Value::as_str) == Some("node");
        if let Some(oid) = res.get("objectId").and_then(Value::as_str) {
            if is_node {
                let owned = oid != handle.object_id;
                return Ok((
                    Some(RemoteElementHandle {
                        cdp_session_id: handle.cdp_session_id.clone(),
                        cdp_frame_id: handle.cdp_frame_id.clone(),
                        agy_frame_id: handle.agy_frame_id.clone(),
                        object_id: oid.to_string(),
                    }),
                    owned,
                ));
            }
            entry.page.release_object(&handle.cdp_session_id, oid).await;
        }
        Ok((None, false))
    }

    async fn fill_or_clear(
        &self,
        entry: &Arc<TabEntry>,
        target_handle: &RemoteElementHandle,
        text: &str,
        force: bool,
        timeout_ms: u64,
    ) -> AgyResult<()> {
        let (ed_opt, ed_owned) = self
            .resolve_editable_subhandle(entry, target_handle)
            .await?;
        let Some(ed_handle) = ed_opt else {
            // Standard <input> / <textarea>
            let _ = self
                .wait_for_actionable(entry, target_handle, true, true, force, timeout_ms)
                .await?;
            // Focus + select in DOM, try native Input.insertText, and ensure exact value via prototype setter if OOPIF/background focus skipped insertText
            let _ = entry
                .page
                .conn
                .send(
                    Some(&target_handle.cdp_session_id),
                    "DOM.focus",
                    json!({ "objectId": target_handle.object_id }),
                    1500,
                )
                .await;
            let _ = entry
                .page
                .call_on_handle_json(
                    target_handle,
                    "function() { window.focus?.(); this.focus?.(); this.select?.(); }",
                    None,
                    false,
                    1500,
                )
                .await;

            if text.is_empty() {
                let _ = entry
                    .page
                    .press_chord_on_session(&target_handle.cdp_session_id, "Delete")
                    .await;
            } else {
                let _ = entry
                    .page
                    .insert_text_on_session(&target_handle.cdp_session_id, text)
                    .await;
            }

            let cur_val = entry
                .page
                .call_on_handle_json(
                    target_handle,
                    "function() { return String(this.value ?? ''); }",
                    None,
                    false,
                    1500,
                )
                .await
                .ok()
                .and_then(|v| v.as_str().map(ToString::to_string));

            if cur_val.as_deref() != Some(text) {
                let _ = entry
                    .page
                    .call_on_handle_json(
                        target_handle,
                        SET_INPUT_VALUE_FN,
                        Some(&json!({ "value": text })),
                        false,
                        2000,
                    )
                    .await?;
            }
            return Ok(());
        };

        // Rich contenteditable composer (`#fillOrClear` for contenteditable DOM targets)
        let res = async {
            let _ = self
                .wait_for_actionable(entry, &ed_handle, true, true, force, timeout_ms)
                .await?;
            let _ = entry
                .page
                .conn
                .send(
                    Some(&ed_handle.cdp_session_id),
                    "DOM.focus",
                    json!({ "objectId": ed_handle.object_id }),
                    1500,
                )
                .await;
            let _ = entry
                .page
                .call_on_handle_json(
                    &ed_handle,
                    "function() { this.focus?.(); return new Promise(r => setTimeout(r, 0)); }",
                    None,
                    true,
                    1500,
                )
                .await;

            let read_current = || async {
                entry
                    .page
                    .call_on_handle_json(
                        &ed_handle,
                        r#"function() { return (this.textContent ?? '').replace(/[\u200B\uFEFF]/g, ''); }"#,
                        None,
                        false,
                        1500,
                    )
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(ToString::to_string))
                    .unwrap_or_default()
            };

            if !read_current().await.is_empty() {
                let _ = entry
                    .page
                    .press_chord_on_session(&ed_handle.cdp_session_id, "Control+A")
                    .await;
                let _ = entry
                    .page
                    .press_chord_on_session(&ed_handle.cdp_session_id, "Backspace")
                    .await;
                if !read_current().await.is_empty() {
                    let _ = entry
                        .page
                        .call_on_handle_json(
                            &ed_handle,
                            r#"function() {
                              this.focus?.();
                              const sel = this.ownerDocument.getSelection?.();
                              if (sel) {
                                const range = this.ownerDocument.createRange();
                                range.selectNodeContents(this);
                                sel.removeAllRanges();
                                sel.addRange(range);
                              }
                              this.ownerDocument.execCommand?.('delete', false);
                            }"#,
                            None,
                            false,
                            1500,
                        )
                        .await;
                }
            }

            if !text.is_empty() {
                let normalized = text.replace("\r\n", "\n");
                let lines: Vec<&str> = normalized.split('\n').collect();
                for (i, line) in lines.iter().enumerate() {
                    if i > 0 {
                        entry
                            .page
                            .press_chord_on_session(&ed_handle.cdp_session_id, "Shift+Enter")
                            .await?;
                    }
                    if !line.is_empty() {
                        entry
                            .page
                            .insert_text_on_session(&ed_handle.cdp_session_id, line)
                            .await?;
                    }
                }
                if read_current().await.is_empty() {
                    let _ = entry
                        .page
                        .call_on_handle_json(
                            &ed_handle,
                            r#"function(args) {
                              this.focus?.();
                              this.ownerDocument.execCommand?.('insertText', false, args.val);
                            }"#,
                            Some(&json!({ "val": text })),
                            false,
                            2000,
                        )
                        .await;
                }
            }
            Ok(())
        }
        .await;

        if ed_owned {
            entry.page.release_handle(&ed_handle).await;
        }
        res
    }

    async fn type_into(
        &self,
        entry: &Arc<TabEntry>,
        target_handle: &RemoteElementHandle,
        text: &str,
        force: bool,
        timeout_ms: u64,
    ) -> AgyResult<()> {
        let (ed_opt, ed_owned) = self
            .resolve_editable_subhandle(entry, target_handle)
            .await?;
        let Some(ed_handle) = ed_opt else {
            let _ = self
                .wait_for_actionable(entry, target_handle, true, true, force, timeout_ms)
                .await?;
            let _ = entry
                .page
                .conn
                .send(
                    Some(&target_handle.cdp_session_id),
                    "DOM.focus",
                    json!({ "objectId": target_handle.object_id }),
                    1500,
                )
                .await;
            let _ = entry
                .page
                .call_on_handle_json(
                    target_handle,
                    "function() { window.focus?.(); this.focus?.(); }",
                    None,
                    false,
                    1500,
                )
                .await;
            entry
                .page
                .type_text_keys_on_session(&target_handle.cdp_session_id, text)
                .await?;
            return Ok(());
        };

        let res = async {
            let _ = self
                .wait_for_actionable(entry, &ed_handle, true, true, force, timeout_ms)
                .await?;
            let _ = entry
                .page
                .conn
                .send(
                    Some(&ed_handle.cdp_session_id),
                    "DOM.focus",
                    json!({ "objectId": ed_handle.object_id }),
                    1500,
                )
                .await;
            let _ = entry
                .page
                .call_on_handle_json(
                    &ed_handle,
                    r#"function() {
                      this.focus?.();
                      const sel = this.ownerDocument.getSelection?.();
                      if (sel && (!sel.anchorNode || !this.contains(sel.anchorNode))) {
                        const range = this.ownerDocument.createRange();
                        range.selectNodeContents(this);
                        range.collapse(false);
                        sel.removeAllRanges();
                        sel.addRange(range);
                      }
                      return new Promise(r => setTimeout(r, 0));
                    }"#,
                    None,
                    true,
                    1500,
                )
                .await;
            let normalized = text.replace("\r\n", "\n");
            let lines: Vec<&str> = normalized.split('\n').collect();
            for (i, line) in lines.iter().enumerate() {
                if i > 0 {
                    entry
                        .page
                        .press_chord_on_session(&ed_handle.cdp_session_id, "Shift+Enter")
                        .await?;
                }
                if !line.is_empty() {
                    entry
                        .page
                        .type_text_keys_on_session(&ed_handle.cdp_session_id, line)
                        .await?;
                }
            }
            Ok(())
        }
        .await;

        if ed_owned {
            entry.page.release_handle(&ed_handle).await;
        }
        res
    }

    async fn paste_into(
        &self,
        entry: &Arc<TabEntry>,
        target_handle: &RemoteElementHandle,
        text: &str,
        html: Option<&str>,
        force: bool,
        timeout_ms: u64,
    ) -> AgyResult<()> {
        let (ed_opt, ed_owned) = self
            .resolve_editable_subhandle(entry, target_handle)
            .await?;
        let active_handle = ed_opt.as_ref().unwrap_or(target_handle);
        let res = async {
            let _ = self
                .wait_for_actionable(entry, active_handle, false, false, force, timeout_ms)
                .await?;
            let _ = entry
                .page
                .call_on_handle_json(
                    active_handle,
                    PASTE_VIRTUAL_FN,
                    Some(&json!({
                        "text": text,
                        "html": html
                    })),
                    false,
                    timeout_ms,
                )
                .await?;
            Ok(())
        }
        .await;
        if ed_owned {
            if let Some(ref h) = ed_opt {
                entry.page.release_handle(h).await;
            }
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn select_text_in(
        &self,
        entry: &Arc<TabEntry>,
        target_handle: &RemoteElementHandle,
        text: &str,
        prefix: Option<&str>,
        suffix: Option<&str>,
        force: bool,
        timeout_ms: u64,
    ) -> AgyResult<()> {
        if !force {
            let _ = self
                .wait_for_actionable(entry, target_handle, false, false, false, timeout_ms)
                .await;
        }
        let found = entry
            .page
            .call_on_handle_json(
                target_handle,
                SELECT_TEXT_FN,
                Some(&json!({
                    "text": text,
                    "prefix": prefix.unwrap_or(""),
                    "suffix": suffix.unwrap_or("")
                })),
                false,
                timeout_ms,
            )
            .await?
            .as_bool()
            .unwrap_or(false);

        if !found {
            return Err(AgyError::with_details(
                "TARGET_NOT_FOUND",
                format!(
                    "Text span '{}' was not found inside the target element.",
                    bounded(text, 80)
                ),
                json!({ "delivery": "not_sent", "replayed_actions": 0 }),
            ));
        }
        Ok(())
    }

    fn resolve_wheel_direction(args: &Value) -> &'static str {
        if let Some(d) = args.get("direction").and_then(Value::as_str) {
            return match d {
                "up" => "up",
                "left" => "left",
                "right" => "right",
                _ => "down",
            };
        }
        let dx = args.get("delta_x").and_then(Value::as_f64).unwrap_or(0.0);
        let dy = args.get("delta_y").and_then(Value::as_f64).unwrap_or(0.0);
        if dy.abs() >= dx.abs() {
            if dy < 0.0 {
                "up"
            } else {
                "down"
            }
        } else if dx < 0.0 {
            "left"
        } else {
            "right"
        }
    }

    fn extract_modifiers(args: &Value) -> Vec<String> {
        args.get("modifiers")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn handle_act<F, Fut>(
        &self,
        entry: &Arc<TabEntry>,
        args: &Value,
        timeout_ms: u64,
        dispatched: &F,
    ) -> AgyResult<Value>
    where
        F: Fn(Option<String>) -> Fut,
        Fut: std::future::Future<Output = AgyResult<()>>,
    {
        let action_name = args.get("action").and_then(Value::as_str).unwrap_or("");
        let wants_observe = matches!(
            args.get("observe_after").and_then(Value::as_str),
            Some("diff" | "snapshot")
        );

        // 1. click_ocr
        if action_name == "click_ocr" {
            let (phrases, base_state) =
                if let Some(cap_id) = args.get("capture_id").and_then(Value::as_str) {
                    let cur_rev = entry.revision.load(Ordering::SeqCst);
                    let cap_opt = entry
                        .state
                        .lock()
                        .ok()
                        .and_then(|mut ts| ts.captures.remove(cap_id));
                    let Some(cap) = cap_opt else {
                        return Err(AgyError::new(
                            "STALE_CAPTURE",
                            "OCR capture_id is expired, consumed, or has no OCR phrases.",
                        ));
                    };
                    if cap.expires_at_ms < now_epoch_ms()
                        || cap.revision != cur_rev
                        || cap.ocr_phrases.is_none()
                    {
                        return Err(AgyError::new(
                            "STALE_CAPTURE",
                            "OCR capture_id is expired, consumed, or has no OCR phrases.",
                        ));
                    }
                    let cur_state = self.read_stamp(entry).await?;
                    if cur_state != cap.state {
                        return Err(AgyError::new(
                            "STALE_CAPTURE",
                            "Page/viewport/scroll changed after OCR read.",
                        ));
                    }
                    (cap.ocr_phrases.unwrap_or_default(), cur_state)
                } else {
                    let lang = args.get("language").and_then(Value::as_str);
                    let (st, _rev, scan) = self.run_tab_ocr(entry, lang, timeout_ms).await?;
                    let raw_phrases = scan
                        .get("phrases")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let parsed: Vec<OcrPhrase> = raw_phrases
                        .into_iter()
                        .filter_map(|v| serde_json::from_value::<OcrPhrase>(v).ok())
                        .collect();
                    (parsed, st)
                };

            let query_txt = args.get("text").and_then(Value::as_str).unwrap_or("");
            let exact = args.get("exact").and_then(Value::as_bool).unwrap_or(true);
            let matches = Self::match_ocr_phrases(&phrases, query_txt, exact);

            if matches.is_empty() {
                let cands: Vec<Value> = phrases
                    .iter()
                    .take(8)
                    .enumerate()
                    .map(|(idx, p)| {
                        json!({
                            "index": idx,
                            "text": p.text,
                            "bounds": p.bounds
                        })
                    })
                    .collect();
                return Err(AgyError::with_details(
                    "TARGET_NOT_FOUND",
                    format!(
                        "No OCR text matched '{}' in this tab viewport.",
                        bounded(query_txt, 80)
                    ),
                    json!({
                        "delivery": "not_sent",
                        "replayed_actions": 0,
                        "match_count": 0,
                        "candidates": cands
                    }),
                ));
            }

            let chosen = if let Some(idx_val) = args.get("index").and_then(Value::as_i64) {
                if idx_val < 0 || (idx_val as usize) >= matches.len() {
                    return Err(AgyError::invalid_argument(format!(
                        "OCR match index {idx_val} is out of range (0..{}).",
                        matches.len() - 1
                    )));
                }
                matches[idx_val as usize].1.clone()
            } else if matches.len() > 1 {
                let cands: Vec<Value> = matches
                    .iter()
                    .take(8)
                    .map(|(m_idx, m)| {
                        json!({
                            "index": m_idx,
                            "text": m.text,
                            "bounds": m.bounds
                        })
                    })
                    .collect();
                return Err(AgyError::with_details(
                    "AMBIGUOUS_TARGET",
                    format!(
                        "Multiple OCR regions ({}) matched '{}'. Pass index (0..{}) or a more specific text.",
                        matches.len(),
                        bounded(query_txt, 80),
                        matches.len() - 1
                    ),
                    json!({
                        "delivery": "not_sent",
                        "replayed_actions": 0,
                        "match_count": matches.len(),
                        "candidates": cands
                    }),
                ));
            } else {
                matches[0].1.clone()
            };

            dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
            let cue_box = chosen.bounds.map(|b| RectBox {
                x: b.x as f64,
                y: b.y as f64,
                width: b.width as f64,
                height: b.height as f64,
            });
            self.visual_cue(
                entry,
                cue_box,
                Some((chosen.x, chosen.y)),
                true,
                false,
                true,
                Some(DEFAULT_BANNER_CAPTION),
                Some("click"),
                None,
                false,
            )
            .await;

            let btn = args.get("button").and_then(Value::as_str).unwrap_or("left");
            let count = args.get("count").and_then(Value::as_i64).unwrap_or(1);
            let mods = Self::extract_modifiers(args);
            entry
                .page
                .mouse_click(chosen.x, chosen.y, btn, count, &mods)
                .await?;
            if let Ok(mut ts) = entry.state.lock() {
                ts.captures.clear();
            }

            let obs = self.observe_after(entry, args, Some(&base_state)).await;
            let mut out = Map::new();
            out.insert("tab_id".to_string(), Value::String(entry.id.clone()));
            out.insert("delivery".to_string(), Value::String("sent".to_string()));
            out.insert(
                "verification".to_string(),
                Value::String("not_requested".to_string()),
            );
            out.insert("clicked_text".to_string(), Value::String(chosen.text));
            out.insert(
                "bounds".to_string(),
                serde_json::to_value(chosen.bounds).unwrap_or(Value::Null),
            );
            for (k, v) in obs {
                out.insert(k, v);
            }
            return Ok(Value::Object(out));
        }

        // 2. Point / Set-of-Marks capture actions
        let is_point_capture = matches!(
            action_name,
            "click_point" | "mouse_move" | "click_mark" | "drag_point"
        ) || (action_name == "mouse_wheel"
            && args.get("capture_id").is_some());

        if is_point_capture {
            let cap_id = args.get("capture_id").and_then(Value::as_str).unwrap_or("");
            let cur_rev = entry.revision.load(Ordering::SeqCst);
            let cap_opt = if let Ok(mut ts) = entry.state.lock() {
                if action_name == "mouse_move" {
                    ts.captures.get(cap_id).cloned()
                } else {
                    ts.captures.remove(cap_id)
                }
            } else {
                None
            };
            let Some(capture) = cap_opt else {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "Point token is expired, consumed or belongs to another tab.",
                ));
            };
            if capture.expires_at_ms < now_epoch_ms() || capture.revision != cur_rev {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "Point token is expired, consumed or belongs to another tab.",
                ));
            }
            let cur_state = self.read_stamp(entry).await?;
            if cur_state != capture.state {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "Page/viewport/scroll changed after capture.",
                ));
            }

            let (x, y, cue_box) = if action_name == "click_mark" {
                let mark_num = args.get("mark").and_then(Value::as_u64).unwrap_or(0) as u32;
                let Some(mark) = capture.marks.as_ref().and_then(|m| m.get(&mark_num)) else {
                    return Err(AgyError::invalid_argument(format!(
                        "Mark {mark_num} does not exist in this capture."
                    )));
                };
                let _ = &mark.name;
                (
                    mark.x,
                    mark.y,
                    Some(RectBox {
                        x: mark.bounds.x as f64,
                        y: mark.bounds.y as f64,
                        width: mark.bounds.width as f64,
                        height: mark.bounds.height as f64,
                    }),
                )
            } else {
                let raw_x = args.get("x").and_then(Value::as_u64).unwrap_or(0) as u32;
                let raw_y = args.get("y").and_then(Value::as_u64).unwrap_or(0) as u32;
                if raw_x >= capture.width || raw_y >= capture.height {
                    return Err(AgyError::new(
                        "STALE_CAPTURE",
                        "Coordinates are outside this image.",
                    ));
                }
                if action_name == "drag_point" {
                    let raw_tx = args.get("to_x").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let raw_ty = args.get("to_y").and_then(Value::as_u64).unwrap_or(0) as u32;
                    if raw_tx >= capture.width || raw_ty >= capture.height {
                        return Err(AgyError::new(
                            "STALE_CAPTURE",
                            "Destination coordinates are outside this image.",
                        ));
                    }
                }
                let sx = (raw_x as f64) * capture.scale_x;
                let sy = (raw_y as f64) * capture.scale_y;
                (
                    sx,
                    sy,
                    Some(RectBox {
                        x: sx - 14.0,
                        y: sy - 14.0,
                        width: 28.0,
                        height: 28.0,
                    }),
                )
            };

            let wheel_cue = if action_name == "mouse_wheel" {
                Some(format!("scroll_{}", Self::resolve_wheel_direction(args)))
            } else if matches!(action_name, "click_point" | "click_mark") {
                Some("click".to_string())
            } else {
                None
            };

            dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
            self.visual_cue(
                entry,
                cue_box,
                Some((x, y)),
                matches!(action_name, "click_point" | "click_mark"),
                false,
                true,
                Some(DEFAULT_BANNER_CAPTION),
                wheel_cue.as_deref(),
                None,
                false,
            )
            .await;

            match action_name {
                "mouse_move" => {
                    entry.page.mouse_move(x, y, 0).await?;
                }
                "mouse_wheel" => {
                    let (dx, dy) = compute_wheel_deltas(args);
                    entry.page.mouse_wheel(x, y, dx, dy).await?;
                    if let Ok(mut ts) = entry.state.lock() {
                        ts.captures.clear();
                    }
                }
                "drag_point" => {
                    let to_x =
                        (args.get("to_x").and_then(Value::as_f64).unwrap_or(0.0)) * capture.scale_x;
                    let to_y =
                        (args.get("to_y").and_then(Value::as_f64).unwrap_or(0.0)) * capture.scale_y;
                    entry
                        .page
                        .mouse_drag(x, y, to_x, to_y, |sx, sy| async move {
                            self.visual_cue(
                                entry,
                                None,
                                Some((sx, sy)),
                                false,
                                true,
                                false,
                                None,
                                None,
                                None,
                                false,
                            )
                            .await;
                        })
                        .await?;
                    self.visual_cue(
                        entry,
                        Some(RectBox {
                            x: to_x - 14.0,
                            y: to_y - 14.0,
                            width: 28.0,
                            height: 28.0,
                        }),
                        Some((to_x, to_y)),
                        true,
                        true,
                        false,
                        None,
                        Some("click"),
                        None,
                        false,
                    )
                    .await;
                    if let Ok(mut ts) = entry.state.lock() {
                        ts.captures.clear();
                    }
                }
                _ => {
                    let btn = args.get("button").and_then(Value::as_str).unwrap_or("left");
                    let count = args.get("count").and_then(Value::as_i64).unwrap_or(1);
                    let mods = Self::extract_modifiers(args);
                    entry.page.mouse_click(x, y, btn, count, &mods).await?;
                    if let Ok(mut ts) = entry.state.lock() {
                        ts.captures.clear();
                    }
                }
            }

            let obs = self.observe_after(entry, args, Some(&cur_state)).await;
            let mut out = Map::new();
            out.insert("tab_id".to_string(), Value::String(entry.id.clone()));
            out.insert("delivery".to_string(), Value::String("sent".to_string()));
            out.insert(
                "verification".to_string(),
                Value::String("not_requested".to_string()),
            );
            for (k, v) in obs {
                out.insert(k, v);
            }
            return Ok(Value::Object(out));
        }

        // 3. DOM ref / locator / page-level scroll actions
        let target_opt = if args.get("ref").is_some() || args.get("locator").is_some() {
            Some(self.resolve_target(entry, args, false, true).await?)
        } else {
            None
        };

        let dom_act_res = async {
            if let Some((_, ref info, _)) = target_opt {
                if info.password {
                    return Err(AgyError::new(
                        "PASSWORD_FIELD",
                        "Password fields are excluded from this plugin.",
                    ));
                }
                if info.input_type == "file" {
                    return Err(AgyError::new(
                        "ACTION_UNSUPPORTED",
                        "File uploads are not exposed by browser_act.",
                    ));
                }
                if let Some(ref href) = info.href {
                    if matches!(action_name, "click" | "double_click") {
                        let _ = browser_url(href)?;
                    }
                }
                if info.disabled {
                    return Err(AgyError::new(
                        "NOT_ACTIONABLE",
                        "The chosen target is disabled.",
                    ));
                }
            }

            if let Ok(mut ts) = entry.state.lock() {
                ts.captures.clear();
            }

            let before_stamp = if wants_observe {
                self.read_stamp(entry).await.ok()
            } else {
                None
            };

            let cue_kind: Option<String> = if matches!(action_name, "scroll" | "mouse_wheel") {
                Some(format!("scroll_{}", Self::resolve_wheel_direction(args)))
            } else if matches!(
                action_name,
                "fill" | "clear" | "type" | "paste" | "select_text" | "press"
            ) {
                Some("type".to_string())
            } else if matches!(
                action_name,
                "click" | "right_click" | "double_click" | "check" | "uncheck" | "select_option"
            ) {
                Some("click".to_string())
            } else {
                None
            };

            if action_name == "drag" {
                let (ref src_handle, _, _) = target_opt
                    .as_ref()
                    .ok_or_else(|| AgyError::invalid_argument("drag requires ref"))?;
                let to_ref = args
                    .get("to_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let (dst_handle, dst_info, dst_owned) = self
                    .resolve_target(entry, &json!({ "ref": to_ref }), false, true)
                    .await?;

                let drag_res = async {
                    if dst_info.password {
                        return Err(AgyError::new(
                            "PASSWORD_FIELD",
                            "Password targets are excluded.",
                        ));
                    }
                    let src_box = entry
                        .page
                        .scroll_into_view_and_box(src_handle, timeout_ms.min(1500))
                        .await?;
                    let dst_box = entry
                        .page
                        .scroll_into_view_and_box(&dst_handle, timeout_ms.min(1500))
                        .await?;
                    let vp_val = entry
                        .page
                        .eval_main_json("({ width: innerWidth, height: innerHeight })", 1500)
                        .await?;
                    let vp_w = vp_val
                        .get("width")
                        .and_then(Value::as_f64)
                        .unwrap_or(1280.0);
                    let vp_h = vp_val
                        .get("height")
                        .and_then(Value::as_f64)
                        .unwrap_or(800.0);

                    let (Some(sb), Some(eb)) = (src_box, dst_box) else {
                        return Err(AgyError::new(
                            "NOT_ACTIONABLE",
                            "Scroll both drag endpoints fully into this tab viewport first.",
                        ));
                    };
                    let out_of_vp = |b: &RectBox| {
                        b.width <= 0.0
                            || b.height <= 0.0
                            || b.x < 0.0
                            || b.y < 0.0
                            || b.x + b.width > vp_w
                            || b.y + b.height > vp_h
                    };
                    if out_of_vp(&sb) || out_of_vp(&eb) {
                        return Err(AgyError::new(
                            "NOT_ACTIONABLE",
                            "Scroll both drag endpoints fully into this tab viewport first.",
                        ));
                    }

                    let sx0 = sb.x + sb.width / 2.0;
                    let sy0 = sb.y + sb.height / 2.0;
                    let sx1 = eb.x + eb.width / 2.0;
                    let sy1 = eb.y + eb.height / 2.0;

                    dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
                    self.visual_cue(
                        entry,
                        Some(sb),
                        Some((sx0, sy0)),
                        true,
                        false,
                        true,
                        Some(DEFAULT_BANNER_CAPTION),
                        Some("click"),
                        None,
                        false,
                    )
                    .await;

                    entry
                        .page
                        .mouse_drag(sx0, sy0, sx1, sy1, |cx, cy| async move {
                            self.visual_cue(
                                entry,
                                None,
                                Some((cx, cy)),
                                false,
                                true,
                                false,
                                None,
                                None,
                                None,
                                false,
                            )
                            .await;
                        })
                        .await?;

                    self.visual_cue(
                        entry,
                        Some(eb),
                        Some((sx1, sy1)),
                        true,
                        true,
                        false,
                        None,
                        Some("click"),
                        None,
                        false,
                    )
                    .await;
                    Ok(())
                }
                .await;

                if dst_owned {
                    entry.page.release_handle(&dst_handle).await;
                }
                drag_res?;
            } else {
                dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;

                let (headless, attached) = self
                    .state
                    .lock()
                    .map(|s| (s.headless, s.attached))
                    .unwrap_or((false, false));

                if let Some((ref th, _, _)) = target_opt {
                    if !matches!(action_name, "scroll" | "mouse_wheel") && !headless {
                        // Newly loaded tabs can still be laying out their viewport.
                        // Otherwise only the final actionability check needs to
                        // sample geometry twice; the cue reads its own live box.
                        let ready = entry.page.last_dom_ready_ms();
                        if ready == 0 || now_epoch_ms().saturating_sub(ready) < 200 {
                            let _ = entry.page.scroll_into_view_and_box(th, timeout_ms.min(900)).await;
                        } else {
                            entry.page.scroll_into_view_if_needed(th, timeout_ms.min(900)).await;
                        }
                    }
                }

                let mut cue_metrics: Option<Value> = None;
                let mut live_box: Option<RectBox> = None;
                if !headless {
                    cue_metrics = match target_opt {
                        Some((ref th, _, _)) => entry
                            .page
                            .call_on_handle_json(th, ELEMENT_CUE_METRICS_FN, None, false, 1200)
                            .await
                            .ok(),
                        None => entry.page.eval_main_json(PAGE_CUE_METRICS_FN, 1200).await.ok(),
                    };
                    if let Some(ref cm) = cue_metrics {
                        if let Some(b_val) = cm.get("box") {
                            if !b_val.is_null() {
                                if let Ok(mut rb) = serde_json::from_value::<RectBox>(b_val.clone())
                                {
                                    if let Some((ref th, _, _)) = target_opt {
                                        if th.cdp_frame_id != entry.page.main_cdp_frame_id() {
                                            if let Some(fbox) = entry
                                                .page
                                                .frame_viewport_box(&th.cdp_frame_id)
                                                .await
                                            {
                                                rb.x += fbox.x;
                                                rb.y += fbox.y;
                                            }
                                        }
                                    }
                                    live_box = Some(rb);
                                }
                            }
                        }
                    }
                }

                let tab_hidden = match cue_metrics {
                    Some(ref cm) => cm.get("vis").and_then(Value::as_bool) == Some(false),
                    None => !entry.tab_visible.load(Ordering::SeqCst),
                };
                if cue_metrics.is_some() {
                    entry.tab_visible.store(!tab_hidden, Ordering::SeqCst);
                }
                let force = attached && tab_hidden;

                let mut visual_cued_on_screen = false;
                if !headless {
                    if let Some(ref cm) = cue_metrics {
                        if !tab_hidden {
                            if let Some(lb) = live_box {
                                visual_cued_on_screen = self
                                    .visual_cue(
                                        entry,
                                        Some(lb),
                                        None,
                                        cue_kind.as_deref() == Some("click"),
                                        false,
                                        true,
                                        Some(DEFAULT_BANNER_CAPTION),
                                        cue_kind.as_deref(),
                                        Some(cm),
                                        false,
                                    )
                                    .await;
                            } else if matches!(action_name, "scroll" | "mouse_wheel") {
                                let vw = cm.get("vw").and_then(Value::as_f64).unwrap_or(1280.0);
                                let vh = cm.get("vh").and_then(Value::as_f64).unwrap_or(800.0);
                                visual_cued_on_screen = self
                                    .visual_cue(
                                        entry,
                                        None,
                                        Some((vw / 2.0, vh / 2.0)),
                                        false,
                                        false,
                                        true,
                                        Some(DEFAULT_BANNER_CAPTION),
                                        cue_kind.as_deref(),
                                        Some(cm),
                                        false,
                                    )
                                    .await;
                            }
                        } else {
                            let is_pres = self
                                .state
                                .lock()
                                .map(|s| s.presented_tab_id.as_deref() == Some(entry.id.as_str()))
                                .unwrap_or(false);
                            if is_pres {
                                let _ = self
                                    .call_bridge(
                                        "presentation",
                                        json!({
                                            "operation": "tab_visibility",
                                            "tab_id": entry.id,
                                            "visible": false
                                        }),
                                    )
                                    .await;
                            }
                        }
                    }
                }

                // Execute action while racing against synchronous JavaScript dialog opening!
                // Note: for click/right_click/double_click/press that may trigger synchronous alert/confirm/prompt,
                // we spawn the CDP input dispatch onto a task so `Page.javascriptDialogOpening` immediately returns `pending_dialog`!
                match action_name {
                    "click" | "right_click" | "double_click" => {
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        let mut rect = self
                            .wait_for_actionable(entry, th, true, false, force, timeout_ms)
                            .await?;
                        let btn = if action_name == "right_click" {
                            "right".to_string()
                        } else {
                            args.get("button")
                                .and_then(Value::as_str)
                                .unwrap_or("left")
                                .to_string()
                        };
                        let count = if action_name == "double_click" {
                            2
                        } else {
                            args.get("count").and_then(Value::as_i64).unwrap_or(1)
                        };
                        let mods = Self::extract_modifiers(args);

                        let mut use_programmatic_fallback = false;
                        if action_name == "click"
                            && btn == "left"
                            && count == 1
                            && mods.is_empty()
                            && !force
                        {
                            if let Ok(hit_res) = entry
                                .page
                                .call_on_handle_json(
                                    th,
                                    CLICK_HITTABILITY_OR_FALLBACK_FN,
                                    Some(&json!({ "centerScroll": true })),
                                    false,
                                    500,
                                )
                                .await
                            {
                                let hit = hit_res.get("hit").and_then(Value::as_bool).unwrap_or(true);
                                let modal_blocked = hit_res
                                    .get("modalBlocked")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                if let Some(b_val) = hit_res.get("box") {
                                    if !b_val.is_null() {
                                        if let Ok(mut updated) =
                                            serde_json::from_value::<RectBox>(b_val.clone())
                                        {
                                            if th.cdp_frame_id != entry.page.main_cdp_frame_id() {
                                                if let Some(fbox) = entry
                                                    .page
                                                    .frame_viewport_box(&th.cdp_frame_id)
                                                    .await
                                                {
                                                    updated.x += fbox.x;
                                                    updated.y += fbox.y;
                                                }
                                            }
                                            if updated.width > 0.0 && updated.height > 0.0 {
                                                rect = updated;
                                            }
                                        }
                                    }
                                }
                                if !hit && !modal_blocked {
                                    use_programmatic_fallback = true;
                                }
                            }
                        }

                        let cx = rect.x + rect.width / 2.0;
                        let cy = rect.y + rect.height / 2.0;
                        let page_clone = Arc::clone(&entry.page);
                        let th_clone = th.clone();
                        let mut handle_task = tokio::spawn(async move {
                            if use_programmatic_fallback {
                                let res = page_clone
                                    .call_on_handle_json(
                                        &th_clone,
                                        PROGRAMMATIC_CLICK_FN,
                                        None,
                                        false,
                                        800,
                                    )
                                    .await?;
                                if res.get("ok").and_then(Value::as_bool) == Some(true) {
                                    return Ok(());
                                }
                            }
                            page_clone.mouse_click(cx, cy, &btn, count, &mods).await
                        });

                        let dlg_notified = entry.page.dialog_notify.notified();
                        tokio::select! {
                            join_res = &mut handle_task => {
                                join_res.map_err(|e| AgyError::new("BROWSER_ERROR", e.to_string()))??;
                            }
                            _ = dlg_notified => {
                                if let Some(dlg) = entry.page.get_dialog() {
                                    if let Ok(mut ts) = entry.state.lock() {
                                        ts.pending_dialog_action = Some(handle_task);
                                    }
                                    return Ok(json!({
                                        "tab_id": entry.id,
                                        "delivery": "sent",
                                        "verification": "pending_dialog",
                                        "dialog": {
                                            "type": dlg.dialog_type,
                                            "message": bounded(&dlg.message, 2000)
                                        }
                                    }));
                                }
                                handle_task.await.map_err(|e| AgyError::new("BROWSER_ERROR", e.to_string()))??;
                            }
                        }
                    }
                    "hover" => {
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        let rect = self
                            .wait_for_actionable(entry, th, false, false, force, timeout_ms)
                            .await?;
                        entry
                            .page
                            .mouse_move(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0, 0)
                            .await?;
                    }
                    "fill" => {
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        let txt = args.get("text").and_then(Value::as_str).unwrap_or("");
                        self.fill_or_clear(entry, th, txt, force, timeout_ms)
                            .await?;
                    }
                    "clear" => {
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        self.fill_or_clear(entry, th, "", force, timeout_ms).await?;
                    }
                    "type" => {
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        let txt = args.get("text").and_then(Value::as_str).unwrap_or("");
                        self.type_into(entry, th, txt, force, timeout_ms).await?;
                    }
                    "paste" => {
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        let txt = args.get("text").and_then(Value::as_str).unwrap_or("");
                        let html = args.get("html").and_then(Value::as_str);
                        self.paste_into(entry, th, txt, html, force, timeout_ms)
                            .await?;
                    }
                    "select_text" => {
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        let txt = args.get("text").and_then(Value::as_str).unwrap_or("");
                        let prefix = args.get("prefix").and_then(Value::as_str);
                        let suffix = args.get("suffix").and_then(Value::as_str);
                        self.select_text_in(entry, th, txt, prefix, suffix, force, timeout_ms)
                            .await?;
                    }
                    "press" => {
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        let _ = self
                            .wait_for_actionable(entry, th, true, false, force, timeout_ms)
                            .await?;
                        let _ = entry
                            .page
                            .conn
                            .send(
                                Some(&th.cdp_session_id),
                                "DOM.focus",
                                json!({ "objectId": th.object_id }),
                                1500,
                            )
                            .await;
                        let _ = entry
                            .page
                            .call_on_handle_json(
                                th,
                                "function() { window.focus?.(); this.focus?.(); }",
                                None,
                                false,
                                1500,
                            )
                            .await;
                        let key = args
                            .get("key")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let sid = th.cdp_session_id.clone();
                        let page_clone = Arc::clone(&entry.page);
                        let mut handle_task = tokio::spawn(async move {
                            page_clone.press_chord_on_session(&sid, &key).await
                        });
                        let dlg_notified = entry.page.dialog_notify.notified();
                        tokio::select! {
                            join_res = &mut handle_task => {
                                join_res.map_err(|e| AgyError::new("BROWSER_ERROR", e.to_string()))??;
                            }
                            _ = dlg_notified => {
                                if let Some(dlg) = entry.page.get_dialog() {
                                    if let Ok(mut ts) = entry.state.lock() {
                                        ts.pending_dialog_action = Some(handle_task);
                                    }
                                    return Ok(json!({
                                        "tab_id": entry.id,
                                        "delivery": "sent",
                                        "verification": "pending_dialog",
                                        "dialog": {
                                            "type": dlg.dialog_type,
                                            "message": bounded(&dlg.message, 2000)
                                        }
                                    }));
                                }
                                handle_task.await.map_err(|e| AgyError::new("BROWSER_ERROR", e.to_string()))??;
                            }
                        }
                    }
                    "check" | "uncheck" => {
                        let want = action_name == "check";
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        let rect = self
                            .wait_for_actionable(entry, th, true, false, force, timeout_ms)
                            .await?;
                        let cur_checked = entry
                            .page
                            .call_on_handle_json(
                                th,
                                r#"function() { return typeof this.checked === 'boolean' ? this.checked : this.getAttribute('aria-checked') === 'true'; }"#,
                                None,
                                false,
                                1500,
                            )
                            .await?
                            .as_bool()
                            .unwrap_or(false);
                        if cur_checked != want {
                            entry
                                .page
                                .mouse_click(
                                    rect.x + rect.width / 2.0,
                                    rect.y + rect.height / 2.0,
                                    "left",
                                    1,
                                    &[],
                                )
                                .await?;
                        }
                    }
                    "select_option" => {
                        let (ref th, _, _) = target_opt
                            .as_ref()
                            .ok_or_else(|| AgyError::invalid_argument("Target required"))?;
                        let _ = self
                            .wait_for_actionable(entry, th, true, false, force, timeout_ms)
                            .await?;
                        let option_lbl = args.get("option").and_then(Value::as_str).unwrap_or("");
                        let sel_res = entry
                            .page
                            .call_on_handle_json(
                                th,
                                SELECT_OPTION_FN,
                                Some(&json!({ "label": option_lbl })),
                                false,
                                timeout_ms,
                            )
                            .await?;
                        if sel_res.get("ok").and_then(Value::as_bool) != Some(true) {
                            let reason = sel_res
                                .get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or("Option not found");
                            return Err(AgyError::new("TARGET_NOT_FOUND", reason));
                        }
                    }
                    "scroll" => {
                        let dir = args
                            .get("direction")
                            .and_then(Value::as_str)
                            .unwrap_or("down");
                        let vertical = matches!(dir, "up" | "down");
                        let pixels = args.get("pixels").and_then(Value::as_i64).unwrap_or(600);
                        let delta = if matches!(dir, "up" | "left") {
                            -pixels
                        } else {
                            pixels
                        };
                        // Only run 180Hz `requestAnimationFrame` animated scroll when the browser tab is
                        // genuinely visible & unobscured on screen (`visual_cued_on_screen == true`).
                        // When Chrome is covered underneath Antigravity or in a background tab, Chromium
                        // throttles `rAF` / timers — so instant scroll executes 100x faster (~2ms) with 0 lag!
                        let smooth_visual =
                            !headless && !tab_hidden && visual_cued_on_screen && timeout_ms >= 350;
                        const SMOOTH_SCROLL_FN: &str = r#"async function(args) {
                            const explicitEl = (this && this !== globalThis && typeof this.scrollBy === 'function' && this.nodeType === 1) ? this : null;
                            const dx = args.vertical ? 0 : args.delta;
                            const dy = args.vertical ? args.delta : 0;
                            const canScrollEl = node => {
                                if (!node || node.nodeType !== 1) return false;
                                const st = getComputedStyle(node);
                                if (args.vertical) {
                                    if (!/^(auto|scroll|overlay)$/i.test(st.overflowY || '')) return false;
                                    if (node.scrollHeight <= node.clientHeight + 2) return false;
                                    return dy > 0 ? (node.scrollTop + node.clientHeight < node.scrollHeight - 1) : (node.scrollTop > 0);
                                }
                                if (!/^(auto|scroll|overlay)$/i.test(st.overflowX || '')) return false;
                                if (node.scrollWidth <= node.clientWidth + 2) return false;
                                return dx > 0 ? (node.scrollLeft + node.clientWidth < node.scrollWidth - 1) : (node.scrollLeft > 0);
                            };
                            let target = explicitEl;
                            if (!target) {
                                const se = document.scrollingElement || document.documentElement || document.body;
                                const seStyle = se ? getComputedStyle(se) : null;
                                const seScrollable = se && (args.vertical
                                    ? (se.scrollHeight > se.clientHeight + 2 && seStyle?.overflowY !== 'hidden')
                                    : (se.scrollWidth > se.clientWidth + 2 && seStyle?.overflowX !== 'hidden'));
                                if (!seScrollable) {
                                    const vw = innerWidth || 1280, vh = innerHeight || 800;
                                    const probes = [[vw * 0.5, vh * 0.5], [vw * 0.5, vh * 0.65], [vw * 0.45, vh * 0.45]];
                                    for (const [px, py] of probes) {
                                        const stack = document.elementsFromPoint ? document.elementsFromPoint(px, py) : [];
                                        for (let node of stack) {
                                            for (let cur = node; cur && cur !== document.body && cur !== document.documentElement; cur = cur.parentElement) {
                                                if (canScrollEl(cur)) { target = cur; break; }
                                            }
                                            if (target) break;
                                        }
                                        if (target) break;
                                    }
                                }
                            }
                            const readPos = () => target
                                ? [target.scrollLeft, target.scrollTop]
                                : [window.scrollX || window.pageXOffset || 0, window.scrollY || window.pageYOffset || 0];
                            const [bx, by] = readPos();
                            if (!args.smooth) {
                                if (target) target.scrollBy({ left: dx, top: dy, behavior: 'instant' });
                                else window.scrollBy({ left: dx, top: dy, behavior: 'instant' });
                                const [ax, ay] = readPos();
                                return { moved: ax !== bx || ay !== by, vw: innerWidth || 1280, vh: innerHeight || 800 };
                            }
                            const dur = Math.min(68, Math.max(22, Math.round(Math.abs(args.delta) * 0.045)));
                            const t0 = performance.now();
                            let appliedX = 0, appliedY = 0;
                            const nextFrame = cb => {
                                let fired = false;
                                const done = ts => { if (!fired) { fired = true; cb(ts); } };
                                requestAnimationFrame(done);
                                setTimeout(() => done(performance.now()), 24);
                            };
                            await new Promise(resolve => {
                                const step = now => {
                                    const p = Math.min(1, Math.max(0, (now - t0) / dur));
                                    const ease = 1 - Math.pow(1 - p, 3);
                                    const targetX = Math.round(dx * ease);
                                    const targetY = Math.round(dy * ease);
                                    const stepX = targetX - appliedX;
                                    const stepY = targetY - appliedY;
                                    if (stepX !== 0 || stepY !== 0) {
                                        (target || window).scrollBy({left:stepX, top:stepY, behavior:'instant'});
                                        appliedX = targetX;
                                        appliedY = targetY;
                                    }
                                    if (p < 1) nextFrame(step);
                                    else resolve();
                                };
                                nextFrame(step);
                            });
                            const [ax, ay] = readPos();
                            return { moved: ax !== bx || ay !== by, vw: innerWidth || 1280, vh: innerHeight || 800 };
                        }"#;
                        let scroll_args = json!({
                            "vertical": vertical,
                            "delta": delta,
                            "smooth": smooth_visual
                        });
                        if let Some((ref th, _, _)) = target_opt {
                            let _ = entry
                                .page
                                .call_on_handle_json(
                                    th,
                                    SMOOTH_SCROLL_FN,
                                    Some(&scroll_args),
                                    true,
                                    timeout_ms,
                                )
                                .await?;
                        } else {
                            let main_f = entry.page.resolve_frame_record(None).await?;
                            let scroll_res = entry
                                .page
                                .call_in_frame(
                                    &main_f,
                                    SMOOTH_SCROLL_FN,
                                    &scroll_args,
                                    true,
                                    true,
                                    None,
                                    timeout_ms,
                                )
                                .await?;
                            if scroll_res.get("moved").and_then(Value::as_bool) == Some(false) {
                                let vw = scroll_res
                                    .get("vw")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(1280.0);
                                let vh = scroll_res
                                    .get("vh")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(800.0);
                                let wx = vw / 2.0;
                                let wy = vh / 2.0;
                                let total_dx = if vertical { 0.0 } else { delta as f64 };
                                let total_dy = if vertical { delta as f64 } else { 0.0 };
                                if smooth_visual {
                                    let ticks = 4usize;
                                    let mut sent_x = 0.0f64;
                                    let mut sent_y = 0.0f64;
                                    for i in 1..=ticks {
                                        let p = (i as f64) / (ticks as f64);
                                        let ease = 1.0 - (1.0 - p).powi(3);
                                        let tx = (total_dx * ease).round();
                                        let ty = (total_dy * ease).round();
                                        let sx = tx - sent_x;
                                        let sy = ty - sent_y;
                                        if sx != 0.0 || sy != 0.0 {
                                            entry.page.mouse_wheel(wx, wy, sx, sy).await?;
                                            sent_x = tx;
                                            sent_y = ty;
                                        }
                                        if i < ticks {
                                            tokio::time::sleep(Duration::from_millis(22)).await;
                                        }
                                    }
                                } else {
                                    entry
                                        .page
                                        .mouse_wheel(wx, wy, total_dx, total_dy)
                                        .await?;
                                }
                            }
                        }
                    }
                    "mouse_wheel" => {
                        let (dx, dy) = compute_wheel_deltas(args);
                        let (wx, wy) = if let Some((ref th, _, _)) = target_opt {
                            let b = match live_box {
                                Some(lb) => Some(lb),
                                None => entry.page.scroll_into_view_and_box(th, 1000).await?,
                            };
                            match b {
                                Some(rb) => (rb.x + rb.width / 2.0, rb.y + rb.height / 2.0),
                                None => (640.0, 400.0),
                            }
                        } else {
                            let vp = entry
                                .page
                                .eval_main_json("({ width: innerWidth, height: innerHeight })", 1500)
                                .await
                                .unwrap_or_else(|_| json!({ "width": 1280, "height": 800 }));
                            let vw = vp.get("width").and_then(Value::as_f64).unwrap_or(1280.0);
                            let vh = vp.get("height").and_then(Value::as_f64).unwrap_or(800.0);
                            (vw / 2.0, vh / 2.0)
                        };
                        entry.page.mouse_wheel(wx, wy, dx, dy).await?;
                    }
                    _ => {
                        return Err(AgyError::invalid_argument("Unsupported browser action."));
                    }
                }
            }

            if let Some(dlg) = entry.page.get_dialog() {
                return Ok(json!({
                    "tab_id": entry.id,
                    "delivery": "sent",
                    "verification": "pending_dialog",
                    "dialog": {
                        "type": dlg.dialog_type,
                        "message": bounded(&dlg.message, 2000)
                    }
                }));
            }

            let obs = self.observe_after(entry, args, before_stamp.as_ref()).await;
            let mut out = Map::new();
            out.insert("tab_id".to_string(), Value::String(entry.id.clone()));
            out.insert("delivery".to_string(), Value::String("sent".to_string()));
            out.insert(
                "verification".to_string(),
                Value::String("not_requested".to_string()),
            );
            out.insert(
                "note".to_string(),
                Value::String(
                    "Read the target state or use browser_wait to verify the requested effect."
                        .to_string(),
                ),
            );
            for (k, v) in obs {
                out.insert(k, v);
            }
            Ok(Value::Object(out))
        }
        .await;

        if let Some((h, _, true)) = target_opt {
            entry.page.release_handle(&h).await;
        }
        dom_act_res
    }

    async fn handle_wait(
        &self,
        entry: &Arc<TabEntry>,
        args: &Value,
        timeout_ms: u64,
    ) -> AgyResult<Value> {
        let condition = args.get("condition").and_then(Value::as_str).unwrap_or("");
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut actual: Value;

        loop {
            let interrupted = self.state.lock().ok().and_then(|s| s.interrupted.clone());
            if interrupted.as_deref() == Some("USER_STOPPED") || self.bridge.is_user_stopped() {
                return Err(AgyError::user_stopped(
                    "Escape stopped control while waiting.",
                ));
            }
            if interrupted.as_deref() == Some("NATIVE_CONTROL_LOST") {
                return Err(AgyError::new(
                    "NATIVE_CONTROL_LOST",
                    "Native control helper was lost while waiting.",
                ));
            }
            if entry.page.is_closed() {
                return Err(AgyError::new(
                    "TAB_CLOSED",
                    "The selected tab closed while waiting.",
                ));
            }

            let mut ocr_phrases: Vec<OcrPhrase> = Vec::new();
            if condition == "url" {
                actual = Value::String(entry.page.url());
            } else if condition == "ocr_text" {
                let rem_ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .max(400) as u64;
                let lang = args.get("language").and_then(Value::as_str);
                match self.run_tab_ocr(entry, lang, rem_ms).await {
                    Ok((_, _, scan)) => {
                        actual = Value::String(
                            scan.get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        );
                        ocr_phrases = scan
                            .get("phrases")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| {
                                        serde_json::from_value::<OcrPhrase>(v.clone()).ok()
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                    }
                    Err(e) if e.code == "CAPTURE_CHANGED" => {
                        actual = Value::Null;
                    }
                    Err(e) => return Err(e),
                }
            } else {
                match self.resolve_target(entry, args, false, false).await {
                    Ok((th, info, owned)) => {
                        let eval_res = async {
                            if info.password {
                                return Err(AgyError::new(
                                    "PASSWORD_FIELD",
                                    "Password content is excluded.",
                                ));
                            }
                            let val = match condition {
                                "visible" => Value::Bool(info.visible),
                                "hidden" => Value::Bool(!info.visible),
                                "value" => info
                                    .value
                                    .map(Value::String)
                                    .unwrap_or(Value::Null),
                                "checked" => info
                                    .checked
                                    .map(Value::Bool)
                                    .unwrap_or(Value::Null),
                                _ => {
                                    let txt = entry
                                        .page
                                        .call_on_handle_json(
                                            &th,
                                            "function() { return this.innerText ?? this.textContent ?? ''; }",
                                            None,
                                            false,
                                            2000,
                                        )
                                        .await?;
                                    txt
                                }
                            };
                            Ok(val)
                        }
                        .await;
                        if owned {
                            entry.page.release_handle(&th).await;
                        }
                        actual = eval_res?;
                    }
                    Err(e) => {
                        if condition == "hidden" && e.code == "TARGET_NOT_FOUND" {
                            actual = Value::Bool(true);
                        } else if e.code == "TARGET_NOT_FOUND"
                            || (args.get("ref").is_none() && e.code == "STALE_BROWSER_REF")
                        {
                            actual = Value::Null;
                        } else {
                            return Err(e);
                        }
                    }
                }
            }

            let equals_val = args.get("equals");
            let contains = args
                .get("contains")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ocr_loose = condition == "ocr_text"
                && (contains || args.get("exact").and_then(Value::as_bool) == Some(false));

            let matched = if matches!(condition, "visible" | "hidden") {
                actual.as_bool() == Some(true)
            } else if condition == "ocr_text" {
                let want = equals_val.and_then(Value::as_str).unwrap_or("");
                if let Some(act_str) = actual.as_str() {
                    if ocr_loose {
                        act_str.to_lowercase().contains(&want.to_lowercase())
                            || fold_ocr(act_str).contains(&fold_ocr(want))
                            || !Self::match_ocr_phrases(&ocr_phrases, want, false).is_empty()
                    } else {
                        act_str == want
                            || !Self::match_ocr_phrases(&ocr_phrases, want, true).is_empty()
                    }
                } else {
                    false
                }
            } else if contains {
                match (actual.as_str(), equals_val.and_then(Value::as_str)) {
                    (Some(a), Some(e)) => a.contains(e),
                    _ => false,
                }
            } else {
                equals_val.is_some_and(|eq| &actual == eq)
            };

            if matched {
                let bounded_val = match actual {
                    Value::String(ref s) => Value::String(bounded(s, 10000)),
                    other => other,
                };
                return Ok(json!({
                    "tab_id": entry.id,
                    "verification": "passed",
                    "condition": condition,
                    "value": bounded_val
                }));
            }

            if Instant::now() >= deadline {
                break;
            }

            let step_ms = if condition == "ocr_text" { 120 } else { 50 };
            let stop_notified = self.stop_notify.notified();
            let _ = tokio::time::timeout(Duration::from_millis(step_ms), stop_notified).await;
        }

        let bounded_val = match actual {
            Value::String(ref s) => Value::String(bounded(s, 10000)),
            other => other,
        };
        Ok(json!({
            "tab_id": entry.id,
            "verification": "failed",
            "condition": condition,
            "value": bounded_val,
            "reason": "Postcondition was not observed before timeout."
        }))
    }

    async fn handle_capture(
        &self,
        entry: &Arc<TabEntry>,
        args: &Value,
        timeout_ms: u64,
    ) -> AgyResult<Value> {
        let max_marks = args.get("max_marks").and_then(Value::as_u64).unwrap_or(40) as usize;
        let annotate = args
            .get("annotate")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        #[derive(Debug, Clone, Deserialize)]
        struct RawDomMark {
            mark: u32,
            role: String,
            name: String,
            cx: f64,
            cy: f64,
            bounds: IntBounds,
            #[serde(default)]
            source: Option<String>,
        }

        let mut raw_marks: Option<Vec<RawDomMark>> = if annotate {
            let main_f = entry.page.resolve_frame_record(None).await?;
            let val = entry
                .page
                .call_in_frame(
                    &main_f,
                    CAPTURE_MARKS_FN,
                    &json!({
                        "maxMarks": max_marks,
                        "selector": INTERACTIVE_SELECTOR
                    }),
                    true,
                    false,
                    None,
                    timeout_ms,
                )
                .await?;
            let inner = val.get("value").cloned().unwrap_or_else(|| json!([]));
            Some(serde_json::from_value::<Vec<RawDomMark>>(inner).unwrap_or_default())
        } else {
            None
        };

        let state = self.read_stamp(entry).await?;
        let revision = entry.revision.load(Ordering::SeqCst);
        let raw_png = entry.page.capture_css_screenshot(timeout_ms).await?;
        let after_state = self.read_stamp(entry).await?;
        if entry.revision.load(Ordering::SeqCst) != revision || state != after_state {
            return Err(AgyError::new(
                "CAPTURE_CHANGED",
                "The page changed during capture. No point token was issued.",
            ));
        }

        let mut ocr_phrases_opt: Option<Vec<OcrPhrase>> = None;
        if let Some(ref mut marks_vec) = raw_marks {
            if args.get("include_ocr").and_then(Value::as_bool) == Some(true)
                && marks_vec.len() < max_marks
            {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&raw_png);
                let mut req = Map::new();
                req.insert("png_base64".to_string(), Value::String(b64));
                if let Some(lang) = args.get("language").and_then(Value::as_str) {
                    req.insert("language".to_string(), Value::String(lang.to_string()));
                }
                req.insert("timeout_ms".to_string(), json!(timeout_ms.clamp(500, 8000)));
                let scan = self.call_bridge("ocr", Value::Object(req)).await?;
                let phrases: Vec<OcrPhrase> = scan
                    .get("phrases")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| serde_json::from_value::<OcrPhrase>(v.clone()).ok())
                            .collect()
                    })
                    .unwrap_or_default();

                for p in &phrases {
                    if marks_vec.len() >= max_marks {
                        break;
                    }
                    let Some(b) = p.bounds else {
                        continue;
                    };
                    if b.width < 6 || b.height < 6 {
                        continue;
                    }
                    let area = (b.width * b.height).max(1) as f64;
                    let covered = marks_vec.iter().any(|m| {
                        let mb = m.bounds;
                        if p.x >= (mb.x as f64)
                            && p.x <= ((mb.x + mb.width) as f64)
                            && p.y >= (mb.y as f64)
                            && p.y <= ((mb.y + mb.height) as f64)
                        {
                            return true;
                        }
                        let ix = 0i64.max((mb.x + mb.width).min(b.x + b.width) - mb.x.max(b.x));
                        let iy = 0i64.max((mb.y + mb.height).min(b.y + b.height) - mb.y.max(b.y));
                        ((ix * iy) as f64) >= area * 0.35
                    });
                    if !covered {
                        let next_num = (marks_vec.len() + 1) as u32;
                        marks_vec.push(RawDomMark {
                            mark: next_num,
                            role: "ocr_text".to_string(),
                            name: bounded(&p.text, 120),
                            cx: p.x,
                            cy: p.y,
                            bounds: b,
                            source: Some("ocr".to_string()),
                        });
                    }
                }
                ocr_phrases_opt = Some(phrases);
            }
        }

        let fitted = fit_png(&raw_png, 1600)?;
        let width = fitted.width;
        let height = fitted.height;
        let scale_x = (state.width.max(1) as f64) / (width.max(1) as f64);
        let scale_y = (state.height.max(1) as f64) / (height.max(1) as f64);

        let mut final_bytes = fitted.image;
        if let Some(ref marks_vec) = raw_marks {
            if !marks_vec.is_empty() {
                let som_marks: Vec<SomMark> = marks_vec
                    .iter()
                    .map(|m| SomMark {
                        mark: m.mark,
                        bounds: SomBounds {
                            x: js_math_round((m.bounds.x as f64) / scale_x) as f64,
                            y: js_math_round((m.bounds.y as f64) / scale_y) as f64,
                            width: js_math_round((m.bounds.width as f64) / scale_x) as f64,
                            height: js_math_round((m.bounds.height as f64) / scale_y) as f64,
                        },
                    })
                    .collect();
                final_bytes = annotate_png(&final_bytes, &som_marks)?;
            }
        }

        let capture_id = format!("bcap-{}", Uuid::new_v4());
        let saved_marks = raw_marks.as_ref().map(|vec| {
            vec.iter()
                .map(|m| {
                    (
                        m.mark,
                        CaptureMarkEntry {
                            x: m.cx,
                            y: m.cy,
                            role: m.role.clone(),
                            name: m.name.clone(),
                            bounds: m.bounds,
                        },
                    )
                })
                .collect::<HashMap<u32, CaptureMarkEntry>>()
        });

        if let Ok(mut ts) = entry.state.lock() {
            ts.captures.clear();
            ts.captures.insert(
                capture_id.clone(),
                SavedCapture {
                    state: state.clone(),
                    revision,
                    width,
                    height,
                    scale_x,
                    scale_y,
                    expires_at_ms: now_epoch_ms() + 10_000,
                    marks: saved_marks,
                    ocr_phrases: ocr_phrases_opt,
                },
            );
            ts.fresh_read = true;
        }

        let b64_img = base64::engine::general_purpose::STANDARD.encode(&final_bytes);
        let mut out = Map::new();
        out.insert("tab_id".to_string(), Value::String(entry.id.clone()));
        out.insert("capture_id".to_string(), Value::String(capture_id));
        out.insert("width".to_string(), json!(width));
        out.insert("height".to_string(), json!(height));
        out.insert(
            "source_viewport".to_string(),
            json!({
                "width": state.width,
                "height": state.height
            }),
        );
        if let Some(marks_vec) = raw_marks {
            let marks_out: Vec<Value> = marks_vec
                .into_iter()
                .map(|m| {
                    let mut mo = Map::new();
                    mo.insert("mark".to_string(), json!(m.mark));
                    mo.insert("role".to_string(), Value::String(m.role));
                    mo.insert("name".to_string(), Value::String(m.name));
                    if let Some(src) = m.source {
                        mo.insert("source".to_string(), Value::String(src));
                    }
                    Value::Object(mo)
                })
                .collect();
            out.insert("marks".to_string(), Value::Array(marks_out));
        }
        out.insert("image".to_string(), Value::String(b64_img));
        out.insert(
            "coordinate_system".to_string(),
            Value::String(
                "returned image pixels mapped to this tab viewport; single use; 10s".to_string(),
            ),
        );
        out.insert("memory_only".to_string(), Value::Bool(true));
        Ok(Value::Object(out))
    }

    async fn handle_dialog<F, Fut>(
        &self,
        entry: &Arc<TabEntry>,
        args: &Value,
        dispatched: &F,
    ) -> AgyResult<Value>
    where
        F: Fn(Option<String>) -> Fut,
        Fut: std::future::Future<Output = AgyResult<()>>,
    {
        let op = args.get("operation").and_then(Value::as_str).unwrap_or("");
        let Some(dlg) = entry.page.get_dialog() else {
            if op == "inspect" {
                return Ok(json!({
                    "tab_id": entry.id,
                    "dialog": Value::Null
                }));
            }
            return Err(AgyError::new(
                "DIALOG_NOT_FOUND",
                "This tab has no pending JavaScript dialog.",
            ));
        };

        if op == "inspect" {
            return Ok(json!({
                "tab_id": entry.id,
                "dialog": {
                    "type": dlg.dialog_type,
                    "message": bounded(&dlg.message, 2000),
                    "default_value": bounded(&dlg.default_prompt, 1000)
                }
            }));
        }

        let prompt_text = args.get("prompt_text").and_then(Value::as_str);
        if prompt_text.is_some() && dlg.dialog_type != "prompt" {
            return Err(AgyError::invalid_argument(
                "prompt_text requires a prompt dialog.",
            ));
        }

        dispatched(Some(DEFAULT_BANNER_CAPTION.to_string())).await?;
        if let Ok(mut dg) = entry.page.dialog.lock() {
            *dg = None;
        }

        let pending_task = entry
            .state
            .lock()
            .ok()
            .and_then(|mut ts| ts.pending_dialog_action.take());

        entry
            .page
            .handle_dialog(op == "accept", prompt_text)
            .await?;

        if let Some(mut task) = pending_task {
            let next_dlg = entry.page.dialog_notify.notified();
            tokio::select! {
                _ = &mut task => {}
                _ = next_dlg => {
                    if entry.page.has_dialog() {
                        if let Ok(mut ts) = entry.state.lock() {
                            ts.pending_dialog_action = Some(task);
                        }
                    } else {
                        let _ = task.await;
                    }
                }
            }
        }

        if let Some(chained) = entry.page.get_dialog() {
            return Ok(json!({
                "tab_id": entry.id,
                "handled": true,
                "action": op,
                "delivery": "sent",
                "verification": "pending_dialog",
                "dialog": {
                    "type": chained.dialog_type,
                    "message": bounded(&chained.message, 2000)
                }
            }));
        }

        Ok(json!({
            "tab_id": entry.id,
            "handled": true,
            "action": op,
            "delivery": "sent"
        }))
    }

    pub async fn stop(&self, code: &str) {
        if let Ok(mut s) = self.state.lock() {
            s.interrupted = Some(code.to_string());
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
        let _ = self.dispose(false, false).await;
    }

    pub async fn close(&self, shutdown: bool) -> AgyResult<()> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.dispose(true, shutdown).await?;
        let _ = self
            .call_bridge("system", json!({ "operation": "control_end" }))
            .await;
        Ok(())
    }

    /// Disposes all browser sessions and pooled attached CDP connections on server exit.
    pub async fn shutdown(&self) {
        let _ = self.close(true).await;
    }

    async fn dispose(&self, end_scope: bool, shutdown: bool) -> AgyResult<()> {
        let _guard = self.dispose_lock.lock().await;
        self.end_workflow_activity().await;

        let (
            conn_opt,
            isolated_proc_opt,
            is_attached,
            is_ext_backed,
            hub_client_opt,
            hub_token_opt,
            all_tabs,
            pages_to_close,
            pages_to_detach_direct,
        ) = {
            let Ok(mut s) = self.state.lock() else {
                return Err(AgyError::new("BROWSER_ERROR", "State mutex poisoned"));
            };
            s.user_candidates.clear();
            if let Some(cancel) = s.event_watcher_cancel.take() {
                cancel.cancel();
            }

            let is_attached = s.attached;
            let is_ext_backed = s.extension_backed;
            let preserve_deliverable = is_attached && end_scope && !shutdown;

            let all_tabs: Vec<Arc<TabEntry>> = s.tabs.values().cloned().collect();
            let mut to_close = Vec::new();
            let mut to_detach_direct = Vec::new();

            for t in &all_tabs {
                if t.page.is_closed() {
                    continue;
                }
                let (claimed, keep) = t
                    .state
                    .lock()
                    .map(|ts| (ts.claimed_user_tab, ts.keep_open))
                    .unwrap_or((false, false));
                if !claimed && !(preserve_deliverable && keep) {
                    to_close.push(Arc::clone(&t.page));
                } else if is_attached && !is_ext_backed {
                    to_detach_direct.push(Arc::clone(&t.page));
                }
            }

            let conn_opt = s.conn.take();
            let isolated_proc_opt = s.isolated_proc.take();
            let hub_client_opt = s.hub_client.clone();
            let hub_token_opt = s.hub_session_token.clone();

            s.starter_target_id = None;
            s.context_closed = true;
            s.presented_tab_id = None;

            (
                conn_opt,
                isolated_proc_opt,
                is_attached,
                is_ext_backed,
                hub_client_opt,
                hub_token_opt,
                all_tabs,
                to_close,
                to_detach_direct,
            )
        };

        let closing_isolated_proc = !is_attached && isolated_proc_opt.is_some();
        for t in &all_tabs {
            if closing_isolated_proc || t.page.is_closed() {
                let _ = t.invalidate_sync();
            } else {
                t.invalidate().await;
            }
        }

        if let Some(ref conn) = conn_opt {
            if !closing_isolated_proc {
                for p in &pages_to_close {
                    let _ = p.close_page().await;
                }
            }
            for p in &pages_to_detach_direct {
                let _ = conn
                    .send(
                        None,
                        "Target.detachFromTarget",
                        json!({ "sessionId": p.main_session_id }),
                        2000,
                    )
                    .await;
            }

            if is_attached {
                if !shutdown {
                    if is_ext_backed {
                        if let (Some(client), Some(tok)) = (hub_client_opt, hub_token_opt) {
                            let _ = client.release_preserved_tabs(&tok).await;
                        }
                    }
                } else {
                    if let Ok(mut s) = self.state.lock() {
                        if s.cached_attached
                            .as_ref()
                            .is_some_and(|ca| Arc::ptr_eq(&ca.conn, conn))
                        {
                            s.cached_attached = None;
                        }
                    }
                    conn.close().await;
                }
            } else if let Some(proc) = isolated_proc_opt {
                proc.close_and_cleanup().await;
            } else {
                conn.close().await;
            }
        } else if let Some(proc) = isolated_proc_opt {
            proc.close_and_cleanup().await;
        }

        if shutdown {
            let pooled = self
                .state
                .lock()
                .ok()
                .and_then(|mut s| s.cached_attached.take());
            if let Some(ca) = pooled {
                ca.conn.close().await;
            }
        }

        if end_scope {
            if let Ok(mut s) = self.state.lock() {
                if s.conn.is_none() {
                    s.tabs.clear();
                    s.tabs_order.clear();
                    s.target_to_tab.clear();
                    s.scoped = false;
                    s.session_id = None;
                    s.interrupted = None;
                    s.persistent_profile = None;
                    s.starter_target_id = None;
                    s.handoff = None;
                    s.presented_tab_id = None;
                }
            }
        }

        Ok(())
    }

    // --- Chrome Profile & Extension Discovery Helpers ---

    pub fn resolve_chrome_active_ws_url() -> Option<String> {
        let base = PathBuf::from(env::var_os("LOCALAPPDATA")?);
        let candidates = [
            base.join("Google")
                .join("Chrome")
                .join("User Data")
                .join("DevToolsActivePort"),
            base.join("Google")
                .join("Chrome Beta")
                .join("User Data")
                .join("DevToolsActivePort"),
            base.join("Google")
                .join("Chrome SxS")
                .join("User Data")
                .join("DevToolsActivePort"),
        ];
        candidates
            .iter()
            .find_map(|p| read_devtools_active_port_file(p))
    }

    pub fn read_chrome_local_profiles() -> (Vec<ChromeProfileInfo>, Option<bool>) {
        let Some(local_appdata) = env::var_os("LOCALAPPDATA") else {
            return (Vec::new(), None);
        };
        let user_data_dir = PathBuf::from(local_appdata)
            .join("Google")
            .join("Chrome")
            .join("User Data");
        let local_state_path = user_data_dir.join("Local State");
        let Ok(raw) = fs::read_to_string(&local_state_path) else {
            return (Vec::new(), None);
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            return (Vec::new(), None);
        };

        let prof_section = parsed.get("profile");
        let Some(cache) = prof_section
            .and_then(|p| p.get("info_cache"))
            .and_then(Value::as_object)
        else {
            return (Vec::new(), None);
        };

        let last_used = prof_section
            .and_then(|p| p.get("last_used"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let active_set: std::collections::HashSet<String> = prof_section
            .and_then(|p| p.get("last_active_profiles"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let show_picker = prof_section
            .and_then(|p| p.get("show_picker_on_startup"))
            .and_then(Value::as_bool);

        let mut list = Vec::new();
        for (dir, raw_entry) in cache {
            if !is_chrome_profile_dir_name(dir) || !raw_entry.is_object() {
                continue;
            }
            let name = raw_entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let gaia_name = raw_entry
                .get("gaia_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let email = raw_entry
                .get("user_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let display = if !gaia_name.is_empty() {
                gaia_name.as_str()
            } else if !name.is_empty() {
                name.as_str()
            } else {
                dir.as_str()
            };
            let label = if !email.is_empty() {
                format!("{display} ({email})")
            } else {
                format!("{display} [{dir}]")
            };
            list.push(ChromeProfileInfo {
                dir: dir.clone(),
                name,
                gaia_name,
                email,
                label,
                is_last_used: dir == last_used,
                was_active: active_set.contains(dir),
                extension_installed: is_extension_installed_in_chrome_profile(
                    &user_data_dir.join(dir),
                ),
            });
        }

        list.sort_by(|a, b| {
            b.is_last_used
                .cmp(&a.is_last_used)
                .then_with(|| b.was_active.cmp(&a.was_active))
                .then_with(|| (!b.email.is_empty()).cmp(&(!a.email.is_empty())))
                .then_with(|| natural_profile_dir_cmp(&a.dir, &b.dir))
        });

        (list, show_picker)
    }

    pub fn resolve_chrome_profile_choice(
        profiles: &[ChromeProfileInfo],
        query: &str,
    ) -> AgyResult<ChromeProfileInfo> {
        let raw = query.trim();
        let lower = raw.to_lowercase();
        let folded = fold_ocr(raw);

        if let Some(by_dir) = profiles.iter().find(|p| p.dir.to_lowercase() == lower) {
            return Ok(by_dir.clone());
        }
        if let Some(by_email) = profiles
            .iter()
            .find(|p| !p.email.is_empty() && p.email.to_lowercase() == lower)
        {
            return Ok(by_email.clone());
        }
        let exact_lbl: Vec<&ChromeProfileInfo> = profiles
            .iter()
            .filter(|p| p.label.to_lowercase() == lower || fold_ocr(&p.label) == folded)
            .collect();
        if exact_lbl.len() == 1 {
            return Ok(exact_lbl[0].clone());
        }

        let fuzzy: Vec<ChromeProfileInfo> = profiles
            .iter()
            .filter(|p| {
                (!p.email.is_empty() && p.email.to_lowercase().contains(&lower))
                    || (!folded.is_empty() && fold_ocr(&p.label).contains(&folded))
                    || (!p.gaia_name.is_empty()
                        && !folded.is_empty()
                        && fold_ocr(&p.gaia_name).contains(&folded))
                    || (!p.name.is_empty()
                        && !folded.is_empty()
                        && fold_ocr(&p.name).contains(&folded))
            })
            .cloned()
            .collect();

        if fuzzy.len() == 1 {
            return Ok(fuzzy[0].clone());
        }
        if fuzzy.len() > 1 {
            let first_dir = fuzzy[0].dir.clone();
            return Err(AgyError::with_details(
                "CHROME_PROFILE_AMBIGUOUS",
                format!(
                    "Multiple Chrome accounts ({}) match '{}'. Ask the user which specific account/email to open and pass its dir (e.g. '{first_dir}') or email.",
                    fuzzy.len(),
                    bounded(raw, 80)
                ),
                json!({ "candidates": fuzzy }),
            ));
        }

        Err(AgyError::with_details(
            "CHROME_PROFILE_NOT_FOUND",
            format!("No local Chrome account matched '{}'.", bounded(raw, 80)),
            json!({ "available_profiles": profiles }),
        ))
    }

    fn probe_loopback_port(port: u16, timeout_ms: u64) -> bool {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        StdTcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).is_ok()
    }

    async fn wait_for_chrome_cdp_ready(max_wait_ms: u64) -> Option<String> {
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        while Instant::now() < deadline {
            if let Some(ws_url) = Self::resolve_chrome_active_ws_url() {
                if let Ok(parsed) = Url::parse(&ws_url) {
                    if let Some(port) = parsed.port() {
                        let ok = tokio::task::spawn_blocking(move || {
                            Self::probe_loopback_port(port, 220)
                        })
                        .await
                        .unwrap_or(false);
                        if ok {
                            return Some(ws_url);
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(160)).await;
        }
        None
    }

    fn classify_chrome_windows(windows_data: &Value) -> (Vec<Value>, Vec<Value>) {
        let arr = windows_data
            .get("windows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut tab_wins = Vec::new();
        let mut picker_wins = Vec::new();
        for w in arr {
            let app = w.get("app").and_then(Value::as_str).unwrap_or("");
            if !app.eq_ignore_ascii_case("chrome") {
                continue;
            }
            let title = w.get("title").and_then(Value::as_str).unwrap_or("").trim();
            let lower = title.to_lowercase();
            if lower.ends_with("- google chrome") {
                tab_wins.push(w);
            } else if lower.starts_with("google chrome")
                || lower.starts_with("ai đang dùng chrome")
                || lower.starts_with("who's using chrome")
            {
                picker_wins.push(w);
            }
        }
        (tab_wins, picker_wins)
    }

    async fn try_connect_extension_bridge(
        &self,
        selected_account: Option<&ChromeProfileInfo>,
        has_ext_test_hub: bool,
    ) -> Option<(ExtensionHubClient, String, String)> {
        let client = if has_ext_test_hub {
            let http_url = env::var("AGY_EXTENSION_HUB_TEST_URL").ok()?;
            let client_token = env::var("AGY_EXTENSION_HUB_TEST_TOKEN").ok()?;
            let ext_ws_url = env::var("AGY_EXTENSION_HUB_TEST_WS_URL").unwrap_or_default();
            let ext_token = env::var("AGY_EXTENSION_HUB_TEST_EXT_TOKEN").unwrap_or_default();
            ExtensionHubClient::connect(Some(HubInfo {
                pid: 0,
                port: 0,
                http_url,
                ext_ws_url,
                ext_token,
                client_token,
                started_at: None,
                health: None,
            }))
            .await
            .ok()?
        } else {
            ExtensionHubClient::connect(None).await.ok()?
        };

        let email = selected_account
            .map(|a| a.email.trim().to_lowercase())
            .unwrap_or_default();
        let test_peer_id = if has_ext_test_hub {
            env::var("AGY_EXTENSION_HUB_TEST_PEER_ID")
                .unwrap_or_default()
                .trim()
                .to_string()
        } else {
            String::new()
        };

        let mut sess = client
            .create_cdp_session(
                &email,
                &test_peer_id,
                if has_ext_test_hub { 4000 } else { 0 },
            )
            .await
            .ok()?;

        if sess.get("ok").and_then(Value::as_bool) != Some(true) && !has_ext_test_hub {
            let installed_dirs = find_chrome_profiles_with_extension(None);
            let target_dir = match selected_account {
                Some(acct) if !acct.dir.is_empty() => {
                    if installed_dirs.contains(&acct.dir) {
                        Some(acct.dir.clone())
                    } else {
                        None
                    }
                }
                _ => installed_dirs.first().cloned(),
            };
            if let Some(dir) = target_dir {
                if let Some(chrome_exe) = find_chrome_executable() {
                    let wake_url = format!("{AGY_EXTENSION_ORIGIN}/wakeup.html");
                    let profile_flag = format!("--profile-directory={dir}");
                    let _ = spawn_detached_no_inherit(
                        &chrome_exe,
                        &[&profile_flag, "--open-in-background", &wake_url],
                    );
                }
                sess = client.create_cdp_session(&email, "", 4500).await.ok()?;
            }
        }

        if sess.get("ok").and_then(Value::as_bool) == Some(true) {
            let cdp_ws_url = sess.get("cdpWsUrl")?.as_str()?.to_string();
            let session_token = sess.get("sessionToken")?.as_str()?.to_string();
            if !cdp_ws_url.is_empty() && !session_token.is_empty() {
                return Some((client, session_token, cdp_ws_url));
            }
        }
        None
    }

    async fn ensure_running_chrome(&self, args: &Value) -> AgyResult<Option<ChromeProfileInfo>> {
        let has_hook = self
            .custom_connect_hook
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        if !self.live_desktop_host || has_any_test_scope() || has_hook {
            return Ok(None);
        }

        let (profiles, show_picker_on_startup) = Self::read_chrome_local_profiles();
        let win_res = self
            .call_bridge("windows", json!({ "query": "chrome", "limit": 24 }))
            .await
            .unwrap_or_else(|_| json!({}));
        let (mut tab_wins, mut picker_wins) = Self::classify_chrome_windows(&win_res);

        let chrome_profile_arg = args.get("chrome_profile").and_then(Value::as_str);

        if chrome_profile_arg.is_none() {
            if !tab_wins.is_empty() {
                return Ok(None);
            }
            let Some(chrome_exe) = find_chrome_executable() else {
                return Ok(None);
            };
            let exe_str = chrome_exe.to_string_lossy().to_string();

            if profiles.len() > 1 {
                if picker_wins.is_empty() && show_picker_on_startup != Some(false) {
                    let _ = self
                        .call_bridge(
                            "system",
                            json!({
                                "operation": "launch",
                                "app": exe_str,
                                "activate": true
                            }),
                        )
                        .await;
                    let _ = self
                        .call_bridge("system", json!({ "operation": "control_end" }))
                        .await;
                    tokio::time::sleep(Duration::from_millis(950)).await;
                    let after_win = self
                        .call_bridge("windows", json!({ "query": "chrome", "limit": 24 }))
                        .await
                        .unwrap_or_else(|_| json!({}));
                    (tab_wins, picker_wins) = Self::classify_chrome_windows(&after_win);
                    if !tab_wins.is_empty() && picker_wins.is_empty() {
                        let _ = Self::wait_for_chrome_cdp_ready(5000).await;
                        return Ok(None);
                    }
                }
                let _ = self
                    .call_bridge("system", json!({ "operation": "control_end" }))
                    .await;
                let picker_wid = picker_wins
                    .first()
                    .and_then(|w| w.get("id"))
                    .cloned()
                    .unwrap_or(Value::Null);
                return Err(AgyError::with_details(
                    "CHROME_PROFILE_SELECTION_REQUIRED",
                    "Multiple Chrome accounts are available on this PC. Ask the user which Chrome account to open (showing name + email), then call browser_session start with chrome_profile set to the chosen dir (e.g. \"Profile 1\") or email.",
                    json!({
                        "chrome_launched": !picker_wins.is_empty(),
                        "picker_open": !picker_wins.is_empty(),
                        "picker_window_id": picker_wid,
                        "profiles": profiles
                    }),
                ));
            }

            let _ = self
                .call_bridge(
                    "system",
                    json!({
                        "operation": "launch",
                        "app": exe_str,
                        "activate": true
                    }),
                )
                .await;
            let _ = self
                .call_bridge("system", json!({ "operation": "control_end" }))
                .await;
            let _ = Self::wait_for_chrome_cdp_ready(6000).await;
            return Ok(profiles.into_iter().next());
        }

        let query = chrome_profile_arg.unwrap_or("");
        let chosen = if !profiles.is_empty() {
            Self::resolve_chrome_profile_choice(&profiles, query)?
        } else {
            let trimmed = query.trim().to_string();
            ChromeProfileInfo {
                dir: trimmed.clone(),
                name: trimmed.clone(),
                gaia_name: String::new(),
                email: String::new(),
                label: trimmed,
                is_last_used: false,
                was_active: false,
                extension_installed: false,
            }
        };

        let Some(chrome_exe) = find_chrome_executable() else {
            return Ok(Some(chosen));
        };
        let exe_str = chrome_exe.to_string_lossy().to_string();

        let mut clicked_picker_card = false;
        if let Some(picker_win) = picker_wins.first() {
            if let Some(picker_wid) = picker_win.get("id").and_then(Value::as_str) {
                let folded_email = fold_ocr(&chosen.email);
                let folded_gaia = fold_ocr(&chosen.gaia_name);
                let folded_name = fold_ocr(&chosen.name);
                let dup_count = profiles
                    .iter()
                    .filter(|p| {
                        (!folded_gaia.is_empty() && fold_ocr(&p.gaia_name) == folded_gaia)
                            || (!folded_name.is_empty() && fold_ocr(&p.name) == folded_name)
                    })
                    .count();

                if let Ok(obs) = self
                    .call_bridge(
                        "observe",
                        json!({
                            "window_id": picker_wid,
                            "depth": 8,
                            "limit": 120
                        }),
                    )
                    .await
                {
                    let items: Vec<&Value> = obs
                        .get("items")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter(|it| {
                                    it.get("enabled").and_then(Value::as_bool) != Some(false)
                                        && it.get("offscreen").and_then(Value::as_bool)
                                            != Some(true)
                                        && matches!(
                                            it.get("role").and_then(Value::as_str),
                                            Some(
                                                "button"
                                                    | "listitem"
                                                    | "group"
                                                    | "custom"
                                                    | "hyperlink"
                                            )
                                        )
                                })
                                .collect()
                        })
                        .unwrap_or_default();

                    let email_matches: Vec<&Value> = if !folded_email.is_empty() {
                        items
                            .iter()
                            .copied()
                            .filter(|it| {
                                let nm = it.get("name").and_then(Value::as_str).unwrap_or("");
                                fold_ocr(nm).contains(&folded_email)
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                    let name_matches: Vec<&Value> = if dup_count <= 1 {
                        items
                            .iter()
                            .copied()
                            .filter(|it| {
                                let fnm =
                                    fold_ocr(it.get("name").and_then(Value::as_str).unwrap_or(""));
                                !fnm.is_empty()
                                    && ((!folded_gaia.is_empty() && fnm.contains(&folded_gaia))
                                        || (!folded_name.is_empty() && fnm.contains(&folded_name)))
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                    let target_card = if email_matches.len() == 1 {
                        Some(email_matches[0])
                    } else if name_matches.len() == 1 {
                        Some(name_matches[0])
                    } else {
                        None
                    };

                    if let Some(card) = target_card {
                        if let Some(card_ref) = card.get("ref").and_then(Value::as_str) {
                            clicked_picker_card = self
                                .call_bridge(
                                    "act",
                                    json!({
                                        "action": "click",
                                        "ref": card_ref
                                    }),
                                )
                                .await
                                .is_ok();
                        }
                    }
                }
            }
        }

        if !clicked_picker_card {
            let _ = self
                .call_bridge(
                    "system",
                    json!({
                        "operation": "launch",
                        "app": exe_str,
                        "args": [format!("--profile-directory={}", chosen.dir)],
                        "activate": true
                    }),
                )
                .await;
            if let Some(picker_win) = picker_wins.first() {
                if let Some(picker_wid) = picker_win.get("id").and_then(Value::as_str) {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    let _ = self
                        .call_bridge(
                            "system",
                            json!({
                                "operation": "close_window",
                                "window_id": picker_wid
                            }),
                        )
                        .await;
                }
            }
        }

        let _ = self
            .call_bridge("system", json!({ "operation": "control_end" }))
            .await;
        let _ = Self::wait_for_chrome_cdp_ready(6500).await;
        Ok(Some(chosen))
    }
}

fn state_vis_clear(state: &Arc<Mutex<ControllerState>>, tab_id: &str) -> bool {
    let Ok(mut s) = state.lock() else {
        return false;
    };
    if s.presented_tab_id.as_deref() == Some(tab_id) {
        s.presented_tab_id = None;
        true
    } else {
        false
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal async popup attachment task"
)]
fn spawn_popup_registration(
    state: Arc<Mutex<ControllerState>>,
    bridge: Arc<dyn HostBridge>,
    conn: Arc<CdpConnection>,
    target_id: String,
    existing_session_id: Option<String>,
    initial_url: String,
    emulate_isolated_viewport: bool,
    headless: bool,
) {
    tokio::spawn(async move {
        let tab_id_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let entry_slot: Arc<Mutex<Option<Arc<TabEntry>>>> = Arc::new(Mutex::new(None));

        let entry_nav = Arc::clone(&entry_slot);
        let entry_close = Arc::clone(&entry_slot);
        let entry_crash = Arc::clone(&entry_slot);
        let entry_vis = Arc::clone(&entry_slot);

        let state_close = Arc::clone(&state);
        let bridge_close = Arc::clone(&bridge);
        let tid_close = Arc::clone(&tab_id_slot);

        let state_vis = Arc::clone(&state);
        let bridge_vis = Arc::clone(&bridge);
        let tid_vis = Arc::clone(&tab_id_slot);

        let cbs = CdpPageCallbacks {
            on_navigated: Box::new(move || {
                if let Some(e) = entry_nav.lock().ok().and_then(|g| g.clone()) {
                    let _ = e.invalidate_sync();
                }
            }),
            on_closed: Box::new(move || {
                if let Some(e) = entry_close.lock().ok().and_then(|g| g.clone()) {
                    let _ = e.invalidate_sync();
                }
                if let Some(tid) = tid_close.lock().ok().and_then(|g| g.clone()) {
                    if state_vis_clear(&state_close, &tid) {
                        let b = Arc::clone(&bridge_close);
                        tokio::spawn(async move {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = b.request(
                                    "presentation",
                                    &json!({
                                        "operation": "tab_visibility",
                                        "tab_id": tid,
                                        "visible": false
                                    }),
                                );
                            })
                            .await;
                        });
                    }
                }
            }),
            on_crashed: Box::new(move || {
                if let Some(e) = entry_crash.lock().ok().and_then(|g| g.clone()) {
                    let _ = e.invalidate_sync();
                    if let Ok(mut ts) = e.state.lock() {
                        ts.uncertain_code = Some("TAB_CRASHED".to_string());
                    }
                }
            }),
            on_visibility: Box::new(move |vis| {
                if let Some(e) = entry_vis.lock().ok().and_then(|g| g.clone()) {
                    e.tab_visible.store(vis, Ordering::SeqCst);
                }
                if let Some(tid) = tid_vis.lock().ok().and_then(|g| g.clone()) {
                    let is_pres = state_vis
                        .lock()
                        .map(|s| s.presented_tab_id.as_deref() == Some(tid.as_str()))
                        .unwrap_or(false);
                    if is_pres {
                        let b = Arc::clone(&bridge_vis);
                        tokio::spawn(async move {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = b.request(
                                    "presentation",
                                    &json!({
                                        "operation": "tab_visibility",
                                        "tab_id": tid,
                                        "visible": vis
                                    }),
                                );
                            })
                            .await;
                        });
                    }
                }
            }),
        };

        let Ok(page) = CdpPage::attach_and_init(
            Arc::clone(&conn),
            target_id.clone(),
            existing_session_id,
            initial_url,
            emulate_isolated_viewport,
            headless,
            cbs,
        )
        .await
        else {
            return;
        };

        let mut close_overflow = false;
        let registered = {
            let Ok(mut s) = state.lock() else {
                return;
            };
            if !s.scoped || s.conn.as_ref().is_none_or(|c| !Arc::ptr_eq(c, &conn)) {
                return;
            }
            if s.target_to_tab.contains_key(&target_id) {
                return;
            }
            let open_count = s.tabs.values().filter(|t| !t.page.is_closed()).count();
            if open_count >= 16 {
                close_overflow = true;
                None
            } else {
                let tab_id = format!("tab-{}", Uuid::new_v4());
                let entry = TabEntry::new(tab_id.clone(), Arc::clone(&page), false);
                s.target_to_tab.insert(target_id, tab_id.clone());
                s.tabs_order.push(tab_id.clone());
                s.tabs.insert(tab_id, Arc::clone(&entry));
                Some(entry)
            }
        };

        if close_overflow {
            let _ = page.close_page().await;
            return;
        }
        if let Some(entry) = registered {
            if let Ok(mut g) = tab_id_slot.lock() {
                *g = Some(entry.id.clone());
            }
            if let Ok(mut g) = entry_slot.lock() {
                *g = Some(entry);
            }
        }
    });
}

fn compute_wheel_deltas(args: &Value) -> (f64, f64) {
    let has_delta = args.get("delta_x").is_some() || args.get("delta_y").is_some();
    if has_delta {
        let dx = args.get("delta_x").and_then(Value::as_f64).unwrap_or(0.0);
        let dy = args.get("delta_y").and_then(Value::as_f64).unwrap_or(0.0);
        (dx, dy)
    } else {
        let dir = args
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("down");
        let vertical = matches!(dir, "up" | "down");
        let pixels = args.get("pixels").and_then(Value::as_f64).unwrap_or(480.0);
        let signed = if matches!(dir, "up" | "left") {
            -pixels
        } else {
            pixels
        };
        if vertical {
            (0.0, signed)
        } else {
            (signed, 0.0)
        }
    }
}

fn format_snapshot_tree(items: &[Value], item_depths: &[(usize, Option<String>)]) -> String {
    let mut lines = Vec::with_capacity(items.len() + 2);
    let mut current_frame: Option<String> = None;

    for (i, it) in items.iter().enumerate() {
        let (depth, ref frame_label) = item_depths.get(i).cloned().unwrap_or((0, None));
        if let Some(ref fl) = frame_label {
            if current_frame.as_ref() != Some(fl) {
                current_frame = Some(fl.clone());
                let clean_fl = collapse_newlines(fl);
                lines.push(format!("[iframe \"{clean_fl}\"]"));
            }
        }
        let indent_count = 8.min(depth + usize::from(frame_label.is_some()));
        let pad = "  ".repeat(indent_count);
        let ref_id = it.get("ref").and_then(Value::as_str).unwrap_or("");
        let role = it.get("role").and_then(Value::as_str).unwrap_or("");
        let mut line = format!("{pad}[{ref_id}] {role}");

        if let Some(name) = it
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let clean_name = bounded(&collapse_newlines(name), 140);
            line.push_str(&format!(" \"{clean_name}\""));
        }
        if let Some(val) = it
            .get("value")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let clean_val = bounded(&collapse_newlines(val), 80);
            line.push_str(&format!(" val=\"{clean_val}\""));
        }

        let mut flags = Vec::new();
        if it.get("disabled").and_then(Value::as_bool) == Some(true) {
            flags.push("disabled");
        }
        if matches!(
            role,
            "checkbox" | "radio" | "menuitemcheckbox" | "menuitemradio" | "switch"
        ) {
            match it.get("checked").and_then(Value::as_bool) {
                Some(true) => flags.push("checked"),
                Some(false) => flags.push("unchecked"),
                None => {}
            }
        }
        if it.get("occluded").and_then(Value::as_bool) == Some(true) {
            flags.push("occluded");
        }
        if it.get("password").and_then(Value::as_bool) == Some(true) {
            flags.push("password");
        }
        if !flags.is_empty() {
            line.push_str(&format!(" [{}]", flags.join(", ")));
        }
        lines.push(line);
    }

    lines.join("\n")
}

fn collapse_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_nl = false;
    for ch in s.chars() {
        if ch == '\r' || ch == '\n' {
            if !in_nl {
                out.push(' ');
                in_nl = true;
            }
        } else {
            in_nl = false;
            out.push(ch);
        }
    }
    out
}

fn natural_profile_dir_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    if a == b {
        return std::cmp::Ordering::Equal;
    }
    if a == "Default" {
        return std::cmp::Ordering::Less;
    }
    if b == "Default" {
        return std::cmp::Ordering::Greater;
    }
    match (a.strip_prefix("Profile "), b.strip_prefix("Profile ")) {
        (Some(na), Some(nb)) => match (na.parse::<u64>(), nb.parse::<u64>()) {
            (Ok(ia), Ok(ib)) => ia.cmp(&ib),
            _ => a.cmp(b),
        },
        _ => a.cmp(b),
    }
}

/// Normalizes an HTTP(S) URL for within-session work-tab deduplication.
fn normalize_dedup_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host_raw = url.host_str()?.to_ascii_lowercase();
    let host = host_raw.strip_prefix("www.").unwrap_or(&host_raw);
    let port_str = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = url.path().trim_end_matches('/');
    let query_str = url.query().map(|q| format!("?{q}")).unwrap_or_default();
    let frag_str = url
        .fragment()
        .filter(|f| !f.is_empty())
        .map(|f| format!("#{}", f.trim_end_matches('/')))
        .unwrap_or_default();
    Some(format!("{scheme}://{host}{port_str}{path}{query_str}{frag_str}"))
}

#[cfg(test)]
mod tests {
    use super::normalize_dedup_url;

    #[test]
    fn normalize_dedup_url_handles_www_trailing_slash_and_queries() {
        assert_eq!(normalize_dedup_url("about:blank"), None);
        assert_eq!(
            normalize_dedup_url("https://www.facebook.com/"),
            normalize_dedup_url("https://facebook.com")
        );
        assert_ne!(
            normalize_dedup_url("http://127.0.0.1:8080/main?tab=A"),
            normalize_dedup_url("http://127.0.0.1:8080/main?tab=B")
        );
    }
}
