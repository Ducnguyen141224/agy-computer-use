use crate::extension_hub::loopback_http_json;
use crate::js_snippets::{
    ELEMENT_INFO_FN, SCROLL_INTO_VIEW_FN, VISIBILITY_HOOK_SOURCE, VISIBILITY_WORLD_NAME,
};
use crate::util::{find_chrome_executable, find_edge_executable, normalize_key_part};
use agy_protocol::{AgyError, AgyResult};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, oneshot, Notify};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use uuid::Uuid;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub session_id: Option<String>,
    pub method: String,
    pub params: Value,
}

#[derive(Debug)]
enum CdpWsCmd {
    Send(String),
    Close,
}

type CdpPendingMap = HashMap<u64, oneshot::Sender<Result<Value, AgyError>>>;

pub struct CdpConnection {
    tx: mpsc::UnboundedSender<CdpWsCmd>,
    event_tx: broadcast::Sender<CdpEvent>,
    pending: Arc<Mutex<CdpPendingMap>>,
    seq: AtomicU64,
    connected: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
}

impl CdpConnection {
    pub async fn connect(endpoint: &str, timeout_ms: u64) -> AgyResult<Arc<Self>> {
        let ws_url = resolve_cdp_ws_url(endpoint, timeout_ms).await?;

        let mut ws_cfg = WebSocketConfig::default();
        ws_cfg.max_message_size = Some(64 * 1024 * 1024);
        ws_cfg.max_frame_size = Some(64 * 1024 * 1024);

        let connect_fut =
            tokio_tungstenite::connect_async_with_config(&ws_url, Some(ws_cfg), false);
        let (ws_stream, _) = tokio::time::timeout(Duration::from_millis(timeout_ms), connect_fut)
            .await
            .map_err(|_| {
                AgyError::new(
                    "BROWSER_TIMEOUT",
                    format!("Timed out connecting to CDP WebSocket: {ws_url}"),
                )
            })?
            .map_err(|e| {
                AgyError::new(
                    "BROWSER_DISCONNECTED",
                    format!("Failed connecting to CDP WebSocket: {e}"),
                )
            })?;

        let (mut ws_sink, mut ws_source) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<CdpWsCmd>();
        let (event_tx, _) = broadcast::channel::<CdpEvent>(2048);
        let pending: Arc<Mutex<CdpPendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let connected = Arc::new(AtomicBool::new(true));
        let disconnect_notify = Arc::new(Notify::new());

        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    CdpWsCmd::Send(raw) => {
                        if ws_sink.send(Message::Text(raw.into())).await.is_err() {
                            break;
                        }
                    }
                    CdpWsCmd::Close => {
                        let _ = ws_sink.send(Message::Close(None)).await;
                        let _ = ws_sink.close().await;
                        break;
                    }
                }
            }
        });

        let pending_reader = Arc::clone(&pending);
        let connected_reader = Arc::clone(&connected);
        let event_tx_reader = event_tx.clone();
        let disc_notify_reader = Arc::clone(&disconnect_notify);

        tokio::spawn(async move {
            while let Some(msg_res) = ws_source.next().await {
                let Ok(msg) = msg_res else {
                    break;
                };
                let raw_text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(val) = serde_json::from_str::<Value>(&raw_text) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(Value::as_u64) {
                    let sender = pending_reader.lock().ok().and_then(|mut m| m.remove(&id));
                    if let Some(sender) = sender {
                        if let Some(err_obj) = val.get("error") {
                            let msg = err_obj
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("CDP command failed")
                                .to_string();
                            let data = err_obj.get("data").and_then(Value::as_str).unwrap_or("");
                            let full = if data.is_empty() {
                                msg
                            } else {
                                format!("{msg}: {data}")
                            };
                            let _ = sender.send(Err(AgyError::new("CDP_ERROR", full)));
                        } else {
                            let res = val.get("result").cloned().unwrap_or_else(|| json!({}));
                            let _ = sender.send(Ok(res));
                        }
                    }
                } else if let Some(method) = val.get("method").and_then(Value::as_str) {
                    let session_id = val
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let params = val.get("params").cloned().unwrap_or_else(|| json!({}));
                    let _ = event_tx_reader.send(CdpEvent {
                        session_id,
                        method: method.to_string(),
                        params,
                    });
                }
            }

            connected_reader.store(false, Ordering::SeqCst);
            if let Ok(mut map) = pending_reader.lock() {
                for (_, sender) in map.drain() {
                    let _ = sender.send(Err(AgyError::new(
                        "BROWSER_DISCONNECTED",
                        "CDP WebSocket disconnected.",
                    )));
                }
            }
            let _ = event_tx_reader.send(CdpEvent {
                session_id: None,
                method: "__agy.disconnected".to_string(),
                params: json!({}),
            });
            disc_notify_reader.notify_waiters();
        });

        Ok(Arc::new(Self {
            tx,
            event_tx,
            pending,
            seq: AtomicU64::new(0),
            connected,
            disconnect_notify,
        }))
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.event_tx.subscribe()
    }

    pub fn disconnect_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.disconnect_notify)
    }

    pub async fn send(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout_ms: u64,
    ) -> AgyResult<Value> {
        if !self.is_connected() {
            return Err(AgyError::new(
                "BROWSER_DISCONNECTED",
                "CDP WebSocket is not connected.",
            ));
        }
        let id = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let Ok(mut map) = self.pending.lock() else {
                return Err(AgyError::new("CDP_ERROR", "CDP pending mutex poisoned"));
            };
            map.insert(id, resp_tx);
        }

        let mut payload = serde_json::Map::new();
        payload.insert("id".to_string(), json!(id));
        if let Some(sid) = session_id {
            if !sid.is_empty() {
                payload.insert("sessionId".to_string(), Value::String(sid.to_string()));
            }
        }
        payload.insert("method".to_string(), Value::String(method.to_string()));
        payload.insert("params".to_string(), params);

        let raw = serde_json::to_string(&Value::Object(payload)).map_err(|e| {
            AgyError::new("CDP_ERROR", format!("Serialize CDP message failed: {e}"))
        })?;

        if self.tx.send(CdpWsCmd::Send(raw)).is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            self.connected.store(false, Ordering::SeqCst);
            return Err(AgyError::new(
                "BROWSER_DISCONNECTED",
                "CDP WebSocket channel closed.",
            ));
        }

        match tokio::time::timeout(Duration::from_millis(timeout_ms), resp_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(AgyError::new(
                "BROWSER_DISCONNECTED",
                "CDP WebSocket disconnected while awaiting response.",
            )),
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err(AgyError::new(
                    "BROWSER_TIMEOUT",
                    format!("CDP command timed out after {timeout_ms}ms: {method}"),
                ))
            }
        }
    }

    pub async fn close(&self) {
        self.connected.store(false, Ordering::SeqCst);
        let _ = self.tx.send(CdpWsCmd::Close);
        if let Ok(mut map) = self.pending.lock() {
            for (_, sender) in map.drain() {
                let _ = sender.send(Err(AgyError::new(
                    "BROWSER_DISCONNECTED",
                    "CDP connection closed.",
                )));
            }
        }
        self.disconnect_notify.notify_waiters();
    }
}

async fn resolve_cdp_ws_url(endpoint: &str, timeout_ms: u64) -> AgyResult<String> {
    if endpoint.starts_with("ws://") || endpoint.starts_with("wss://") {
        return Ok(endpoint.to_string());
    }
    if endpoint.starts_with("http://") {
        let (status, info) = loopback_http_json(
            endpoint.trim_end_matches('/'),
            "/json/version",
            "GET",
            &[],
            None,
            timeout_ms.min(6000),
        )
        .await?;
        if status == 200 {
            if let Some(ws_url) = info.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                if !ws_url.is_empty() {
                    return Ok(ws_url.to_string());
                }
            }
        }
        return Err(AgyError::new(
            "BROWSER_DISCONNECTED",
            format!("CDP endpoint {endpoint} did not return webSocketDebuggerUrl."),
        ));
    }
    Err(AgyError::new(
        "BROWSER_DISCONNECTED",
        format!("Unsupported CDP endpoint: {endpoint}"),
    ))
}

pub struct IsolatedBrowserProcess {
    child: Mutex<Option<Child>>,
    cleaned_up: AtomicBool,
    pub profile_dir: PathBuf,
    pub is_persistent: bool,
    pub conn: Arc<CdpConnection>,
}

impl IsolatedBrowserProcess {
    pub fn pid(&self) -> Option<u32> {
        self.child.lock().ok()?.as_ref().map(Child::id)
    }

    pub async fn launch(
        channel: &str,
        headless: bool,
        persistent_dir: Option<PathBuf>,
        timeout_ms: u64,
    ) -> AgyResult<Arc<Self>> {
        let exe = if channel == "edge" {
            find_edge_executable().ok_or_else(|| {
                AgyError::new(
                    "BROWSER_LAUNCH_FAILED",
                    "Microsoft Edge executable (msedge.exe) was not found on this PC.",
                )
            })?
        } else {
            find_chrome_executable()
                .or_else(find_edge_executable)
                .ok_or_else(|| {
                    AgyError::new(
                        "BROWSER_LAUNCH_FAILED",
                        "Google Chrome executable (chrome.exe) was not found on this PC.",
                    )
                })?
        };

        let (profile_dir, is_persistent) = match persistent_dir {
            Some(dir) => {
                fs::create_dir_all(&dir).map_err(|e| {
                    AgyError::new(
                        "BROWSER_LAUNCH_FAILED",
                        format!("Failed creating persistent profile directory: {e}"),
                    )
                })?;
                (dir, true)
            }
            None => {
                let dir = env::temp_dir()
                    .join(format!("playwright_chromiumdev_profile-{}", Uuid::new_v4()));
                fs::create_dir_all(&dir).map_err(|e| {
                    AgyError::new(
                        "BROWSER_LAUNCH_FAILED",
                        format!("Failed creating temporary profile directory: {e}"),
                    )
                })?;
                (dir, false)
            }
        };

        // Remove any stale DevToolsActivePort from a previous persistent run before spawning
        let active_port_file = profile_dir.join("DevToolsActivePort");
        let _ = fs::remove_file(&active_port_file);

        let mut args = vec![
            "--remote-debugging-port=0".to_string(),
            "--remote-debugging-address=127.0.0.1".to_string(),
            format!("--user-data-dir={}", profile_dir.display()),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-field-trial-config".to_string(),
            "--disable-background-networking".to_string(),
            "--disable-background-timer-throttling".to_string(),
            "--disable-backgrounding-occluded-windows".to_string(),
            "--disable-renderer-backgrounding".to_string(),
            "--disable-back-forward-cache".to_string(),
            "--disable-client-side-phishing-detection".to_string(),
            "--disable-default-apps".to_string(),
            "--disable-hang-monitor".to_string(),
            "--disable-ipc-flooding-protection".to_string(),
            "--disable-popup-blocking".to_string(),
            "--disable-prompt-on-repost".to_string(),
            "--disable-sync".to_string(),
            "--enable-automation".to_string(),
            "--enable-features=CDPScreenshotNewSurface".to_string(),
            "--force-color-profile=srgb".to_string(),
            "--edge-skip-compat-layer-relaunch".to_string(),
            "--password-store=basic".to_string(),
            "--no-service-autorun".to_string(),
        ];
        if headless {
            args.push("--headless=new".to_string());
            args.push("--window-size=1280,800".to_string());
        } else {
            args.push("--window-position=80,36".to_string());
            args.push("--window-size=1320,920".to_string());
        }
        args.push("about:blank".to_string());

        let mut cmd = Command::new(&exe);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        if headless {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|e| {
            if !is_persistent {
                let _ = fs::remove_dir_all(&profile_dir);
            }
            AgyError::new(
                "BROWSER_LAUNCH_FAILED",
                format!("Failed spawning {}: {e}", exe.display()),
            )
        })?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(5000));
        let mut ws_url: Option<String> = None;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                if !is_persistent {
                    let _ = fs::remove_dir_all(&profile_dir);
                }
                return Err(AgyError::new(
                    "BROWSER_LAUNCH_FAILED",
                    format!("Browser process exited early with status: {status}"),
                ));
            }
            if let Some(parsed_ws) = read_devtools_active_port_file(&active_port_file) {
                ws_url = Some(parsed_ws);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let Some(ws_url) = ws_url else {
            let _ = child.kill();
            let _ = child.wait();
            if !is_persistent {
                let _ = fs::remove_dir_all(&profile_dir);
            }
            return Err(AgyError::new(
                "BROWSER_TIMEOUT",
                "Timed out waiting for isolated browser DevToolsActivePort.",
            ));
        };

        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .max(2000) as u64;
        let conn = match CdpConnection::connect(&ws_url, rem_ms).await {
            Ok(c) => c,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                if !is_persistent {
                    let _ = fs::remove_dir_all(&profile_dir);
                }
                return Err(err);
            }
        };

        Ok(Arc::new(Self {
            child: Mutex::new(Some(child)),
            cleaned_up: AtomicBool::new(false),
            profile_dir,
            is_persistent,
            conn,
        }))
    }

    pub async fn close_and_cleanup(&self) {
        self.cleaned_up.store(true, Ordering::SeqCst);
        if self.is_persistent && self.conn.is_connected() {
            let _ = self.conn.send(None, "Browser.close", json!({}), 800).await;
        }
        self.conn.close().await;

        let child_opt = self.child.lock().ok().and_then(|mut g| g.take());
        let profile_dir = self.profile_dir.clone();
        let is_persistent = self.is_persistent;

        let _ = tokio::task::spawn_blocking(move || {
            if let Some(mut child) = child_opt {
                if is_persistent {
                    for _ in 0..20 {
                        if let Ok(Some(_)) = child.try_wait() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(30));
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
            }
            if !is_persistent && profile_dir.exists() {
                std::thread::spawn(move || {
                    for _ in 0..45 {
                        if fs::remove_dir_all(&profile_dir).is_ok() || !profile_dir.exists() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                });
            }
        })
        .await;
    }
}

impl Drop for IsolatedBrowserProcess {
    fn drop(&mut self) {
        if let Ok(mut g) = self.child.lock() {
            if let Some(mut child) = g.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if !self.cleaned_up.swap(true, Ordering::SeqCst)
            && !self.is_persistent
            && self.profile_dir.exists()
        {
            let dir = self.profile_dir.clone();
            std::thread::spawn(move || {
                for _ in 0..45 {
                    if fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        }
    }
}

pub fn read_devtools_active_port_file(file: &Path) -> Option<String> {
    if !file.is_file() {
        return None;
    }
    let raw = fs::read_to_string(file).ok()?;
    let mut lines = raw.trim().lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    if port == 0 {
        return None;
    }
    let ws_path = lines.next()?.trim();
    if !ws_path.starts_with("/devtools/browser/") {
        return None;
    }
    Some(format!("ws://127.0.0.1:{port}{ws_path}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsDialogInfo {
    pub dialog_type: String,
    pub message: String,
    pub default_prompt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RectBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementInfo {
    pub tag: String,
    #[serde(rename = "type")]
    pub input_type: String,
    pub role: String,
    pub name: String,
    pub password: bool,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub contenteditable: Option<bool>,
    #[serde(default)]
    pub checked: Option<bool>,
    pub disabled: bool,
    pub visible: bool,
    pub href: Option<String>,
    pub bounds: IntBounds,
}

impl ElementInfo {
    pub fn identity(&self) -> String {
        serde_json::to_string(&json!([
            self.tag,
            self.input_type,
            self.role,
            self.name,
            self.href
        ]))
        .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntBounds {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

#[derive(Debug, Clone)]
pub struct RemoteElementHandle {
    pub cdp_session_id: String,
    pub cdp_frame_id: String,
    pub agy_frame_id: String,
    pub object_id: String,
}

#[derive(Debug, Clone)]
pub struct FrameRecord {
    pub cdp_frame_id: String,
    pub agy_frame_id: String,
    pub parent_cdp_id: Option<String>,
    pub cdp_session_id: String,
    pub default_context_id: Option<i64>,
    pub name: String,
    pub url: String,
    pub is_main: bool,
    pub detached: bool,
}

#[derive(Default)]
struct FrameTable {
    main_cdp_frame_id: String,
    ordered_cdp_ids: Vec<String>,
    by_cdp_id: HashMap<String, FrameRecord>,
    agy_to_cdp: HashMap<String, String>,
    context_to_frame: HashMap<(String, i64), String>,
    child_sessions: HashSet<String>,
    main_loader_id: String,
    dom_content_loaded_loaders: HashSet<String>,
}

impl FrameTable {
    fn upsert_frame(
        &mut self,
        cdp_id: &str,
        parent_id: Option<String>,
        default_session_id: &str,
        name: Option<String>,
        url: Option<String>,
        is_main: bool,
    ) -> String {
        if is_main {
            self.main_cdp_frame_id = cdp_id.to_string();
        }
        if let Some(rec) = self.by_cdp_id.get_mut(cdp_id) {
            rec.detached = false;
            if parent_id.is_some() {
                rec.parent_cdp_id = parent_id;
            }
            if let Some(n) = name {
                rec.name = n;
            }
            if let Some(u) = url {
                if !u.is_empty() {
                    rec.url = u;
                }
            }
            if is_main {
                rec.is_main = true;
            }
            return rec.agy_frame_id.clone();
        }

        let agy_id = format!("frame-{}", Uuid::new_v4());
        let rec = FrameRecord {
            cdp_frame_id: cdp_id.to_string(),
            agy_frame_id: agy_id.clone(),
            parent_cdp_id: parent_id,
            cdp_session_id: default_session_id.to_string(),
            default_context_id: None,
            name: name.unwrap_or_default(),
            url: url.unwrap_or_default(),
            is_main,
            detached: false,
        };
        self.ordered_cdp_ids.push(cdp_id.to_string());
        self.agy_to_cdp.insert(agy_id.clone(), cdp_id.to_string());
        self.by_cdp_id.insert(cdp_id.to_string(), rec);
        agy_id
    }

    fn ingest_frame_tree_json(
        &mut self,
        tree_node: &Value,
        default_session_id: &str,
        is_root: bool,
    ) {
        let Some(frame) = tree_node.get("frame") else {
            return;
        };
        let Some(fid) = frame.get("id").and_then(Value::as_str) else {
            return;
        };
        let parent_id = frame
            .get("parentId")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let name = frame
            .get("name")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let url_base = frame.get("url").and_then(Value::as_str).unwrap_or("");
        let frag = frame
            .get("urlFragment")
            .and_then(Value::as_str)
            .unwrap_or("");
        let full_url = format!("{url_base}{frag}");
        if is_root {
            if let Some(lid) = frame.get("loaderId").and_then(Value::as_str) {
                self.main_loader_id = lid.to_string();
            }
        }
        self.upsert_frame(
            fid,
            parent_id,
            default_session_id,
            name,
            Some(full_url),
            is_root,
        );
        if let Some(children) = tree_node.get("childFrames").and_then(Value::as_array) {
            for child in children {
                self.ingest_frame_tree_json(child, default_session_id, false);
            }
        }
    }
}

pub struct CdpPageCallbacks {
    pub on_navigated: Box<dyn Fn() + Send + Sync>,
    pub on_closed: Box<dyn Fn() + Send + Sync>,
    pub on_crashed: Box<dyn Fn() + Send + Sync>,
    pub on_visibility: Box<dyn Fn(bool) + Send + Sync>,
}

pub struct CdpPage {
    pub conn: Arc<CdpConnection>,
    pub target_id: String,
    pub main_session_id: String,
    pub emulate_isolated_viewport: bool,
    headless: bool,
    url: Mutex<String>,
    closed: AtomicBool,
    crashed: AtomicBool,
    last_paint_ms: AtomicU64,
    last_dom_ready_ms: AtomicU64,
    frames: Mutex<FrameTable>,
    pub dialog: Mutex<Option<JsDialogInfo>>,
    pub close_notify: Notify,
    pub nav_notify: Notify,
    pub dialog_notify: Notify,
    drag_intercept_data: Mutex<Option<Value>>,
    drag_notify: Notify,
}

fn cdp_now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl CdpPage {
    pub async fn attach_and_init(
        conn: Arc<CdpConnection>,
        target_id: String,
        existing_session_id: Option<String>,
        initial_url: String,
        emulate_isolated_viewport: bool,
        headless: bool,
        callbacks: CdpPageCallbacks,
    ) -> AgyResult<Arc<Self>> {
        let main_session_id = match existing_session_id {
            Some(sid) => sid,
            None => {
                let attached = conn
                    .send(
                        None,
                        "Target.attachToTarget",
                        json!({ "targetId": target_id, "flatten": true }),
                        8000,
                    )
                    .await?;
                attached
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AgyError::new("CDP_ERROR", "Missing sessionId on attachToTarget")
                    })?
                    .to_string()
            }
        };

        let page = Arc::new(Self {
            conn: Arc::clone(&conn),
            target_id,
            main_session_id,
            emulate_isolated_viewport,
            headless,
            url: Mutex::new(if initial_url.is_empty() {
                "about:blank".to_string()
            } else {
                initial_url
            }),
            closed: AtomicBool::new(false),
            crashed: AtomicBool::new(false),
            last_paint_ms: AtomicU64::new(0),
            last_dom_ready_ms: AtomicU64::new(0),
            frames: Mutex::new(FrameTable::default()),
            dialog: Mutex::new(None),
            close_notify: Notify::new(),
            nav_notify: Notify::new(),
            dialog_notify: Notify::new(),
            drag_intercept_data: Mutex::new(None),
            drag_notify: Notify::new(),
        });

        let mut rx = conn.subscribe();
        let page_ev = Arc::clone(&page);
        let cbs = Arc::new(callbacks);
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if page_ev.handle_cdp_event(ev, &cbs) {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        page_ev.mark_closed(&cbs);
                        break;
                    }
                }
            }
        });

        let sid = page.main_session_id.as_str();
        let (_wake_res, page_res, _dom_res, runtime_res, _focus_res) = tokio::join!(
            conn.send(
                Some(sid),
                "Page.setWebLifecycleState",
                json!({ "state": "active" }),
                1500,
            ),
            conn.send(Some(sid), "Page.enable", json!({}), 5000),
            conn.send(Some(sid), "DOM.enable", json!({}), 5000),
            conn.send(Some(sid), "Runtime.enable", json!({}), 5000),
            conn.send(
                Some(sid),
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
                3000,
            ),
        );
        page_res?;
        runtime_res?;

        let (_lifecycle_res, _auto_attach_res, _dl_res) = tokio::join!(
            conn.send(
                Some(sid),
                "Page.setLifecycleEventsEnabled",
                json!({ "enabled": true }),
                5000,
            ),
            conn.send(
                Some(sid),
                "Target.setAutoAttach",
                json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": false,
                    "flatten": true
                }),
                5000,
            ),
            conn.send(
                None,
                "Browser.setDownloadBehavior",
                json!({ "behavior": "deny" }),
                3000,
            ),
        );

        if emulate_isolated_viewport {
            let _ = conn
                .send(
                    Some(sid),
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width": 1280,
                        "height": 800,
                        "deviceScaleFactor": 1,
                        "mobile": false
                    }),
                    5000,
                )
                .await;
        }

        page.refresh_frame_tree().await;

        if !headless {
            page.install_visibility_watcher().await;
        }

        let _ = conn
            .send(
                Some(sid),
                "Runtime.runIfWaitingForDebugger",
                json!({}),
                2000,
            )
            .await;

        Ok(page)
    }

    fn mark_closed(&self, cbs: &CdpPageCallbacks) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.close_notify.notify_waiters();
            self.nav_notify.notify_waiters();
            self.dialog_notify.notify_waiters();
            (cbs.on_closed)();
        }
    }

    /// Returns `true` when this page is permanently closed and its event task can exit.
    fn handle_cdp_event(self: &Arc<Self>, ev: CdpEvent, cbs: &Arc<CdpPageCallbacks>) -> bool {
        if ev.method == "__agy.disconnected" {
            self.mark_closed(cbs);
            return true;
        }

        // Global target events (session_id == None or browser alias)
        if ev.session_id.is_none() {
            match ev.method.as_str() {
                "Target.targetDestroyed" => {
                    if ev.params.get("targetId").and_then(Value::as_str)
                        == Some(self.target_id.as_str())
                    {
                        self.mark_closed(cbs);
                        return true;
                    }
                }
                "Target.detachedFromTarget" => {
                    let det_sid = ev.params.get("sessionId").and_then(Value::as_str);
                    let det_tid = ev.params.get("targetId").and_then(Value::as_str);
                    if det_sid == Some(self.main_session_id.as_str())
                        || det_tid == Some(self.target_id.as_str())
                    {
                        self.mark_closed(cbs);
                        return true;
                    }
                    if let Some(csid) = det_sid {
                        if let Ok(mut ft) = self.frames.lock() {
                            ft.child_sessions.remove(csid);
                        }
                    }
                }
                "Target.targetInfoChanged" => {
                    if let Some(ti) = ev.params.get("targetInfo") {
                        if ti.get("targetId").and_then(Value::as_str)
                            == Some(self.target_id.as_str())
                        {
                            if let Some(u) = ti.get("url").and_then(Value::as_str) {
                                if !u.is_empty() {
                                    if let Ok(mut guard) = self.url.lock() {
                                        *guard = u.to_string();
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            return false;
        }

        let Some(ref ev_sid) = ev.session_id else {
            return false;
        };

        let belongs = if ev_sid == &self.main_session_id {
            true
        } else {
            self.frames
                .lock()
                .map(|ft| ft.child_sessions.contains(ev_sid))
                .unwrap_or(false)
        };
        if !belongs {
            return false;
        }

        match ev.method.as_str() {
            "Target.attachedToTarget" => {
                let Some(child_sid) = ev.params.get("sessionId").and_then(Value::as_str) else {
                    return false;
                };
                let target_info = ev.params.get("targetInfo").cloned().unwrap_or_default();
                let t_type = target_info
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let child_tid = target_info
                    .get("targetId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let child_url = target_info
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();

                if t_type == "iframe" && !child_sid.is_empty() {
                    if let Ok(mut ft) = self.frames.lock() {
                        ft.child_sessions.insert(child_sid.to_string());
                        if !child_tid.is_empty() {
                            ft.upsert_frame(
                                &child_tid,
                                None,
                                child_sid,
                                None,
                                Some(child_url),
                                false,
                            );
                            if let Some(rec) = ft.by_cdp_id.get_mut(&child_tid) {
                                rec.cdp_session_id = child_sid.to_string();
                                rec.default_context_id = None;
                            }
                        }
                    }
                    let conn = Arc::clone(&self.conn);
                    let csid_owned = child_sid.to_string();
                    let page_clone = Arc::clone(self);
                    tokio::spawn(async move {
                        let _ = conn
                            .send(Some(&csid_owned), "Page.enable", json!({}), 4000)
                            .await;
                        let _ = conn
                            .send(
                                Some(&csid_owned),
                                "Page.setLifecycleEventsEnabled",
                                json!({ "enabled": true }),
                                4000,
                            )
                            .await;
                        let _ = conn
                            .send(Some(&csid_owned), "DOM.enable", json!({}), 4000)
                            .await;
                        let _ = conn
                            .send(Some(&csid_owned), "Runtime.enable", json!({}), 4000)
                            .await;
                        let _ = conn
                            .send(
                                Some(&csid_owned),
                                "Target.setAutoAttach",
                                json!({
                                    "autoAttach": true,
                                    "waitForDebuggerOnStart": false,
                                    "flatten": true
                                }),
                                4000,
                            )
                            .await;
                        let _ = conn
                            .send(
                                Some(&csid_owned),
                                "Runtime.runIfWaitingForDebugger",
                                json!({}),
                                2000,
                            )
                            .await;
                        page_clone.nav_notify.notify_waiters();
                    });
                } else if !child_sid.is_empty() {
                    let conn = Arc::clone(&self.conn);
                    let csid_owned = child_sid.to_string();
                    tokio::spawn(async move {
                        let _ = conn
                            .send(
                                Some(&csid_owned),
                                "Runtime.runIfWaitingForDebugger",
                                json!({}),
                                2000,
                            )
                            .await;
                    });
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(csid) = ev.params.get("sessionId").and_then(Value::as_str) {
                    if csid == self.main_session_id {
                        self.mark_closed(cbs);
                        return true;
                    }
                    if let Ok(mut ft) = self.frames.lock() {
                        ft.child_sessions.remove(csid);
                    }
                }
            }
            "Runtime.executionContextCreated" => {
                if let Some(ctx) = ev.params.get("context") {
                    let ctx_id = ctx.get("id").and_then(Value::as_i64);
                    let aux = ctx.get("auxData");
                    let is_default = aux
                        .and_then(|a| a.get("isDefault"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let frame_id = aux
                        .and_then(|a| a.get("frameId"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if is_default && !frame_id.is_empty() {
                        if let Some(cid) = ctx_id {
                            if let Ok(mut ft) = self.frames.lock() {
                                let is_main = ft.main_cdp_frame_id.is_empty()
                                    && ev_sid == &self.main_session_id;
                                ft.upsert_frame(frame_id, None, ev_sid, None, None, is_main);
                                if let Some(rec) = ft.by_cdp_id.get_mut(frame_id) {
                                    rec.cdp_session_id = ev_sid.clone();
                                    rec.default_context_id = Some(cid);
                                }
                                ft.context_to_frame
                                    .insert((ev_sid.clone(), cid), frame_id.to_string());
                            }
                            self.nav_notify.notify_waiters();
                        }
                    }
                }
            }
            "Runtime.executionContextDestroyed" => {
                if let Some(cid) = ev.params.get("executionContextId").and_then(Value::as_i64) {
                    if let Ok(mut ft) = self.frames.lock() {
                        if let Some(fid) = ft.context_to_frame.remove(&(ev_sid.clone(), cid)) {
                            if let Some(rec) = ft.by_cdp_id.get_mut(&fid) {
                                if rec.default_context_id == Some(cid)
                                    && &rec.cdp_session_id == ev_sid
                                {
                                    rec.default_context_id = None;
                                }
                            }
                        }
                    }
                }
            }
            "Runtime.executionContextsCleared" => {
                if let Ok(mut ft) = self.frames.lock() {
                    for rec in ft.by_cdp_id.values_mut() {
                        if &rec.cdp_session_id == ev_sid {
                            rec.default_context_id = None;
                        }
                    }
                    ft.context_to_frame.retain(|(s, _), _| s != ev_sid);
                }
            }
            "Page.frameAttached" => {
                let fid = ev
                    .params
                    .get("frameId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let pid = ev
                    .params
                    .get("parentFrameId")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                if !fid.is_empty() {
                    if let Ok(mut ft) = self.frames.lock() {
                        ft.upsert_frame(fid, pid, ev_sid, None, None, false);
                    }
                }
            }
            "Page.frameDetached" => {
                let fid = ev
                    .params
                    .get("frameId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let reason = ev
                    .params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("remove");
                // Notice: when reason == "swap", Chrome is transitioning the frame into an OOPIF process, NOT removing it!
                if !fid.is_empty() && reason == "remove" {
                    if let Ok(mut ft) = self.frames.lock() {
                        if let Some(rec) = ft.by_cdp_id.get_mut(fid) {
                            rec.detached = true;
                        }
                    }
                }
            }
            "Page.frameNavigated" => {
                if let Some(frame) = ev.params.get("frame") {
                    let fid = frame.get("id").and_then(Value::as_str).unwrap_or("");
                    let pid = frame
                        .get("parentId")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    let name = frame
                        .get("name")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    let u = frame.get("url").and_then(Value::as_str).unwrap_or("");
                    let frag = frame
                        .get("urlFragment")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let full_url = format!("{u}{frag}");
                    let loader_id = frame
                        .get("loaderId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let is_main = pid.is_none() && ev_sid == &self.main_session_id;
                    if !fid.is_empty() {
                        if let Ok(mut ft) = self.frames.lock() {
                            if is_main {
                                ft.main_loader_id = loader_id;
                                // Detach previous child frames belonging to old main document
                                let main_id = fid.to_string();
                                for (k, rec) in ft.by_cdp_id.iter_mut() {
                                    if k != &main_id {
                                        rec.detached = true;
                                    }
                                }
                            }
                            ft.upsert_frame(
                                fid,
                                pid,
                                ev_sid,
                                name,
                                Some(full_url.clone()),
                                is_main,
                            );
                        }
                        if is_main {
                            if let Ok(mut guard) = self.url.lock() {
                                *guard = full_url;
                            }
                        }
                        (cbs.on_navigated)();
                        self.nav_notify.notify_waiters();
                    }
                }
            }
            "Page.navigatedWithinDocument" => {
                let fid = ev
                    .params
                    .get("frameId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let u = ev.params.get("url").and_then(Value::as_str).unwrap_or("");
                let mut is_main = false;
                if let Ok(mut ft) = self.frames.lock() {
                    if fid == ft.main_cdp_frame_id {
                        is_main = true;
                    }
                    if let Some(rec) = ft.by_cdp_id.get_mut(fid) {
                        rec.url = u.to_string();
                    }
                }
                if is_main && !u.is_empty() {
                    if let Ok(mut guard) = self.url.lock() {
                        *guard = u.to_string();
                    }
                }
                (cbs.on_navigated)();
                self.nav_notify.notify_waiters();
            }
            "Page.lifecycleEvent" => {
                let name = ev.params.get("name").and_then(Value::as_str).unwrap_or("");
                let lid = ev
                    .params
                    .get("loaderId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match name {
                    "firstContentfulPaint"
                    | "firstMeaningfulPaint"
                    | "firstPaint"
                    | "networkAlmostIdle" => {
                        self.last_paint_ms
                            .store(cdp_now_epoch_ms(), Ordering::Relaxed);
                    }
                    "DOMContentLoaded" | "load" => {
                        self.last_dom_ready_ms
                            .store(cdp_now_epoch_ms(), Ordering::Relaxed);
                        if !lid.is_empty() {
                            if let Ok(mut ft) = self.frames.lock() {
                                ft.dom_content_loaded_loaders.insert(lid.to_string());
                            }
                        }
                        self.nav_notify.notify_waiters();
                    }
                    _ => {}
                }
            }
            "Page.domContentEventFired" | "Page.loadEventFired" => {
                self.last_dom_ready_ms
                    .store(cdp_now_epoch_ms(), Ordering::Relaxed);
                if let Ok(mut ft) = self.frames.lock() {
                    if !ft.main_loader_id.is_empty() {
                        let lid = ft.main_loader_id.clone();
                        ft.dom_content_loaded_loaders.insert(lid);
                    }
                }
                self.nav_notify.notify_waiters();
            }
            "Page.javascriptDialogOpening" => {
                let dtype = ev
                    .params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("alert")
                    .to_string();
                let message = ev
                    .params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let default_prompt = ev
                    .params
                    .get("defaultPrompt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Ok(mut dg) = self.dialog.lock() {
                    *dg = Some(JsDialogInfo {
                        dialog_type: dtype,
                        message,
                        default_prompt,
                    });
                }
                self.dialog_notify.notify_waiters();
            }
            "Page.javascriptDialogClosed" => {
                if let Ok(mut dg) = self.dialog.lock() {
                    *dg = None;
                }
                self.dialog_notify.notify_waiters();
            }
            "Runtime.bindingCalled" => {
                if ev.params.get("name").and_then(Value::as_str) == Some("__agyVis") {
                    let vis = ev.params.get("payload").and_then(Value::as_str) == Some("visible");
                    (cbs.on_visibility)(vis);
                }
            }
            "Input.dragIntercepted" => {
                if let Some(data) = ev.params.get("data") {
                    if let Ok(mut dg) = self.drag_intercept_data.lock() {
                        *dg = Some(data.clone());
                    }
                    self.drag_notify.notify_waiters();
                }
            }
            "Inspector.targetCrashed" => {
                self.crashed.store(true, Ordering::SeqCst);
                (cbs.on_crashed)();
            }
            _ => {}
        }

        false
    }

    async fn install_visibility_watcher(&self) {
        let sid = self.main_session_id.as_str();
        let _ = self
            .conn
            .send(
                Some(sid),
                "Runtime.addBinding",
                json!({
                    "name": "__agyVis",
                    "executionContextName": VISIBILITY_WORLD_NAME
                }),
                3000,
            )
            .await;
        let _ = self
            .conn
            .send(
                Some(sid),
                "Page.addScriptToEvaluateOnNewDocument",
                json!({
                    "source": VISIBILITY_HOOK_SOURCE,
                    "worldName": VISIBILITY_WORLD_NAME
                }),
                3000,
            )
            .await;

        let main_fid = self.main_cdp_frame_id();
        if !main_fid.is_empty() {
            if let Ok(world) = self
                .conn
                .send(
                    Some(sid),
                    "Page.createIsolatedWorld",
                    json!({
                        "frameId": main_fid,
                        "worldName": VISIBILITY_WORLD_NAME
                    }),
                    3000,
                )
                .await
            {
                if let Some(ctx_id) = world.get("executionContextId").and_then(Value::as_i64) {
                    let _ = self
                        .conn
                        .send(
                            Some(sid),
                            "Runtime.evaluate",
                            json!({
                                "expression": VISIBILITY_HOOK_SOURCE,
                                "contextId": ctx_id
                            }),
                            3000,
                        )
                        .await;
                }
            }
        }
    }

    pub async fn refresh_frame_tree(&self) {
        if self.is_closed() {
            return;
        }
        if let Ok(res) = self
            .conn
            .send(
                Some(&self.main_session_id),
                "Page.getFrameTree",
                json!({}),
                4000,
            )
            .await
        {
            if let Some(ft_val) = res.get("frameTree") {
                let mut main_url: Option<String> = None;
                if let Some(u) = ft_val
                    .get("frame")
                    .and_then(|f| f.get("url"))
                    .and_then(Value::as_str)
                {
                    if !u.is_empty() {
                        let frag = ft_val
                            .get("frame")
                            .and_then(|f| f.get("urlFragment"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        main_url = Some(format!("{u}{frag}"));
                    }
                }
                if let Ok(mut ft) = self.frames.lock() {
                    ft.ingest_frame_tree_json(ft_val, &self.main_session_id, true);
                }
                if let Some(u) = main_url {
                    if let Ok(mut guard) = self.url.lock() {
                        *guard = u;
                    }
                }
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || !self.conn.is_connected()
    }

    pub fn url(&self) -> String {
        self.url
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| String::new())
    }

    pub async fn title(&self) -> String {
        if self.is_closed() || self.has_dialog() {
            return String::new();
        }
        self.eval_main_json("document.title || ''", 2500)
            .await
            .ok()
            .and_then(|v| v.as_str().map(ToString::to_string))
            .unwrap_or_default()
    }

    pub fn has_dialog(&self) -> bool {
        self.dialog.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    pub fn get_dialog(&self) -> Option<JsDialogInfo> {
        self.dialog.lock().ok().and_then(|g| g.clone())
    }

    pub fn main_cdp_frame_id(&self) -> String {
        self.frames
            .lock()
            .map(|ft| ft.main_cdp_frame_id.clone())
            .unwrap_or_default()
    }

    pub fn list_frames(&self) -> (Vec<FrameRecord>, usize) {
        let Ok(ft) = self.frames.lock() else {
            return (Vec::new(), 0);
        };
        let active: Vec<FrameRecord> = ft
            .ordered_cdp_ids
            .iter()
            .filter_map(|cid| ft.by_cdp_id.get(cid))
            .filter(|r| !r.detached)
            .cloned()
            .collect();
        let total = active.len();
        let bounded_list = active.into_iter().take(80).collect();
        (bounded_list, total)
    }

    pub async fn resolve_frame_record(&self, agy_frame_id: Option<&str>) -> AgyResult<FrameRecord> {
        let lookup = || -> Option<FrameRecord> {
            let ft = self.frames.lock().ok()?;
            match agy_frame_id {
                None => ft.by_cdp_id.get(&ft.main_cdp_frame_id).cloned(),
                Some(agy_id) => {
                    let cdp_id = ft.agy_to_cdp.get(agy_id)?;
                    let rec = ft.by_cdp_id.get(cdp_id)?;
                    if rec.detached {
                        None
                    } else {
                        Some(rec.clone())
                    }
                }
            }
        };

        if let Some(mut rec) = lookup() {
            if rec.default_context_id.is_none() {
                // Wait briefly for OOPIF or newly-navigated frame to report its default executionContextId
                let deadline = Instant::now() + Duration::from_millis(600);
                while Instant::now() < deadline && rec.default_context_id.is_none() {
                    let notified = self.nav_notify.notified();
                    if let Some(updated) = lookup() {
                        rec = updated;
                        if rec.default_context_id.is_some() {
                            break;
                        }
                    }
                    let _ = tokio::time::timeout(Duration::from_millis(40), notified).await;
                    if let Some(updated) = lookup() {
                        rec = updated;
                    }
                }
            }
            return Ok(rec);
        }

        self.refresh_frame_tree().await;
        if let Some(rec) = lookup() {
            return Ok(rec);
        }

        if agy_frame_id.is_some() {
            Err(AgyError::new(
                "FRAME_NOT_OWNED",
                "frame_id does not belong to this tab or has detached.",
            ))
        } else {
            Err(AgyError::new(
                "BROWSER_ERROR",
                "Main frame is not initialized.",
            ))
        }
    }

    /// Computes a frame's content-box offset `(offset_x, offset_y, width, height)` in top-level main-frame CSS pixels
    /// using `DOM.getFrameOwner` + `DOM.getBoxModel` up the parent chain.
    pub async fn frame_viewport_box(&self, cdp_frame_id: &str) -> Option<RectBox> {
        let mut cur_id = cdp_frame_id.to_string();
        let mut total_x = 0.0_f64;
        let mut total_y = 0.0_f64;
        let mut leaf_w = 0.0_f64;
        let mut leaf_h = 0.0_f64;
        let mut is_first = true;

        for _ in 0..8 {
            let (is_main, parent_id_opt) = {
                let ft = self.frames.lock().ok()?;
                let rec = ft.by_cdp_id.get(&cur_id)?;
                if rec.detached {
                    return None;
                }
                (rec.is_main, rec.parent_cdp_id.clone())
            };
            if is_main {
                break;
            }
            let parent_id = parent_id_opt?;
            let parent_sid = {
                let ft = self.frames.lock().ok()?;
                ft.by_cdp_id.get(&parent_id)?.cdp_session_id.clone()
            };

            let owner = self
                .conn
                .send(
                    Some(&parent_sid),
                    "DOM.getFrameOwner",
                    json!({ "frameId": cur_id }),
                    2500,
                )
                .await
                .ok()?;
            let backend_node_id = owner.get("backendNodeId").and_then(Value::as_i64)?;
            let box_res = self
                .conn
                .send(
                    Some(&parent_sid),
                    "DOM.getBoxModel",
                    json!({ "backendNodeId": backend_node_id }),
                    2500,
                )
                .await
                .ok()?;
            let content = box_res
                .get("model")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)?;
            if content.len() < 8 {
                return None;
            }
            let x0 = content[0].as_f64()?;
            let y0 = content[1].as_f64()?;
            let x2 = content[4].as_f64()?;
            let y2 = content[5].as_f64()?;
            total_x += x0;
            total_y += y0;
            if is_first {
                leaf_w = (x2 - x0).max(0.0);
                leaf_h = (y2 - y0).max(0.0);
                is_first = false;
            }
            cur_id = parent_id;
        }

        Some(RectBox {
            x: total_x,
            y: total_y,
            width: leaf_w,
            height: leaf_h,
        })
    }

    pub async fn bring_to_front(&self) -> AgyResult<()> {
        let _ = self
            .conn
            .send(
                Some(&self.main_session_id),
                "Page.bringToFront",
                json!({}),
                4000,
            )
            .await?;
        Ok(())
    }

    pub async fn close_page(&self) -> AgyResult<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let res = self
            .conn
            .send(
                None,
                "Target.closeTarget",
                json!({ "targetId": self.target_id }),
                5000,
            )
            .await;
        self.closed.store(true, Ordering::SeqCst);
        self.close_notify.notify_waiters();
        self.nav_notify.notify_waiters();
        self.dialog_notify.notify_waiters();
        let _ = res?;
        Ok(())
    }

    pub async fn goto(&self, url: &str, timeout_ms: u64) -> AgyResult<()> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let nav_res = self
            .conn
            .send(
                Some(&self.main_session_id),
                "Page.navigate",
                json!({ "url": url }),
                timeout_ms,
            )
            .await?;

        if nav_res
            .get("isDownload")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(AgyError::new(
                "NAVIGATION_FAILED",
                "Navigation triggered a download.",
            ));
        }
        if let Some(err_txt) = nav_res
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Err(AgyError::new(
                "NAVIGATION_FAILED",
                format!("Navigation failed: {err_txt}"),
            ));
        }

        let loader_id = nav_res
            .get("loaderId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !loader_id.is_empty() {
            self.wait_for_loader_dom_content_loaded(&loader_id, deadline)
                .await?;
        }

        if let Ok(mut g) = self.url.lock() {
            if g.is_empty() || url == "about:blank" {
                *g = url.to_string();
            }
        }
        self.refresh_frame_tree().await;
        self.wait_for_child_frames_ready(deadline).await;
        Ok(())
    }

    pub async fn go_back(&self, timeout_ms: u64) -> AgyResult<()> {
        self.navigate_history(-1, timeout_ms).await
    }

    pub async fn go_forward(&self, timeout_ms: u64) -> AgyResult<()> {
        self.navigate_history(1, timeout_ms).await
    }

    async fn navigate_history(&self, delta: i64, timeout_ms: u64) -> AgyResult<()> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let hist = self
            .conn
            .send(
                Some(&self.main_session_id),
                "Page.getNavigationHistory",
                json!({}),
                timeout_ms,
            )
            .await?;
        let cur_idx = hist
            .get("currentIndex")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let entries = hist
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let next_idx = cur_idx + delta;
        if next_idx < 0 || (next_idx as usize) >= entries.len() {
            return Ok(());
        }
        let Some(entry_id) = entries[next_idx as usize].get("id").and_then(Value::as_i64) else {
            return Ok(());
        };
        let prev_loader = self
            .frames
            .lock()
            .map(|ft| ft.main_loader_id.clone())
            .unwrap_or_default();
        let prev_url = self.url();

        self.conn
            .send(
                Some(&self.main_session_id),
                "Page.navigateToHistoryEntry",
                json!({ "entryId": entry_id }),
                timeout_ms,
            )
            .await?;

        self.wait_for_navigation_change(&prev_loader, &prev_url, deadline)
            .await?;
        self.refresh_frame_tree().await;
        self.wait_for_child_frames_ready(deadline).await;
        Ok(())
    }

    pub async fn reload(&self, timeout_ms: u64) -> AgyResult<()> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let prev_loader = self
            .frames
            .lock()
            .map(|ft| ft.main_loader_id.clone())
            .unwrap_or_default();
        self.conn
            .send(
                Some(&self.main_session_id),
                "Page.reload",
                json!({}),
                timeout_ms,
            )
            .await?;
        self.wait_for_navigation_change(&prev_loader, "", deadline)
            .await?;
        self.refresh_frame_tree().await;
        self.wait_for_child_frames_ready(deadline).await;
        Ok(())
    }

    async fn wait_for_loader_dom_content_loaded(
        &self,
        loader_id: &str,
        deadline: Instant,
    ) -> AgyResult<()> {
        while Instant::now() < deadline {
            if self.is_closed() {
                return Err(AgyError::new("TAB_CLOSED", "Tab closed during navigation."));
            }
            let (committed, dcl) = self
                .frames
                .lock()
                .map(|ft| {
                    (
                        ft.main_loader_id == loader_id,
                        ft.dom_content_loaded_loaders.contains(loader_id),
                    )
                })
                .unwrap_or((false, false));
            if dcl {
                return Ok(());
            }
            if committed {
                if let Ok(rs) = self.eval_main_json("document.readyState", 400).await {
                    if matches!(rs.as_str(), Some("interactive" | "complete")) {
                        return Ok(());
                    }
                }
            }
            let notified = self.nav_notify.notified();
            let rem = deadline.saturating_duration_since(Instant::now());
            let step = rem.min(Duration::from_millis(45));
            if step.is_zero() {
                break;
            }
            let _ = tokio::time::timeout(step, notified).await;
        }
        Err(AgyError::new(
            "BROWSER_TIMEOUT",
            "Navigation timed out before DOMContentLoaded.",
        ))
    }

    async fn wait_for_navigation_change(
        &self,
        prev_loader: &str,
        prev_url: &str,
        deadline: Instant,
    ) -> AgyResult<()> {
        let mut new_loader = String::new();
        while Instant::now() < deadline {
            if self.is_closed() {
                return Err(AgyError::new("TAB_CLOSED", "Tab closed during navigation."));
            }
            let cur_loader = self
                .frames
                .lock()
                .map(|ft| ft.main_loader_id.clone())
                .unwrap_or_default();
            if !cur_loader.is_empty() && cur_loader != prev_loader {
                new_loader = cur_loader;
                break;
            }
            if !prev_url.is_empty() && self.url() != prev_url {
                return Ok(());
            }
            let notified = self.nav_notify.notified();
            let rem = deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(rem.min(Duration::from_millis(45)), notified).await;
        }
        if !new_loader.is_empty() {
            return self
                .wait_for_loader_dom_content_loaded(&new_loader, deadline)
                .await;
        }
        Err(AgyError::new(
            "BROWSER_TIMEOUT",
            "History/reload navigation timed out.",
        ))
    }

    async fn wait_for_child_frames_ready(&self, outer_deadline: Instant) {
        let cap = Instant::now() + Duration::from_millis(400);
        let deadline = outer_deadline.min(cap);
        while Instant::now() < deadline {
            self.refresh_frame_tree().await;
            let (frames, _) = self.list_frames();
            let children: Vec<&FrameRecord> = frames.iter().filter(|f| !f.is_main).collect();
            if children.is_empty() {
                return;
            }
            let all_ready = children
                .iter()
                .all(|c| c.default_context_id.is_some() && !c.url.is_empty());
            if all_ready {
                return;
            }
            let notified = self.nav_notify.notified();
            let _ = tokio::time::timeout(Duration::from_millis(35), notified).await;
        }
    }

    /// Evaluates a JS expression in the main frame's default execution context returning JSON by value.
    pub async fn eval_main_json(&self, expression: &str, timeout_ms: u64) -> AgyResult<Value> {
        let main_rec = self.resolve_frame_record(None).await?;
        self.eval_in_frame_json(&main_rec, expression, false, timeout_ms)
            .await
    }

    async fn eval_runtime_with_wake_retry(
        &self,
        cdp_session_id: &str,
        params: Value,
        timeout_ms: u64,
    ) -> AgyResult<Value> {
        match self
            .conn
            .send(Some(cdp_session_id), "Runtime.evaluate", params.clone(), timeout_ms)
            .await
        {
            Ok(v) => Ok(v),
            Err(err) if err.code == "BROWSER_TIMEOUT" => {
                let _ = self
                    .conn
                    .send(
                        Some(cdp_session_id),
                        "Page.setWebLifecycleState",
                        json!({ "state": "active" }),
                        1200,
                    )
                    .await;
                let _ = self
                    .conn
                    .send(
                        Some(cdp_session_id),
                        "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": true }),
                        1200,
                    )
                    .await;
                self.conn
                    .send(
                        Some(cdp_session_id),
                        "Runtime.evaluate",
                        params,
                        timeout_ms.min(3000),
                    )
                    .await
            }
            Err(err) => Err(err),
        }
    }

    /// Evaluates a JS expression in a specific `FrameRecord` returning JSON by value.
    pub async fn eval_in_frame_json(
        &self,
        frame: &FrameRecord,
        expression: &str,
        await_promise: bool,
        timeout_ms: u64,
    ) -> AgyResult<Value> {
        let mut params = json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": await_promise
        });
        if let Some(cid) = frame.default_context_id {
            params["contextId"] = json!(cid);
        }
        let res = self
            .eval_runtime_with_wake_retry(&frame.cdp_session_id, params, timeout_ms)
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let txt = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(Value::as_str)
                .or_else(|| exc.get("text").and_then(Value::as_str))
                .unwrap_or("JavaScript evaluation threw an exception");
            return Err(AgyError::new("BROWSER_ERROR", txt.to_string()));
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Evaluates an expression returning a remote `objectId` handle in `object_group`.
    pub async fn eval_in_frame_handle(
        &self,
        frame: &FrameRecord,
        expression: &str,
        object_group: &str,
        timeout_ms: u64,
    ) -> AgyResult<String> {
        let mut params = json!({
            "expression": expression,
            "returnByValue": false,
            "objectGroup": object_group
        });
        if let Some(cid) = frame.default_context_id {
            params["contextId"] = json!(cid);
        }
        let res = self
            .eval_runtime_with_wake_retry(&frame.cdp_session_id, params, timeout_ms)
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let txt = exc
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("Evaluate handle failed");
            return Err(AgyError::new("BROWSER_ERROR", txt.to_string()));
        }
        res.get("result")
            .and_then(|r| r.get("objectId"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| AgyError::new("BROWSER_ERROR", "Missing objectId from Runtime.evaluate"))
    }

    /// Calls `functionDeclaration` on `globalThis` inside `frame` with 1 JSON argument `arg`,
    /// returning either JSON by value or an `objectId` in `object_group`.
    #[allow(clippy::too_many_arguments)]
    pub async fn call_in_frame(
        &self,
        frame: &FrameRecord,
        function_declaration: &str,
        arg: &Value,
        return_by_value: bool,
        await_promise: bool,
        object_group: Option<&str>,
        timeout_ms: u64,
    ) -> AgyResult<Value> {
        let global_obj_id = self
            .eval_in_frame_handle(frame, "globalThis", "agy-tmp", timeout_ms.clamp(3000, 10000))
            .await?;
        let outcome = self
            .call_on_object_raw(
                &frame.cdp_session_id,
                &global_obj_id,
                function_declaration,
                Some(arg),
                return_by_value,
                await_promise,
                object_group,
                timeout_ms,
            )
            .await;
        let _ = self
            .release_object(&frame.cdp_session_id, &global_obj_id)
            .await;
        outcome
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Direct mapping to CDP Runtime.callFunctionOn fields"
    )]
    pub async fn call_on_object_raw(
        &self,
        cdp_session_id: &str,
        object_id: &str,
        function_declaration: &str,
        arg: Option<&Value>,
        return_by_value: bool,
        await_promise: bool,
        object_group: Option<&str>,
        timeout_ms: u64,
    ) -> AgyResult<Value> {
        let mut params = json!({
            "objectId": object_id,
            "functionDeclaration": function_declaration,
            "returnByValue": return_by_value,
            "awaitPromise": await_promise,
            "userGesture": true
        });
        if let Some(a) = arg {
            params["arguments"] = json!([{ "value": a }]);
        }
        if let Some(grp) = object_group {
            params["objectGroup"] = Value::String(grp.to_string());
        }
        let res = self
            .conn
            .send(
                Some(cdp_session_id),
                "Runtime.callFunctionOn",
                params,
                timeout_ms,
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let txt = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(Value::as_str)
                .or_else(|| exc.get("text").and_then(Value::as_str))
                .unwrap_or("callFunctionOn failed");
            return Err(AgyError::new("BROWSER_ERROR", txt.to_string()));
        }
        Ok(res.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn call_on_handle_json(
        &self,
        handle: &RemoteElementHandle,
        function_declaration: &str,
        arg: Option<&Value>,
        await_promise: bool,
        timeout_ms: u64,
    ) -> AgyResult<Value> {
        let remote = self
            .call_on_object_raw(
                &handle.cdp_session_id,
                &handle.object_id,
                function_declaration,
                arg,
                true,
                await_promise,
                None,
                timeout_ms,
            )
            .await?;
        Ok(remote.get("value").cloned().unwrap_or(Value::Null))
    }

    pub async fn element_info(
        &self,
        handle: &RemoteElementHandle,
    ) -> AgyResult<Option<ElementInfo>> {
        let val = self
            .call_on_handle_json(handle, ELEMENT_INFO_FN, None, false, 3500)
            .await?;
        if val.is_null() {
            return Ok(None);
        }
        let parsed: ElementInfo = serde_json::from_value(val)
            .map_err(|e| AgyError::new("BROWSER_ERROR", format!("Malformed ElementInfo: {e}")))?;
        Ok(Some(parsed))
    }

    /// Unpacks a JS Array remote `objectId` into individual `RemoteElementHandle`s.
    pub async fn unpack_element_array(
        &self,
        frame: &FrameRecord,
        array_object_id: &str,
    ) -> AgyResult<Vec<RemoteElementHandle>> {
        let props_res = self
            .conn
            .send(
                Some(&frame.cdp_session_id),
                "Runtime.getProperties",
                json!({
                    "objectId": array_object_id,
                    "ownProperties": true
                }),
                4000,
            )
            .await?;
        let mut indexed: Vec<(usize, String)> = Vec::new();
        if let Some(arr) = props_res.get("result").and_then(Value::as_array) {
            for prop in arr {
                if !prop
                    .get("enumerable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    continue;
                }
                let Some(name) = prop.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(idx) = name.parse::<usize>() else {
                    continue;
                };
                let Some(val) = prop.get("value") else {
                    continue;
                };
                let is_node = val.get("subtype").and_then(Value::as_str) == Some("node");
                if let Some(oid) = val.get("objectId").and_then(Value::as_str) {
                    if is_node {
                        indexed.push((idx, oid.to_string()));
                    } else {
                        let _ = self.release_object(&frame.cdp_session_id, oid).await;
                    }
                }
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed
            .into_iter()
            .map(|(_, object_id)| RemoteElementHandle {
                cdp_session_id: frame.cdp_session_id.clone(),
                cdp_frame_id: frame.cdp_frame_id.clone(),
                agy_frame_id: frame.agy_frame_id.clone(),
                object_id,
            })
            .collect())
    }

    pub async fn release_object(&self, cdp_session_id: &str, object_id: &str) {
        if self.conn.is_connected() && !object_id.is_empty() && !self.has_dialog() {
            let conn = Arc::clone(&self.conn);
            let sid = cdp_session_id.to_string();
            let oid = object_id.to_string();
            tokio::spawn(async move {
                let _ = conn
                    .send(
                        Some(&sid),
                        "Runtime.releaseObject",
                        json!({ "objectId": oid }),
                        1200,
                    )
                    .await;
            });
        }
    }

    pub async fn release_handle(&self, handle: &RemoteElementHandle) {
        self.release_object(&handle.cdp_session_id, &handle.object_id)
            .await;
    }

    pub async fn release_ref_group(&self) {
        if !self.conn.is_connected() {
            return;
        }
        let sids: Vec<String> = {
            let mut v = vec![self.main_session_id.clone()];
            if let Ok(ft) = self.frames.lock() {
                v.extend(ft.child_sessions.iter().cloned());
            }
            v
        };
        for sid in sids {
            let _ = self
                .conn
                .send(
                    Some(&sid),
                    "Runtime.releaseObjectGroup",
                    json!({ "objectGroup": "agy-refs" }),
                    1500,
                )
                .await;
        }
    }

    pub(crate) async fn scroll_into_view_if_needed(
        &self,
        handle: &RemoteElementHandle,
        timeout_ms: u64,
    ) {
        let _ = self
            .conn
            .send(
                Some(&handle.cdp_session_id),
                "DOM.scrollIntoViewIfNeeded",
                json!({ "objectId": handle.object_id }),
                timeout_ms.min(1200),
            )
            .await;
    }

    pub async fn scroll_into_view_and_box(
        &self,
        handle: &RemoteElementHandle,
        timeout_ms: u64,
    ) -> AgyResult<Option<RectBox>> {
        self.scroll_into_view_if_needed(handle, timeout_ms).await;
        let val = self
            .call_on_handle_json(
                handle,
                SCROLL_INTO_VIEW_FN,
                None,
                false,
                timeout_ms.min(1500),
            )
            .await?;
        if val.is_null() {
            return Ok(None);
        }
        let mut rect: RectBox = serde_json::from_value(val).ok().unwrap_or(RectBox {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        });
        // Short layout-stability check (0.5px tolerance, 180ms cap) prevents misclicks during smooth scroll.
        let settle_deadline = Instant::now() + Duration::from_millis(180);
        loop {
            // Recheck layout at paint time, with a timer for occluded tabs.
            let Ok(v2) = self
                .call_on_handle_json(
                    handle,
                    r#"function() {
                      return new Promise(resolve => {
                        let frame, timer;
                        const read = () => {
                          clearTimeout(timer);
                          cancelAnimationFrame(frame);
                          if (!this.isConnected) return resolve(null);
                          const r = this.getBoundingClientRect();
                          resolve({ x: r.x, y: r.y, width: r.width, height: r.height });
                        };
                        frame = requestAnimationFrame(read);
                        timer = setTimeout(read, 24);
                      });
                    }"#,
                    None,
                    true,
                    600,
                )
                .await
            else {
                return Ok(None);
            };
            let Ok(next_rect) = serde_json::from_value::<RectBox>(v2) else {
                return Ok(None);
            };
            let moved = (next_rect.x - rect.x).abs() > 0.5
                || (next_rect.y - rect.y).abs() > 0.5
                || (next_rect.width - rect.width).abs() > 0.5
                || (next_rect.height - rect.height).abs() > 0.5;
            rect = next_rect;
            if !moved {
                break;
            }
            if Instant::now() >= settle_deadline {
                return Ok(None);
            }
        }
        if handle.cdp_frame_id != self.main_cdp_frame_id() {
            if let Some(fbox) = self.frame_viewport_box(&handle.cdp_frame_id).await {
                rect.x += fbox.x;
                rect.y += fbox.y;
            }
        }
        Ok(Some(rect))
    }

    /// Epoch timestamp (ms) of the latest CDP paint / networkAlmostIdle lifecycle event.
    pub fn last_paint_ms(&self) -> u64 {
        self.last_paint_ms.load(Ordering::Relaxed)
    }

    /// Epoch timestamp (ms) of the latest CDP DOMContentLoaded / load event.
    pub fn last_dom_ready_ms(&self) -> u64 {
        self.last_dom_ready_ms.load(Ordering::Relaxed)
    }

    /// Captures a PNG screenshot of the tab viewport at `scale: "css"`, matching Playwright `page.screenshot({ scale: 'css' })`.
    pub async fn capture_css_screenshot(&self, timeout_ms: u64) -> AgyResult<Vec<u8>> {
        let metrics = self
            .conn
            .send(
                Some(&self.main_session_id),
                "Page.getLayoutMetrics",
                json!({}),
                timeout_ms,
            )
            .await?;

        let raw_vv = metrics
            .get("visualViewport")
            .or_else(|| metrics.get("cssVisualViewport"));
        let css_vv = metrics.get("cssVisualViewport").or(raw_vv);
        let content_w = metrics
            .get("contentSize")
            .and_then(|c| c.get("width"))
            .and_then(Value::as_f64)
            .unwrap_or(1280.0);
        let css_content_w = metrics
            .get("cssContentSize")
            .and_then(|c| c.get("width"))
            .and_then(Value::as_f64)
            .unwrap_or(content_w);

        let dsf = if self.emulate_isolated_viewport {
            1.0
        } else if css_content_w > 0.0 && content_w > 0.0 {
            (content_w / css_content_w).max(0.25)
        } else {
            1.0
        };

        let page_x = raw_vv
            .and_then(|v| v.get("pageX"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let page_y = raw_vv
            .and_then(|v| v.get("pageY"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let fallback_w = css_vv
            .and_then(|v| v.get("clientWidth"))
            .and_then(Value::as_f64)
            .unwrap_or(1280.0)
            .max(1.0);
        let fallback_h = css_vv
            .and_then(|v| v.get("clientHeight"))
            .and_then(Value::as_f64)
            .unwrap_or(800.0)
            .max(1.0);
        let (vp_w, vp_h) = if self.emulate_isolated_viewport {
            (1280.0, 800.0)
        } else if !self.has_dialog() {
            match self
                .eval_main_json("({ w: window.innerWidth, h: window.innerHeight })", 1200)
                .await
            {
                Ok(v) => {
                    let w = v
                        .get("w")
                        .and_then(Value::as_f64)
                        .filter(|&n| n > 0.0)
                        .unwrap_or(fallback_w);
                    let h = v
                        .get("h")
                        .and_then(Value::as_f64)
                        .filter(|&n| n > 0.0)
                        .unwrap_or(fallback_h);
                    (w, h)
                }
                Err(_) => (fallback_w, fallback_h),
            }
        } else {
            (fallback_w, fallback_h)
        };
        let vv_scale = raw_vv
            .and_then(|v| v.get("scale"))
            .and_then(Value::as_f64)
            .unwrap_or(1.0)
            .max(0.1);

        let clip_scale = vv_scale / dsf;

        let clip_w = (vp_w / vv_scale).ceil().max(1.0);
        let clip_h = (vp_h / vv_scale).ceil().max(1.0);

        // Fast screencast-first PNG path for visible, non-isolated Chrome tabs (avoids compositor stalls).
        if !self.emulate_isolated_viewport && !self.headless && !self.has_dialog() {
            let max_w = (clip_w as u32).clamp(1, 3840);
            let max_h = (clip_h as u32).clamp(1, 2160);
            let mut sc_rx = self.conn.subscribe();
            let started = self
                .conn
                .send(
                    Some(&self.main_session_id),
                    "Page.startScreencast",
                    json!({
                        "format": "png",
                        "maxWidth": max_w,
                        "maxHeight": max_h,
                        "everyNthFrame": 1
                    }),
                    400,
                )
                .await;
            if started.is_ok() {
                let sc_deadline = Instant::now() + Duration::from_millis(320);
                let mut sc_bytes: Option<Vec<u8>> = None;
                let mut ack_sid: Option<Value> = None;
                while Instant::now() < sc_deadline {
                    let rem = sc_deadline.saturating_duration_since(Instant::now());
                    match tokio::time::timeout(rem, sc_rx.recv()).await {
                        Ok(Ok(ev))
                            if ev.method == "Page.screencastFrame"
                                && ev.session_id.as_deref()
                                    == Some(self.main_session_id.as_str()) =>
                        {
                            ack_sid = ev.params.get("sessionId").cloned();
                            if let Some(b64) = ev.params.get("data").and_then(Value::as_str) {
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64)
                                {
                                    if !bytes.is_empty() {
                                        sc_bytes = Some(bytes);
                                    }
                                }
                            }
                            break;
                        }
                        Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                        _ => break,
                    }
                }
                if let Some(sid_val) = ack_sid {
                    let _ = self
                        .conn
                        .send(
                            Some(&self.main_session_id),
                            "Page.screencastFrameAck",
                            json!({ "sessionId": sid_val }),
                            400,
                        )
                        .await;
                }
                let _ = self
                    .conn
                    .send(
                        Some(&self.main_session_id),
                        "Page.stopScreencast",
                        json!({}),
                        400,
                    )
                    .await;
                if let Some(bytes) = sc_bytes {
                    return Ok(bytes);
                }
            }
        }

        let clip = json!({
            "x": page_x,
            "y": page_y,
            "width": clip_w,
            "height": clip_h,
            "scale": clip_scale
        });

        let first_budget = if self.emulate_isolated_viewport {
            timeout_ms
        } else {
            timeout_ms.min(2000)
        };
        let shot = match self
            .conn
            .send(
                Some(&self.main_session_id),
                "Page.captureScreenshot",
                json!({
                    "format": "png",
                    "clip": clip,
                    "captureBeyondViewport": false
                }),
                first_budget,
            )
            .await
        {
            Ok(s) => s,
            Err(_) if !self.is_closed() => {
                // Fallback for background tabs in stock user-launched Chrome without CDPScreenshotNewSurface
                self.conn
                    .send(
                        Some(&self.main_session_id),
                        "Page.captureScreenshot",
                        json!({
                            "format": "png",
                            "clip": clip,
                            "captureBeyondViewport": true
                        }),
                        timeout_ms,
                    )
                    .await?
            }
            Err(e) => return Err(e),
        };

        let b64 = shot
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| AgyError::new("CAPTURE_FAILED", "Missing base64 PNG data from CDP"))?;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| AgyError::new("CAPTURE_FAILED", format!("Invalid base64 PNG: {e}")))
    }

    pub async fn mouse_move(&self, x: f64, y: f64, modifiers_mask: i64) -> AgyResult<()> {
        let _ = self
            .conn
            .send(
                Some(&self.main_session_id),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": x,
                    "y": y,
                    "button": "none",
                    "buttons": 0,
                    "modifiers": modifiers_mask
                }),
                4000,
            )
            .await?;
        Ok(())
    }

    pub async fn mouse_click(
        &self,
        x: f64,
        y: f64,
        button: &str,
        click_count: i64,
        modifiers: &[String],
    ) -> AgyResult<()> {
        let mask = modifiers_to_mask(modifiers);
        let btn_mask = button_to_mask(button);

        for m in modifiers {
            self.key_down_single(m, mask).await?;
        }

        let res = async {
            self.mouse_move(x, y, mask).await?;
            for c in 1..=click_count.max(1) {
                self.conn
                    .send(
                        Some(&self.main_session_id),
                        "Input.dispatchMouseEvent",
                        json!({
                            "type": "mousePressed",
                            "x": x,
                            "y": y,
                            "button": button,
                            "buttons": btn_mask,
                            "clickCount": c,
                            "modifiers": mask,
                            "force": 0.5
                        }),
                        5000,
                    )
                    .await?;
                self.conn
                    .send(
                        Some(&self.main_session_id),
                        "Input.dispatchMouseEvent",
                        json!({
                            "type": "mouseReleased",
                            "x": x,
                            "y": y,
                            "button": button,
                            "buttons": 0,
                            "clickCount": c,
                            "modifiers": mask
                        }),
                        5000,
                    )
                    .await?;
            }
            Ok(())
        }
        .await;

        for m in modifiers.iter().rev() {
            let _ = self.key_up_single(m, 0).await;
        }
        res
    }

    pub async fn mouse_wheel(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> AgyResult<()> {
        self.mouse_move(x, y, 0).await?;
        let _ = self
            .conn
            .send(
                Some(&self.main_session_id),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "deltaX": delta_x,
                    "deltaY": delta_y,
                    "modifiers": 0
                }),
                4000,
            )
            .await?;
        Ok(())
    }

    /// Performs a 12-step mouse drag from `(x0, y0)` to `(x1, y1)` supporting BOTH HTML5 `draggable="true"`
    /// (`Input.setInterceptDrags` + `Input.dragIntercepted` + `Input.dispatchDragEvent`) AND raw pointer dragging!
    pub async fn mouse_drag<F, Fut>(
        &self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        mut on_step: F,
    ) -> AgyResult<()>
    where
        F: FnMut(f64, f64) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let sid = self.main_session_id.as_str();
        if let Ok(mut dg) = self.drag_intercept_data.lock() {
            *dg = None;
        }

        self.mouse_move(x0, y0, 0).await?;
        self.conn
            .send(
                Some(sid),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": x0,
                    "y": y0,
                    "button": "left",
                    "buttons": 1,
                    "clickCount": 1,
                    "force": 0.5
                }),
                4000,
            )
            .await?;

        let steps = 12usize;
        let first_x = x0 + (x1 - x0) / (steps as f64);
        let first_y = y0 + (y1 - y0) / (steps as f64);

        let _ = self
            .conn
            .send(
                Some(sid),
                "Input.setInterceptDrags",
                json!({ "enabled": true }),
                2000,
            )
            .await;

        let notified = self.drag_notify.notified();
        let move_res = self
            .conn
            .send(
                Some(sid),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": first_x,
                    "y": first_y,
                    "button": "left",
                    "buttons": 1,
                    "force": 0.5
                }),
                4000,
            )
            .await;

        // Allow microtask/event-loop turn for HTML5 dragstart -> Input.dragIntercepted
        let _ = tokio::time::timeout(Duration::from_millis(35), notified).await;
        let _ = self
            .conn
            .send(
                Some(sid),
                "Input.setInterceptDrags",
                json!({ "enabled": false }),
                2000,
            )
            .await;

        if let Err(e) = move_res {
            let _ = self
                .conn
                .send(
                    Some(sid),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseReleased",
                        "x": first_x,
                        "y": first_y,
                        "button": "left",
                        "buttons": 0,
                        "clickCount": 1
                    }),
                    2000,
                )
                .await;
            return Err(e);
        }

        on_step(first_x, first_y).await;

        let drag_data = self
            .drag_intercept_data
            .lock()
            .ok()
            .and_then(|mut g| g.take());

        if let Some(data) = drag_data {
            // HTML5 Drag & Drop protocol
            let _ = self
                .conn
                .send(
                    Some(sid),
                    "Input.dispatchDragEvent",
                    json!({
                        "type": "dragEnter",
                        "x": first_x,
                        "y": first_y,
                        "data": data,
                        "modifiers": 0
                    }),
                    4000,
                )
                .await?;
            for s in 2..=steps {
                let cx = x0 + (x1 - x0) * (s as f64) / (steps as f64);
                let cy = y0 + (y1 - y0) * (s as f64) / (steps as f64);
                self.conn
                    .send(
                        Some(sid),
                        "Input.dispatchDragEvent",
                        json!({
                            "type": "dragOver",
                            "x": cx,
                            "y": cy,
                            "data": data,
                            "modifiers": 0
                        }),
                        4000,
                    )
                    .await?;
                on_step(cx, cy).await;
            }
            self.conn
                .send(
                    Some(sid),
                    "Input.dispatchDragEvent",
                    json!({
                        "type": "drop",
                        "x": x1,
                        "y": y1,
                        "data": data,
                        "modifiers": 0
                    }),
                    4000,
                )
                .await?;
        } else {
            // Standard pointer drag
            let drag_res = async {
                for s in 2..=steps {
                    let cx = x0 + (x1 - x0) * (s as f64) / (steps as f64);
                    let cy = y0 + (y1 - y0) * (s as f64) / (steps as f64);
                    self.conn
                        .send(
                            Some(sid),
                            "Input.dispatchMouseEvent",
                            json!({
                                "type": "mouseMoved",
                                "x": cx,
                                "y": cy,
                                "button": "left",
                                "buttons": 1,
                                "force": 0.5
                            }),
                            4000,
                        )
                        .await?;
                    on_step(cx, cy).await;
                }
                Ok(())
            }
            .await;

            let _ = self
                .conn
                .send(
                    Some(sid),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseReleased",
                        "x": x1,
                        "y": y1,
                        "button": "left",
                        "buttons": 0,
                        "clickCount": 1
                    }),
                    3000,
                )
                .await;
            drag_res?;
        }

        Ok(())
    }

    pub async fn insert_text_on_session(&self, cdp_session_id: &str, text: &str) -> AgyResult<()> {
        let _ = self
            .conn
            .send(
                Some(cdp_session_id),
                "Input.insertText",
                json!({ "text": text }),
                4000,
            )
            .await?;
        Ok(())
    }

    pub async fn press_chord_on_session(&self, cdp_session_id: &str, chord: &str) -> AgyResult<()> {
        let parts: Vec<&str> = chord.split('+').map(normalize_key_part).collect();
        if parts.is_empty() {
            return Ok(());
        }
        let mods = &parts[..parts.len() - 1];
        let main_key = parts[parts.len() - 1];

        let mut held_mask = 0i64;
        for m in mods {
            held_mask |= single_modifier_bit(m);
            self.key_down_on_session(cdp_session_id, m, held_mask, false)
                .await?;
        }

        let has_cmd_mod = (held_mask & (1 | 2 | 4)) != 0; // Alt, Control, or Meta
        let shift_held = (held_mask & 8) != 0;
        let res = async {
            self.key_down_with_shift(
                cdp_session_id,
                main_key,
                held_mask,
                shift_held,
                !has_cmd_mod,
            )
            .await?;
            self.key_up_with_shift(cdp_session_id, main_key, held_mask, shift_held)
                .await
        }
        .await;

        for m in mods.iter().rev() {
            held_mask &= !single_modifier_bit(m);
            let _ = self.key_up_on_session(cdp_session_id, m, held_mask).await;
        }
        res
    }

    pub async fn type_text_keys_on_session(
        &self,
        cdp_session_id: &str,
        text: &str,
    ) -> AgyResult<()> {
        for ch in text.chars() {
            let s = ch.to_string();
            if let Some(def) = lookup_key_def(&s, false) {
                let shift_mask = if ch.is_ascii_uppercase()
                    || matches!(
                        ch,
                        '!' | '@'
                            | '#'
                            | '$'
                            | '%'
                            | '^'
                            | '&'
                            | '*'
                            | '('
                            | ')'
                            | '_'
                            | '+'
                            | '{'
                            | '}'
                            | '|'
                            | ':'
                            | '"'
                            | '<'
                            | '>'
                            | '?'
                            | '~'
                    ) {
                    8
                } else {
                    0
                };
                self.conn
                    .send(
                        Some(cdp_session_id),
                        "Input.dispatchKeyEvent",
                        json!({
                            "type": "keyDown",
                            "modifiers": shift_mask,
                            "windowsVirtualKeyCode": def.vk,
                            "code": def.code,
                            "key": s,
                            "text": s,
                            "unmodifiedText": s
                        }),
                        3000,
                    )
                    .await?;
                self.conn
                    .send(
                        Some(cdp_session_id),
                        "Input.dispatchKeyEvent",
                        json!({
                            "type": "keyUp",
                            "modifiers": 0,
                            "windowsVirtualKeyCode": def.vk,
                            "code": def.code,
                            "key": s
                        }),
                        3000,
                    )
                    .await?;
            } else {
                // Non-ASCII character (e.g. Vietnamese / Emoji): use Input.insertText
                self.insert_text_on_session(cdp_session_id, &s).await?;
            }
        }
        Ok(())
    }

    async fn key_down_single(&self, key_name: &str, modifiers_mask: i64) -> AgyResult<()> {
        self.key_down_on_session(&self.main_session_id, key_name, modifiers_mask, false)
            .await
    }

    async fn key_up_single(&self, key_name: &str, modifiers_mask: i64) -> AgyResult<()> {
        self.key_up_on_session(&self.main_session_id, key_name, modifiers_mask)
            .await
    }

    async fn key_down_on_session(
        &self,
        cdp_session_id: &str,
        key_name: &str,
        modifiers_mask: i64,
        emit_text: bool,
    ) -> AgyResult<()> {
        self.key_down_with_shift(cdp_session_id, key_name, modifiers_mask, false, emit_text)
            .await
    }

    async fn key_down_with_shift(
        &self,
        cdp_session_id: &str,
        key_name: &str,
        modifiers_mask: i64,
        shift_held: bool,
        emit_text: bool,
    ) -> AgyResult<()> {
        let def = lookup_key_def(key_name, shift_held).ok_or_else(|| {
            AgyError::invalid_argument(format!("Unsupported page key: {key_name}"))
        })?;
        let text = if emit_text { def.text } else { "" };
        let ev_type = if !text.is_empty() {
            "keyDown"
        } else {
            "rawKeyDown"
        };
        let _ = self
            .conn
            .send(
                Some(cdp_session_id),
                "Input.dispatchKeyEvent",
                json!({
                    "type": ev_type,
                    "modifiers": modifiers_mask,
                    "windowsVirtualKeyCode": def.vk,
                    "code": def.code,
                    "key": def.key,
                    "text": text,
                    "unmodifiedText": def.unmodified_text
                }),
                4000,
            )
            .await?;
        Ok(())
    }

    async fn key_up_on_session(
        &self,
        cdp_session_id: &str,
        key_name: &str,
        modifiers_mask: i64,
    ) -> AgyResult<()> {
        self.key_up_with_shift(cdp_session_id, key_name, modifiers_mask, false)
            .await
    }

    async fn key_up_with_shift(
        &self,
        cdp_session_id: &str,
        key_name: &str,
        modifiers_mask: i64,
        shift_held: bool,
    ) -> AgyResult<()> {
        let def = lookup_key_def(key_name, shift_held).ok_or_else(|| {
            AgyError::invalid_argument(format!("Unsupported page key: {key_name}"))
        })?;
        let _ = self
            .conn
            .send(
                Some(cdp_session_id),
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "modifiers": modifiers_mask,
                    "windowsVirtualKeyCode": def.vk,
                    "code": def.code,
                    "key": def.key
                }),
                4000,
            )
            .await?;
        Ok(())
    }

    pub async fn handle_dialog(&self, accept: bool, prompt_text: Option<&str>) -> AgyResult<()> {
        let mut params = json!({ "accept": accept });
        if let Some(pt) = prompt_text {
            params["promptText"] = Value::String(pt.to_string());
        }
        let _ = self
            .conn
            .send(
                Some(&self.main_session_id),
                "Page.handleJavaScriptDialog",
                params,
                5000,
            )
            .await?;
        Ok(())
    }
}

fn single_modifier_bit(m: &str) -> i64 {
    match m {
        "Alt" => 1,
        "Control" | "Ctrl" => 2,
        "Meta" => 4,
        "Shift" => 8,
        _ => 0,
    }
}

fn modifiers_to_mask(modifiers: &[String]) -> i64 {
    let mut mask = 0i64;
    for m in modifiers {
        mask |= single_modifier_bit(m);
    }
    mask
}

fn button_to_mask(button: &str) -> i64 {
    match button {
        "right" => 2,
        "middle" => 4,
        _ => 1,
    }
}

struct KeyDef {
    vk: i64,
    code: String,
    key: String,
    text: &'static str,
    unmodified_text: &'static str,
}

fn lookup_key_def(name: &str, shift_held: bool) -> Option<KeyDef> {
    let norm = normalize_key_part(name);
    if norm.len() == 1 {
        let b = norm.as_bytes()[0];
        if b.is_ascii_alphabetic() {
            let upper = (b.to_ascii_uppercase()) as char;
            let lower = (b.to_ascii_lowercase()) as char;
            let disp = if shift_held || b.is_ascii_uppercase() {
                upper
            } else {
                lower
            };
            let text_str: &'static str = char_static_str(disp);
            let unmod_str: &'static str = char_static_str(lower);
            return Some(KeyDef {
                vk: upper as i64,
                code: format!("Key{upper}"),
                key: disp.to_string(),
                text: text_str,
                unmodified_text: unmod_str,
            });
        }
        if b.is_ascii_digit() {
            let d = b as char;
            let shifted = match d {
                '0' => ')',
                '1' => '!',
                '2' => '@',
                '3' => '#',
                '4' => '$',
                '5' => '%',
                '6' => '^',
                '7' => '&',
                '8' => '*',
                '9' => '(',
                _ => d,
            };
            let disp = if shift_held { shifted } else { d };
            return Some(KeyDef {
                vk: b as i64,
                code: format!("Digit{d}"),
                key: disp.to_string(),
                text: char_static_str(disp),
                unmodified_text: char_static_str(d),
            });
        }
    }

    // Function keys F1..F24
    if let Some(f_num) = norm.strip_prefix('F').or_else(|| norm.strip_prefix('f')) {
        if let Ok(n) = f_num.parse::<i64>() {
            if (1..=24).contains(&n) {
                let canonical = format!("F{n}");
                return Some(KeyDef {
                    vk: 111 + n,
                    code: canonical.clone(),
                    key: canonical,
                    text: "",
                    unmodified_text: "",
                });
            }
        }
    }

    let mk = |vk: i64, code: &str, key: &str, text: &'static str, unmod: &'static str| KeyDef {
        vk,
        code: code.to_string(),
        key: key.to_string(),
        text,
        unmodified_text: unmod,
    };

    match norm {
        "Control" => Some(mk(17, "ControlLeft", "Control", "", "")),
        "Shift" => Some(mk(16, "ShiftLeft", "Shift", "", "")),
        "Alt" => Some(mk(18, "AltLeft", "Alt", "", "")),
        "Meta" => Some(mk(91, "MetaLeft", "Meta", "", "")),
        "Enter" => Some(mk(13, "Enter", "Enter", "\r", "\r")),
        "Tab" => Some(mk(9, "Tab", "Tab", "", "")),
        "Escape" => Some(mk(27, "Escape", "Escape", "", "")),
        "Backspace" => Some(mk(8, "Backspace", "Backspace", "", "")),
        "Delete" => Some(mk(46, "Delete", "Delete", "", "")),
        "Home" => Some(mk(36, "Home", "Home", "", "")),
        "End" => Some(mk(35, "End", "End", "", "")),
        "PageUp" => Some(mk(33, "PageUp", "PageUp", "", "")),
        "PageDown" => Some(mk(34, "PageDown", "PageDown", "", "")),
        "ArrowUp" => Some(mk(38, "ArrowUp", "ArrowUp", "", "")),
        "ArrowDown" => Some(mk(40, "ArrowDown", "ArrowDown", "", "")),
        "ArrowLeft" => Some(mk(37, "ArrowLeft", "ArrowLeft", "", "")),
        "ArrowRight" => Some(mk(39, "ArrowRight", "ArrowRight", "", "")),
        "Space" | " " => Some(mk(32, "Space", " ", " ", " ")),
        "Slash" | "/" => Some(if shift_held {
            mk(191, "Slash", "?", "?", "/")
        } else {
            mk(191, "Slash", "/", "/", "/")
        }),
        "Backslash" | "\\" => Some(if shift_held {
            mk(220, "Backslash", "|", "|", "\\")
        } else {
            mk(220, "Backslash", "\\", "\\", "\\")
        }),
        "Minus" | "-" => Some(if shift_held {
            mk(189, "Minus", "_", "_", "-")
        } else {
            mk(189, "Minus", "-", "-", "-")
        }),
        "Equal" | "=" => Some(if shift_held {
            mk(187, "Equal", "+", "+", "=")
        } else {
            mk(187, "Equal", "=", "=", "=")
        }),
        "BracketLeft" | "[" => Some(if shift_held {
            mk(219, "BracketLeft", "{", "{", "[")
        } else {
            mk(219, "BracketLeft", "[", "[", "[")
        }),
        "BracketRight" | "]" => Some(if shift_held {
            mk(221, "BracketRight", "}", "}", "]")
        } else {
            mk(221, "BracketRight", "]", "]", "]")
        }),
        "Semicolon" | ";" => Some(if shift_held {
            mk(186, "Semicolon", ":", ":", ";")
        } else {
            mk(186, "Semicolon", ";", ";", ";")
        }),
        "Quote" | "'" => Some(if shift_held {
            mk(222, "Quote", "\"", "\"", "'")
        } else {
            mk(222, "Quote", "'", "'", "'")
        }),
        "Backquote" | "`" => Some(if shift_held {
            mk(192, "Backquote", "~", "~", "`")
        } else {
            mk(192, "Backquote", "`", "`", "`")
        }),
        "Comma" | "," => Some(if shift_held {
            mk(188, "Comma", "<", "<", ",")
        } else {
            mk(188, "Comma", ",", ",", ",")
        }),
        "Period" | "." => Some(if shift_held {
            mk(190, "Period", ">", ">", ".")
        } else {
            mk(190, "Period", ".", ".", ".")
        }),
        _ => None,
    }
}

fn char_static_str(ch: char) -> &'static str {
    const ASCII_TABLE: [&str; 128] = [
        "\x00", "\x01", "\x02", "\x03", "\x04", "\x05", "\x06", "\x07", "\x08", "\x09", "\x0a",
        "\x0b", "\x0c", "\x0d", "\x0e", "\x0f", "\x10", "\x11", "\x12", "\x13", "\x14", "\x15",
        "\x16", "\x17", "\x18", "\x19", "\x1a", "\x1b", "\x1c", "\x1d", "\x1e", "\x1f", " ", "!",
        "\"", "#", "$", "%", "&", "'", "(", ")", "*", "+", ",", "-", ".", "/", "0", "1", "2", "3",
        "4", "5", "6", "7", "8", "9", ":", ";", "<", "=", ">", "?", "@", "A", "B", "C", "D", "E",
        "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W",
        "X", "Y", "Z", "[", "\\", "]", "^", "_", "`", "a", "b", "c", "d", "e", "f", "g", "h", "i",
        "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z", "{",
        "|", "}", "~", "\x7f",
    ];
    let code = ch as usize;
    if code < 128 {
        ASCII_TABLE[code]
    } else {
        ""
    }
}
