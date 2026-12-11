use crate::native_host::ensure_native_messaging_host_registered;
use crate::util::{
    agy_app_data_dir, hub_state_file_path, random_hex, AGY_EXTENSION_ID, AGY_EXTENSION_ORIGIN,
};
use agy_protocol::{AgyError, AgyResult};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};
use url::Url;
use uuid::Uuid;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn parse_session_action_path(pathname: &str) -> Option<(&str, &str)> {
    let rest = pathname.strip_prefix("/sessions/")?;
    let (tok, action) = rest.split_once('/')?;
    if tok.is_empty()
        || action.is_empty()
        || !tok
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || !action.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    {
        return None;
    }
    Some((tok, action))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubInfo {
    #[serde(default)]
    pub pid: u32,
    pub port: u16,
    pub http_url: String,
    pub ext_ws_url: String,
    pub ext_token: String,
    pub client_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<Value>,
}

#[derive(Debug)]
enum WsOutgoing {
    Text(String),
    Close(u16, String),
}

struct PendingRpc {
    tx: oneshot::Sender<Result<Value, AgyError>>,
}

struct ExtensionPeer {
    id: String,
    tx: mpsc::UnboundedSender<WsOutgoing>,
    instance_id: String,
    #[expect(
        dead_code,
        reason = "Retained for diagnostic parity with JS ExtensionPeer"
    )]
    extension_id: String,
    version: String,
    user_agent: String,
    product: String,
    profile_email: String,
    #[expect(
        dead_code,
        reason = "Retained for diagnostic parity with JS ExtensionPeer"
    )]
    profile_gaia_id: String,
    last_seen_at: AtomicU64,
    seq: AtomicU64,
    pending: Mutex<HashMap<u64, PendingRpc>>,
    tab_owners: Mutex<HashMap<i64, Weak<CdpClientSession>>>,
    closed: AtomicBool,
}

impl ExtensionPeer {
    fn new(tx: mpsc::UnboundedSender<WsOutgoing>, hello: &Value) -> Arc<Self> {
        let str_field = |k: &str, def: &str| -> String {
            hello
                .get(k)
                .and_then(Value::as_str)
                .unwrap_or(def)
                .to_string()
        };
        let instance_id = str_field("instanceId", "");
        let extension_id = str_field("extensionId", "");
        let version = {
            let v = str_field("version", env!("CARGO_PKG_VERSION"));
            if v.is_empty() {
                env!("CARGO_PKG_VERSION").to_string()
            } else {
                v
            }
        };
        let user_agent = {
            let ua = str_field(
                "userAgent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/158.0.0.0",
            );
            if ua.is_empty() {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/158.0.0.0".to_string()
            } else {
                ua
            }
        };
        let profile_email = str_field("profileEmail", "").trim().to_lowercase();
        let profile_gaia_id = str_field("profileGaiaId", "").trim().to_string();

        let product = user_agent
            .find("Chrome/")
            .map(|idx| {
                let rest = &user_agent[idx + "Chrome/".len()..];
                let ver: String = rest
                    .chars()
                    .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
                    .collect();
                if ver.is_empty() {
                    "Chrome/158.0.0.0".to_string()
                } else {
                    format!("Chrome/{ver}")
                }
            })
            .unwrap_or_else(|| "Chrome/158.0.0.0".to_string());

        let now = now_epoch_ms();
        Arc::new(Self {
            id: format!("ext-{}", Uuid::new_v4()),
            tx,
            instance_id,
            extension_id,
            version,
            user_agent,
            product,
            profile_email,
            profile_gaia_id,
            last_seen_at: AtomicU64::new(now),
            seq: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
            tab_owners: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        })
    }

    fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && !self.tx.is_closed()
    }

    async fn rpc(&self, method: &str, params: Value, timeout_ms: u64) -> AgyResult<Value> {
        if !self.is_alive() {
            return Err(AgyError::new(
                "EXTENSION_DISCONNECTED",
                "Extension connection closed.",
            ));
        }
        let id = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        {
            let Ok(mut pending) = self.pending.lock() else {
                return Err(AgyError::new("HUB_ERROR", "Peer mutex poisoned."));
            };
            pending.insert(id, PendingRpc { tx });
        }
        let payload = json!({
            "id": id,
            "method": method,
            "params": params
        });
        let raw = serde_json::to_string(&payload)
            .map_err(|e| AgyError::new("HUB_ERROR", format!("RPC serialize error: {e}")))?;
        if self.tx.send(WsOutgoing::Text(raw)).is_err() {
            if let Ok(mut pending) = self.pending.lock() {
                pending.remove(&id);
            }
            return Err(AgyError::new(
                "EXTENSION_DISCONNECTED",
                "Extension connection closed.",
            ));
        }

        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(AgyError::new(
                "EXTENSION_DISCONNECTED",
                "Extension disconnected.",
            )),
            Err(_) => {
                if let Ok(mut pending) = self.pending.lock() {
                    pending.remove(&id);
                }
                Err(AgyError::new(
                    "EXTENSION_TIMEOUT",
                    format!("Extension RPC timed out: {method}"),
                ))
            }
        }
    }

    fn handle_message(self: &Arc<Self>, msg: &Value) {
        self.last_seen_at.store(now_epoch_ms(), Ordering::SeqCst);
        if msg.get("type").and_then(Value::as_str) == Some("pong") {
            return;
        }
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            let entry = self.pending.lock().ok().and_then(|mut m| m.remove(&id));
            if let Some(entry) = entry {
                if let Some(err_obj) = msg.get("error") {
                    let code = err_obj
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("EXTENSION_ERROR")
                        .to_string();
                    let message = err_obj
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Extension RPC failed.")
                        .to_string();
                    let details = err_obj.get("details").cloned().filter(|v| !v.is_null());
                    let _ = entry.tx.send(Err(AgyError {
                        code,
                        message,
                        details,
                    }));
                } else {
                    let result = msg.get("result").cloned().unwrap_or_else(|| json!({}));
                    let _ = entry.tx.send(Ok(result));
                }
                return;
            }
        }

        if msg.get("type").and_then(Value::as_str) == Some("event") {
            let ev = msg.get("event").and_then(Value::as_str).unwrap_or("");
            let p = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let Some(tab_id) = p.get("tabId").and_then(Value::as_i64) else {
                return;
            };
            match ev {
                "debugger.event" => {
                    let owner = self
                        .tab_owners
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&tab_id).and_then(Weak::upgrade));
                    if let Some(owner) = owner {
                        let cdp_session_id = p
                            .get("cdpSessionId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty());
                        let method = p.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = p.get("params").cloned().unwrap_or_else(|| json!({}));
                        owner.on_debugger_event(tab_id, cdp_session_id, method, params);
                    }
                }
                "debugger.detach" | "tab.removed" => {
                    let owner = self
                        .tab_owners
                        .lock()
                        .ok()
                        .and_then(|mut m| m.remove(&tab_id))
                        .and_then(|w| w.upgrade());
                    if let Some(owner) = owner {
                        owner.on_tab_detached_or_removed(tab_id);
                    }
                }
                "tab.popupCreated" => {
                    let opener_tab_id = p.get("openerTabId").and_then(Value::as_i64);
                    let mut chosen_owner: Option<Arc<CdpClientSession>> = None;
                    if let Ok(mut owners) = self.tab_owners.lock() {
                        if let Some(op_id) = opener_tab_id {
                            chosen_owner = owners.get(&op_id).and_then(Weak::upgrade);
                        }
                        if chosen_owner.is_none() {
                            for candidate in owners.values() {
                                if let Some(up) = candidate.upgrade() {
                                    chosen_owner = Some(up);
                                }
                            }
                        }
                        if let Some(ref owner) = chosen_owner {
                            owners.insert(tab_id, Arc::downgrade(owner));
                        }
                    }
                    if let Some(owner) = chosen_owner {
                        let target_info = p.get("targetInfo").cloned().unwrap_or_else(|| json!({}));
                        owner.on_popup_attached(self, tab_id, target_info);
                    } else {
                        let peer_clone = Arc::clone(self);
                        tokio::spawn(async move {
                            let _ = peer_clone
                                .rpc("agy.detachTab", json!({ "tabId": tab_id }), 5000)
                                .await;
                        });
                    }
                }
                _ => {}
            }
        }
    }

    fn ping(&self) {
        if self.is_alive() {
            let msg = json!({ "type": "ping", "ts": now_epoch_ms() }).to_string();
            let _ = self.tx.send(WsOutgoing::Text(msg));
        }
    }

    fn dispose(&self, close_reason: Option<(u16, &str)>) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some((code, reason)) = close_reason {
            let _ = self.tx.send(WsOutgoing::Close(code, reason.to_string()));
        }
        if let Ok(mut pending) = self.pending.lock() {
            for (_, entry) in pending.drain() {
                let _ = entry.tx.send(Err(AgyError::new(
                    "EXTENSION_DISCONNECTED",
                    "Extension disconnected.",
                )));
            }
        }
        let sessions: Vec<Arc<CdpClientSession>> = if let Ok(mut owners) = self.tab_owners.lock() {
            owners.drain().filter_map(|(_, w)| w.upgrade()).collect()
        } else {
            Vec::new()
        };
        let mut seen = HashSet::new();
        for s in sessions {
            if seen.insert(s.token.clone()) {
                s.close_with_reason("Extension disconnected");
            }
        }
    }
}

#[derive(Debug, Clone)]
struct AttachedTabRecord {
    tab_id: i64,
    session_id: String,
    target_info: Value,
    kind: String,
    extra_sessions: HashSet<String>,
    child_sessions: HashSet<String>,
    preserved: bool,
}

struct SessionState {
    ws_tx: Option<mpsc::UnboundedSender<WsOutgoing>>,
    tabs: HashMap<i64, AttachedTabRecord>,
    browser_alias_sessions: HashSet<String>,
    closed: bool,
}

struct CdpClientSession {
    token: String,
    peer: Mutex<Arc<ExtensionPeer>>,
    desired_email: String,
    hub: Weak<HubInner>,
    seq: AtomicU64,
    state: Mutex<SessionState>,
    sessions_registry: Weak<Mutex<HashMap<String, Arc<CdpClientSession>>>>,
}

impl CdpClientSession {
    fn new(
        token: String,
        peer: Arc<ExtensionPeer>,
        desired_email: String,
        hub: Weak<HubInner>,
        sessions_registry: Weak<Mutex<HashMap<String, Arc<CdpClientSession>>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            token,
            peer: Mutex::new(peer),
            desired_email: desired_email.trim().to_lowercase(),
            hub,
            seq: AtomicU64::new(0),
            state: Mutex::new(SessionState {
                ws_tx: None,
                tabs: HashMap::new(),
                browser_alias_sessions: HashSet::new(),
                closed: false,
            }),
            sessions_registry,
        })
    }

    fn current_peer(&self) -> Arc<ExtensionPeer> {
        self.peer
            .lock()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|e| Arc::clone(&e.into_inner()))
    }

    fn resolve_peer(&self) -> AgyResult<Arc<ExtensionPeer>> {
        let cur = self.current_peer();
        if cur.is_alive() {
            return Ok(cur);
        }
        let can_rebind_idle = self
            .state
            .lock()
            .map(|s| !s.closed && s.tabs.is_empty())
            .unwrap_or(false);
        if can_rebind_idle {
            if let Some(hub) = self.hub.upgrade() {
                let prev_inst = cur.instance_id.trim();
                let mut rebound = None;
                if !prev_inst.is_empty() {
                    if let Ok(map) = hub.peers.lock() {
                        rebound = map
                            .values()
                            .find(|p| p.is_alive() && p.instance_id.trim() == prev_inst)
                            .cloned();
                    }
                }
                if rebound.is_none() {
                    rebound = pick_peer(&hub, &self.desired_email, "");
                }
                if let Some(fresh) = rebound {
                    if let Ok(mut g) = self.peer.lock() {
                        *g = Arc::clone(&fresh);
                    }
                    return Ok(fresh);
                }
            }
        }
        Err(AgyError::new(
            "EXTENSION_DISCONNECTED",
            "Extension connection closed.",
        ))
    }

    fn is_closed(&self) -> bool {
        self.state.lock().map(|s| s.closed).unwrap_or(true)
    }

    fn can_bind_ws(&self) -> bool {
        self.state
            .lock()
            .map(|s| !s.closed && s.ws_tx.is_none())
            .unwrap_or(false)
    }

    fn send_json(&self, payload: &Value) {
        let tx_opt = self
            .state
            .lock()
            .ok()
            .and_then(|s| if s.closed { None } else { s.ws_tx.clone() });
        if let Some(tx) = tx_opt {
            if let Ok(raw) = serde_json::to_string(payload) {
                let _ = tx.send(WsOutgoing::Text(raw));
            }
        }
    }

    fn register_attached_tab(
        self: &Arc<Self>,
        tab_id: i64,
        raw_target_info: Value,
        kind: &str,
    ) -> AttachedTabRecord {
        let mut normalized = raw_target_info.as_object().cloned().unwrap_or_default();
        let target_id = normalized
            .get("targetId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("ext-tab-{tab_id}"));
        let browser_ctx_id = normalized
            .get("browserContextId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| "agy-default-context".to_string());
        normalized.insert("targetId".to_string(), Value::String(target_id));
        normalized.insert("type".to_string(), Value::String("page".to_string()));
        normalized.insert("attached".to_string(), Value::Bool(true));
        normalized.insert(
            "browserContextId".to_string(),
            Value::String(browser_ctx_id),
        );

        let (record, is_new) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = st.tabs.get(&tab_id) {
                (existing.clone(), false)
            } else {
                let seq_num = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
                let rec = AttachedTabRecord {
                    tab_id,
                    session_id: format!("agy-tab-{seq_num}"),
                    target_info: Value::Object(normalized),
                    kind: kind.to_string(),
                    extra_sessions: HashSet::new(),
                    child_sessions: HashSet::new(),
                    preserved: kind == "claimed",
                };
                st.tabs.insert(tab_id, rec.clone());
                (rec, true)
            }
        };

        if is_new {
            let peer = self.current_peer();
            if let Ok(mut owners) = peer.tab_owners.lock() {
                owners.insert(tab_id, Arc::downgrade(self));
            }
            self.send_json(&json!({
                "method": "Target.attachedToTarget",
                "params": {
                    "sessionId": record.session_id,
                    "targetInfo": record.target_info,
                    "waitingForDebugger": false
                }
            }));
        }
        record
    }

    fn emit_detached(self: &Arc<Self>, tab_id: i64) -> Option<AttachedTabRecord> {
        let (removed, aliases) = {
            let mut st = self.state.lock().ok()?;
            let rec = st.tabs.remove(&tab_id)?;
            let aliases: Vec<String> = st.browser_alias_sessions.iter().cloned().collect();
            (rec, aliases)
        };
        let peer = self.current_peer();
        if let Ok(mut owners) = peer.tab_owners.lock() {
            if let Some(w) = owners.get(&tab_id) {
                if w.upgrade().as_ref().map(|a| &a.token) == Some(&self.token) {
                    owners.remove(&tab_id);
                }
            }
        }
        let target_id = removed
            .target_info
            .get("targetId")
            .cloned()
            .unwrap_or(Value::Null);
        for extra_id in &removed.extra_sessions {
            for b_alias in &aliases {
                self.send_json(&json!({
                    "sessionId": b_alias,
                    "method": "Target.detachedFromTarget",
                    "params": {
                        "sessionId": extra_id,
                        "targetId": target_id
                    }
                }));
            }
        }
        self.send_json(&json!({
            "method": "Target.detachedFromTarget",
            "params": {
                "sessionId": removed.session_id,
                "targetId": target_id
            }
        }));
        Some(removed)
    }

    fn on_popup_attached(
        self: &Arc<Self>,
        _peer: &Arc<ExtensionPeer>,
        tab_id: i64,
        target_info: Value,
    ) {
        let _ = self.register_attached_tab(tab_id, target_info, "popup");
    }

    fn on_tab_detached_or_removed(self: &Arc<Self>, tab_id: i64) {
        let _ = self.emit_detached(tab_id);
    }

    fn on_debugger_event(
        self: &Arc<Self>,
        tab_id: i64,
        cdp_session_id: Option<&str>,
        method: &str,
        params: Value,
    ) {
        let (primary_sess, extra_sessions) = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            let Some(rec) = st.tabs.get_mut(&tab_id) else {
                return;
            };
            if method == "Target.targetInfoChanged" {
                if let Some(new_info) = params.get("targetInfo").and_then(Value::as_object) {
                    let cur_tid = rec
                        .target_info
                        .get("targetId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let new_tid = new_info
                        .get("targetId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !cur_tid.is_empty() && cur_tid == new_tid {
                        let bctx = rec.target_info.get("browserContextId").cloned();
                        if let Some(cur_obj) = rec.target_info.as_object_mut() {
                            for (k, v) in new_info {
                                cur_obj.insert(k.clone(), v.clone());
                            }
                            if let Some(bctx) = bctx {
                                cur_obj.insert("browserContextId".to_string(), bctx);
                            }
                        }
                    }
                }
            }
            if method == "Target.attachedToTarget" {
                if let Some(child_sid) = params.get("sessionId").and_then(Value::as_str) {
                    rec.child_sessions.insert(child_sid.to_string());
                }
            } else if method == "Target.detachedFromTarget" {
                if let Some(child_sid) = params.get("sessionId").and_then(Value::as_str) {
                    rec.child_sessions.remove(child_sid);
                }
            }
            (
                rec.session_id.clone(),
                rec.extra_sessions.iter().cloned().collect::<Vec<_>>(),
            )
        };

        if let Some(child_sid) = cdp_session_id {
            self.send_json(&json!({
                "sessionId": child_sid,
                "method": method,
                "params": params
            }));
            return;
        }
        if method == "Runtime.bindingCalled"
            && params
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.starts_with("__agy"))
            && !extra_sessions.is_empty()
        {
            for extra_id in &extra_sessions {
                self.send_json(&json!({
                    "sessionId": extra_id,
                    "method": method,
                    "params": params
                }));
            }
            return;
        }
        self.send_json(&json!({
            "sessionId": primary_sess,
            "method": method,
            "params": params
        }));
        for extra_id in &extra_sessions {
            self.send_json(&json!({
                "sessionId": extra_id,
                "method": method,
                "params": params
            }));
        }
    }

    async fn on_cdp_client_message(self: &Arc<Self>, raw: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let session_id = msg
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match self
            .dispatch_cdp(session_id.as_deref(), &method, params)
            .await
        {
            Ok(res) => {
                let mut reply = serde_json::Map::new();
                reply.insert("id".to_string(), id);
                if let Some(sid) = session_id {
                    reply.insert("sessionId".to_string(), Value::String(sid));
                }
                reply.insert(
                    "result".to_string(),
                    if res.is_null() { json!({}) } else { res },
                );
                self.send_json(&Value::Object(reply));
            }
            Err(err) => {
                let mut reply = serde_json::Map::new();
                reply.insert("id".to_string(), id);
                if let Some(sid) = session_id {
                    reply.insert("sessionId".to_string(), Value::String(sid));
                }
                reply.insert("error".to_string(), json!({ "message": err.message }));
                self.send_json(&Value::Object(reply));
            }
        }
    }

    async fn dispatch_cdp(
        self: &Arc<Self>,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> AgyResult<Value> {
        // 1. Root browser session
        let Some(sid) = session_id else {
            match method {
                "Browser.getVersion" => {
                    let p = self.resolve_peer()?;
                    let _ = p.rpc("agy.ping", json!({}), 1500).await?;
                    return Ok(json!({
                        "protocolVersion": "1.3",
                        "product": p.product,
                        "revision": "@1",
                        "userAgent": p.user_agent,
                        "jsVersion": ""
                    }));
                }
                "Browser.setDownloadBehavior"
                | "Target.setAutoAttach"
                | "Target.setDiscoverTargets" => {
                    return Ok(json!({}));
                }
                "Target.getBrowserContexts" => {
                    return Ok(json!({ "browserContextIds": [] }));
                }
                "Target.getTargets" => {
                    let target_infos: Vec<Value> = self
                        .state
                        .lock()
                        .map(|s| s.tabs.values().map(|t| t.target_info.clone()).collect())
                        .unwrap_or_default();
                    return Ok(json!({ "targetInfos": target_infos }));
                }
                "Target.getTargetInfo" => {
                    if let Some(req_tid) = params.get("targetId").and_then(Value::as_str) {
                        if let Some(found) = self.find_tab_by_target_id(req_tid) {
                            return Ok(json!({ "targetInfo": found.target_info }));
                        }
                    }
                    return Ok(json!({
                        "targetInfo": {
                            "targetId": "agy-browser-root",
                            "type": "browser",
                            "title": "",
                            "url": "",
                            "attached": true,
                            "canAccessOpener": false
                        }
                    }));
                }
                "Target.attachToBrowserTarget" => {
                    let seq_num = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
                    let alias = format!("agy-bsess-{seq_num}");
                    if let Ok(mut st) = self.state.lock() {
                        st.browser_alias_sessions.insert(alias.clone());
                    }
                    return Ok(json!({ "sessionId": alias }));
                }
                "Target.attachToTarget" => {
                    let req_tid = params.get("targetId").and_then(Value::as_str).unwrap_or("");
                    let Some(rec) = self.find_tab_by_target_id(req_tid) else {
                        return Err(AgyError::new(
                            "TARGET_NOT_FOUND",
                            format!("Target not found: {req_tid}"),
                        ));
                    };
                    return Ok(json!({ "sessionId": rec.session_id }));
                }
                "Target.createTarget" => {
                    let url = params
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("about:blank");
                    let peer = self.resolve_peer()?;
                    // Create work tabs active inside the target Chrome window (without focusing the OS window)
                    // so Chrome 158+ initializes the Blink renderer immediately instead of throttling background `about:blank` tabs.
                    let created = peer
                        .rpc(
                            "agy.createWorkTab",
                            json!({ "url": url, "active": true }),
                            12000,
                        )
                        .await?;
                    let tab_id = created
                        .get("tabId")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            AgyError::new("HUB_ERROR", "Missing tabId from createWorkTab")
                        })?;
                    let target_info = created
                        .get("targetInfo")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let rec = self.register_attached_tab(tab_id, target_info, "work");
                    let target_id = rec
                        .target_info
                        .get("targetId")
                        .cloned()
                        .unwrap_or(Value::Null);
                    return Ok(json!({
                        "targetId": target_id,
                        "sessionId": rec.session_id
                    }));
                }
                "Target.closeTarget" => {
                    let req_tid = params.get("targetId").and_then(Value::as_str).unwrap_or("");
                    let Some(rec) = self.find_tab_by_target_id(req_tid) else {
                        return Ok(json!({ "success": false }));
                    };
                    let _ = self.emit_detached(rec.tab_id);
                    if let Ok(peer) = self.resolve_peer() {
                        let _ = peer
                            .rpc("agy.closeTab", json!({ "tabId": rec.tab_id }), 8000)
                            .await;
                    }
                    return Ok(json!({ "success": true }));
                }
                "Target.activateTarget" => {
                    let req_tid = params.get("targetId").and_then(Value::as_str).unwrap_or("");
                    if let Some(rec) = self.find_tab_by_target_id(req_tid) {
                        if let Ok(peer) = self.resolve_peer() {
                            // Never send CDP `Page.bringToFront` in existing-Chrome extension mode because Chromium's
                            // `BrowserView::Activate()` raises Chrome's Win32 HWND over the user's active app.
                            let _ = peer
                                .rpc("agy.activateTab", json!({ "tabId": rec.tab_id }), 3000)
                                .await;
                        }
                    }
                    return Ok(json!({}));
                }
                _ => {
                    let first_tab_id = self
                        .state
                        .lock()
                        .ok()
                        .and_then(|s| s.tabs.values().next().map(|r| r.tab_id));
                    let Some(tab_id) = first_tab_id else {
                        return Ok(json!({}));
                    };
                    let peer = self.resolve_peer()?;
                    return peer
                        .rpc(
                            "agy.cdpSend",
                            json!({
                                "tabId": tab_id,
                                "cdpSessionId": Value::Null,
                                "cdpMethod": method,
                                "cdpParams": params
                            }),
                            12000,
                        )
                        .await;
                }
            }
        };

        // 2. Browser-level alias session
        let is_browser_alias = self
            .state
            .lock()
            .map(|s| s.browser_alias_sessions.contains(sid))
            .unwrap_or(false);
        if is_browser_alias {
            if method == "Target.attachToTarget" {
                let req_tid = params.get("targetId").and_then(Value::as_str).unwrap_or("");
                let seq_num = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
                let extra_id = format!("agy-cdpsess-{seq_num}");
                let mut found = false;
                if let Ok(mut st) = self.state.lock() {
                    for rec in st.tabs.values_mut() {
                        if rec.target_info.get("targetId").and_then(Value::as_str) == Some(req_tid)
                        {
                            rec.extra_sessions.insert(extra_id.clone());
                            found = true;
                            break;
                        }
                    }
                }
                if !found {
                    return Err(AgyError::new(
                        "TARGET_NOT_FOUND",
                        format!("Target not found: {req_tid}"),
                    ));
                }
                return Ok(json!({ "sessionId": extra_id }));
            }
            if method == "Target.detachFromTarget" {
                let target_sess = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut detached_tid: Option<Value> = None;
                if let Ok(mut st) = self.state.lock() {
                    for rec in st.tabs.values_mut() {
                        if rec.extra_sessions.remove(target_sess) {
                            detached_tid = rec.target_info.get("targetId").cloned();
                            break;
                        }
                    }
                }
                if let Some(tid) = detached_tid {
                    self.send_json(&json!({
                        "sessionId": sid,
                        "method": "Target.detachedFromTarget",
                        "params": {
                            "sessionId": target_sess,
                            "targetId": tid
                        }
                    }));
                }
                return Ok(json!({}));
            }
            if method == "Runtime.runIfWaitingForDebugger" {
                return Ok(json!({}));
            }
        }

        // 3. Tab session, extra CDP session, or child OOPIF session
        let resolved = self.find_tab_by_session_id(sid);
        let Some((tab_record, child_cdp_sid)) = resolved else {
            return Err(AgyError::new(
                "SESSION_NOT_FOUND",
                format!("Session not found: {sid}"),
            ));
        };

        if method == "Target.getTargetInfo"
            && params.get("targetId").is_none()
            && child_cdp_sid.is_none()
        {
            return Ok(json!({ "targetInfo": tab_record.target_info }));
        }
        if method == "Target.detachFromTarget" {
            if let Some(param_sid) = params.get("sessionId").and_then(Value::as_str) {
                let removed_extra = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|mut s| {
                        s.tabs
                            .get_mut(&tab_record.tab_id)
                            .map(|r| r.extra_sessions.remove(param_sid))
                    })
                    .unwrap_or(false);
                if removed_extra {
                    return Ok(json!({}));
                }
            }
        }

        let peer = self.resolve_peer()?;
        peer.rpc(
            "agy.cdpSend",
            json!({
                "tabId": tab_record.tab_id,
                "cdpSessionId": child_cdp_sid,
                "cdpMethod": method,
                "cdpParams": params
            }),
            12000,
        )
        .await
    }

    fn find_tab_by_target_id(&self, target_id: &str) -> Option<AttachedTabRecord> {
        let st = self.state.lock().ok()?;
        st.tabs
            .values()
            .find(|t| t.target_info.get("targetId").and_then(Value::as_str) == Some(target_id))
            .cloned()
    }

    fn find_tab_by_session_id(
        &self,
        session_id: &str,
    ) -> Option<(AttachedTabRecord, Option<String>)> {
        let st = self.state.lock().ok()?;
        for t in st.tabs.values() {
            if t.session_id == session_id || t.extra_sessions.contains(session_id) {
                return Some((t.clone(), None));
            }
            if t.child_sessions.contains(session_id) {
                return Some((t.clone(), Some(session_id.to_string())));
            }
        }
        None
    }

    async fn claim_user_tab(self: &Arc<Self>, body: &Value) -> AgyResult<Value> {
        let tab_id = body
            .get("tabId")
            .and_then(Value::as_i64)
            .ok_or_else(|| AgyError::invalid_argument("tabId is required"))?;
        let expected_url = body
            .get("expectedUrl")
            .and_then(Value::as_str)
            .unwrap_or("");
        let expected_title = body
            .get("expectedTitle")
            .and_then(Value::as_str)
            .unwrap_or("");

        let peer = self.resolve_peer()?;
        let claimed = peer
            .rpc(
                "agy.claimUserTab",
                json!({
                    "tabId": tab_id,
                    "expectedUrl": expected_url,
                    "expectedTitle": expected_title
                }),
                8000,
            )
            .await?;

        let c_tab_id = claimed
            .get("tabId")
            .and_then(Value::as_i64)
            .unwrap_or(tab_id);
        let target_info = claimed
            .get("targetInfo")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let rec = self.register_attached_tab(c_tab_id, target_info, "claimed");
        Ok(json!({
            "tabId": rec.tab_id,
            "targetId": rec.target_info.get("targetId").cloned().unwrap_or(Value::Null),
            "url": rec.target_info.get("url").cloned().unwrap_or(Value::Null),
            "targetInfo": rec.target_info
        }))
    }

    async fn release_preserved_tabs(self: &Arc<Self>, body: &Value) -> AgyResult<Value> {
        let keep_open_len = body
            .get("keepOpenUrls")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let remaining_ids: Vec<i64> = {
            let Ok(mut st) = self.state.lock() else {
                return Err(AgyError::new("HUB_ERROR", "Session mutex poisoned"));
            };
            for rec in st.tabs.values_mut() {
                rec.preserved = true;
            }
            st.tabs.keys().copied().collect()
        };
        let peer_opt = self.resolve_peer().ok();
        for tid in &remaining_ids {
            let _ = self.emit_detached(*tid);
            if let Some(ref peer) = peer_opt {
                let _ = peer
                    .rpc("agy.detachTab", json!({ "tabId": tid }), 5000)
                    .await;
            }
        }
        Ok(json!({
            "detachedCount": remaining_ids.len(),
            "keepOpenUrls": keep_open_len
        }))
    }

    async fn cleanup_on_disconnect(self: &Arc<Self>) {
        let remaining: Vec<AttachedTabRecord> = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            if st.closed {
                return;
            }
            st.closed = true;
            st.tabs.drain().map(|(_, v)| v).collect()
        };

        let peer = self.current_peer();
        for rec in remaining {
            if let Ok(mut owners) = peer.tab_owners.lock() {
                if let Some(w) = owners.get(&rec.tab_id) {
                    if w.upgrade().as_ref().map(|a| &a.token) == Some(&self.token) {
                        owners.remove(&rec.tab_id);
                    }
                }
            }
            if rec.preserved || rec.kind == "claimed" {
                let _ = peer
                    .rpc("agy.detachTab", json!({ "tabId": rec.tab_id }), 5000)
                    .await;
            } else {
                let _ = peer
                    .rpc("agy.closeTab", json!({ "tabId": rec.tab_id }), 5000)
                    .await;
            }
        }

        if let Some(reg) = self.sessions_registry.upgrade() {
            if let Ok(mut map) = reg.lock() {
                map.remove(&self.token);
            }
        }
    }

    fn close_with_reason(self: &Arc<Self>, reason: &str) {
        let ws_tx = self.state.lock().ok().and_then(|s| s.ws_tx.clone());
        if let Some(tx) = ws_tx {
            let _ = tx.send(WsOutgoing::Close(1000, reason.to_string()));
        }
        let s = Arc::clone(self);
        tokio::spawn(async move {
            s.cleanup_on_disconnect().await;
        });
    }
}

pub struct ExtensionRelayHubOptions {
    pub ext_token: String,
    pub client_token: String,
    pub allow_test_origins: bool,
}

impl Default for ExtensionRelayHubOptions {
    fn default() -> Self {
        Self {
            ext_token: random_hex(32),
            client_token: random_hex(32),
            allow_test_origins: false,
        }
    }
}

struct HubInner {
    ext_token: String,
    client_token: String,
    allow_test_origins: bool,
    peers: Mutex<HashMap<String, Arc<ExtensionPeer>>>,
    sessions: Arc<Mutex<HashMap<String, Arc<CdpClientSession>>>>,
    peer_notify: Notify,
    stopped: AtomicBool,
}

pub struct ExtensionRelayHub {
    inner: Arc<HubInner>,
    port: u16,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl ExtensionRelayHub {
    pub fn new(options: ExtensionRelayHubOptions) -> Self {
        Self {
            inner: Arc::new(HubInner {
                ext_token: options.ext_token,
                client_token: options.client_token,
                allow_test_origins: options.allow_test_origins,
                peers: Mutex::new(HashMap::new()),
                sessions: Arc::new(Mutex::new(HashMap::new())),
                peer_notify: Notify::new(),
                stopped: AtomicBool::new(false),
            }),
            port: 0,
            shutdown_tx: None,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn http_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn ext_ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}/extension", self.port)
    }

    pub async fn start(&mut self, bind_port: u16) -> AgyResult<HubInfo> {
        let listener = TcpListener::bind(("127.0.0.1", bind_port))
            .await
            .map_err(|e| {
                AgyError::new(
                    "HUB_ERROR",
                    format!("Failed binding ExtensionRelayHub: {e}"),
                )
            })?;
        let actual_port = listener
            .local_addr()
            .map_err(|e| AgyError::new("HUB_ERROR", format!("Failed reading local_addr: {e}")))?
            .port();
        self.port = actual_port;

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        self.shutdown_tx = Some(shutdown_tx);

        let inner_accept = Arc::clone(&self.inner);
        tokio::spawn(async move {
            // 10s WebSocket heartbeat keeps Chrome MV3 Service Workers well within Chrome's 30s idle window.
            let mut ping_interval = tokio::time::interval(Duration::from_secs(10));
            ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        break;
                    }
                    _ = ping_interval.tick() => {
                        let peers: Vec<Arc<ExtensionPeer>> = inner_accept
                            .peers
                            .lock()
                            .map(|m| m.values().cloned().collect())
                            .unwrap_or_default();
                        for p in peers {
                            p.ping();
                        }
                    }
                    accept_res = listener.accept() => {
                        let Ok((stream, _addr)) = accept_res else {
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let hub = Arc::clone(&inner_accept);
                        tokio::spawn(async move {
                            handle_incoming_connection(hub, actual_port, stream).await;
                        });
                    }
                }
            }
        });

        Ok(HubInfo {
            pid: std::process::id(),
            port: actual_port,
            http_url: self.http_url(),
            ext_ws_url: self.ext_ws_url(),
            ext_token: self.inner.ext_token.clone(),
            client_token: self.inner.client_token.clone(),
            started_at: None,
            health: None,
        })
    }

    pub async fn stop(&mut self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let sessions: Vec<Arc<CdpClientSession>> = self
            .inner
            .sessions
            .lock()
            .map(|mut m| m.drain().map(|(_, v)| v).collect())
            .unwrap_or_default();
        for s in sessions {
            s.close_with_reason("Hub stopped");
        }
        let peers: Vec<Arc<ExtensionPeer>> = self
            .inner
            .peers
            .lock()
            .map(|mut m| m.drain().map(|(_, v)| v).collect())
            .unwrap_or_default();
        for p in peers {
            p.dispose(Some((1000, "Hub stopped")));
        }
    }
}

impl Drop for ExtensionRelayHub {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

struct ParsedHeaders {
    method: String,
    raw_target: String,
    headers: HashMap<String, String>,
    header_end: usize,
}

fn try_parse_http_headers(buf: &[u8]) -> Result<Option<ParsedHeaders>, ()> {
    let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        if buf.len() >= 16384 {
            return Err(());
        }
        return Ok(None);
    };
    let header_end = pos + 4;
    let text = std::str::from_utf8(&buf[..pos]).map_err(|_| ())?;
    let mut lines = text.split("\r\n");
    let req_line = lines.next().ok_or(())?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or(())?.to_uppercase();
    let raw_target = parts.next().ok_or(())?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(Some(ParsedHeaders {
        method,
        raw_target,
        headers,
        header_end,
    }))
}

async fn peek_http_headers(stream: &TcpStream) -> Result<ParsedHeaders, ()> {
    let mut peek_buf = vec![0u8; 8192];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if Instant::now() >= deadline {
            return Err(());
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        let n = match tokio::time::timeout(rem, stream.peek(&mut peek_buf)).await {
            Ok(Ok(0)) => return Err(()),
            Ok(Ok(n)) => n,
            _ => return Err(()),
        };
        if let Some(parsed) = try_parse_http_headers(&peek_buf[..n])? {
            return Ok(parsed);
        }
        if n == peek_buf.len() && peek_buf.len() < 16384 {
            peek_buf.resize(16384, 0);
        } else {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

async fn handle_incoming_connection(hub: Arc<HubInner>, port: u16, mut stream: TcpStream) {
    let Ok(parsed) = peek_http_headers(&stream).await else {
        return;
    };
    let pathname = Url::parse(&format!("http://127.0.0.1{}", parsed.raw_target))
        .map(|u| u.path().to_string())
        .unwrap_or_else(|_| parsed.raw_target.clone());

    let is_ws_upgrade = parsed
        .headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let origin = parsed.headers.get("origin").map(String::as_str);

    if is_ws_upgrade {
        if pathname == "/extension" {
            if !hub.allow_test_origins && origin.is_some_and(|orig| orig != AGY_EXTENSION_ORIGIN) {
                // Drop socket immediately before 101 Switching Protocols (matching Node socket.destroy())
                drop(stream);
                return;
            }
            if let Ok(ws_stream) = tokio_tungstenite::accept_async(stream).await {
                handle_extension_ws(hub, ws_stream).await;
            }
            return;
        }

        if let Some(token) = pathname.strip_prefix("/cdp/") {
            // Strictly forbid browser/webpage Origins from ever connecting to /cdp/*
            if origin.is_some() {
                drop(stream);
                return;
            }
            let session_opt = hub.sessions.lock().ok().and_then(|m| m.get(token).cloned());
            let Some(session) = session_opt else {
                drop(stream);
                return;
            };
            if !session.can_bind_ws() {
                drop(stream);
                return;
            }
            if let Ok(ws_stream) = tokio_tungstenite::accept_async(stream).await {
                handle_cdp_client_ws(session, ws_stream).await;
            }
            return;
        }

        drop(stream);
        return;
    }

    // Regular HTTP/1.1 request
    handle_http_control(hub, port, &mut stream, parsed, &pathname).await;
}

async fn handle_extension_ws(
    hub: Arc<HubInner>,
    ws_stream: tokio_tungstenite::WebSocketStream<TcpStream>,
) {
    let (mut ws_sink, mut ws_source) = ws_stream.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<WsOutgoing>();

    let writer_task = tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            match item {
                WsOutgoing::Text(text) => {
                    if ws_sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                WsOutgoing::Close(code, reason) => {
                    let frame = CloseFrame {
                        code: CloseCode::from(code),
                        reason: reason.into(),
                    };
                    let _ = ws_sink.send(Message::Close(Some(frame))).await;
                    let _ = ws_sink.close().await;
                    break;
                }
            }
        }
    });

    // Wait up to 5000ms for initial `hello` authentication message
    let first_msg = tokio::time::timeout(Duration::from_secs(5), ws_source.next()).await;
    let hello_raw = match first_msg {
        Ok(Some(Ok(Message::Text(t)))) => t.to_string(),
        Ok(Some(Ok(Message::Binary(b)))) => String::from_utf8_lossy(&b).to_string(),
        Err(_) => {
            let _ = tx.send(WsOutgoing::Close(1008, "Hello timeout".to_string()));
            let _ = writer_task.await;
            return;
        }
        _ => {
            let _ = writer_task.await;
            return;
        }
    };

    let Ok(hello) = serde_json::from_str::<Value>(&hello_raw) else {
        let _ = tx.send(WsOutgoing::Close(1003, "Invalid JSON".to_string()));
        let _ = writer_task.await;
        return;
    };

    let is_hello = hello.get("type").and_then(Value::as_str) == Some("hello");
    let token_ok = hello.get("token").and_then(Value::as_str) == Some(hub.ext_token.as_str());
    if !is_hello || !token_ok {
        let _ = tx.send(WsOutgoing::Close(1008, "Unauthorized".to_string()));
        let _ = writer_task.await;
        return;
    }

    let ext_id = hello
        .get("extensionId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !hub.allow_test_origins && ext_id != AGY_EXTENSION_ID {
        let _ = tx.send(WsOutgoing::Close(1008, "Unknown extension ID".to_string()));
        let _ = writer_task.await;
        return;
    }

    let peer = ExtensionPeer::new(tx.clone(), &hello);
    let inst_id = peer.instance_id.trim().to_string();
    {
        let mut stale_peers = Vec::new();
        if let Ok(mut map) = hub.peers.lock() {
            let stale_keys: Vec<String> = map
                .iter()
                .filter(|(_, p)| {
                    (!inst_id.is_empty() && p.instance_id == inst_id)
                        || (!peer.profile_email.is_empty()
                            && p.profile_email == peer.profile_email)
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in stale_keys {
                if let Some(old) = map.remove(&k) {
                    stale_peers.push(old);
                }
            }
            map.insert(peer.id.clone(), Arc::clone(&peer));
        }
        // Hot-rebind idle pooled sessions, and invalidate busy sessions whose debuggers died with the old worker
        let mut sessions_to_close = Vec::new();
        if !stale_peers.is_empty() {
            if let Ok(sess_map) = hub.sessions.lock() {
                for sess in sess_map.values() {
                    let cur = sess.current_peer();
                    if !stale_peers.iter().any(|old| Arc::ptr_eq(old, &cur)) {
                        continue;
                    }
                    let (is_closed, is_empty) = sess
                        .state
                        .lock()
                        .map(|s| (s.closed, s.tabs.is_empty()))
                        .unwrap_or((true, true));
                    if is_closed {
                        continue;
                    }
                    if is_empty {
                        if let Ok(mut g) = sess.peer.lock() {
                            *g = Arc::clone(&peer);
                        }
                    } else {
                        sessions_to_close.push(Arc::clone(sess));
                    }
                }
            }
        }
        for sess in sessions_to_close {
            sess.close_with_reason("Extension service worker restarted");
        }
        for old in stale_peers {
            old.dispose(Some((1000, "Replaced by fresh connection")));
        }
    }

    let welcome = json!({
        "type": "welcome",
        "hubPid": std::process::id()
    })
    .to_string();
    let _ = tx.send(WsOutgoing::Text(welcome));
    hub.peer_notify.notify_waiters();

    while let Some(msg_res) = ws_source.next().await {
        let Ok(msg) = msg_res else {
            break;
        };
        match msg {
            Message::Text(t) => {
                if let Ok(val) = serde_json::from_str::<Value>(&t) {
                    peer.handle_message(&val);
                } else {
                    let _ = tx.send(WsOutgoing::Close(1003, "Invalid JSON".to_string()));
                    break;
                }
            }
            Message::Binary(b) => {
                if let Ok(val) = serde_json::from_slice::<Value>(&b) {
                    peer.handle_message(&val);
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    if let Ok(mut map) = hub.peers.lock() {
        if map.get(&peer.id).is_some_and(|cur| Arc::ptr_eq(cur, &peer)) {
            map.remove(&peer.id);
        }
    }
    peer.dispose(None);
    drop(tx);
    let _ = writer_task.await;
}

async fn handle_cdp_client_ws(
    session: Arc<CdpClientSession>,
    ws_stream: tokio_tungstenite::WebSocketStream<TcpStream>,
) {
    let (mut ws_sink, mut ws_source) = ws_stream.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<WsOutgoing>();

    let already_bound = {
        let Ok(mut st) = session.state.lock() else {
            return;
        };
        if st.closed || st.ws_tx.is_some() {
            true
        } else {
            st.ws_tx = Some(tx.clone());
            false
        }
    };
    if already_bound {
        let frame = CloseFrame {
            code: CloseCode::Policy,
            reason: "Session already bound".into(),
        };
        let _ = ws_sink.send(Message::Close(Some(frame))).await;
        return;
    }

    let writer_task = tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            match item {
                WsOutgoing::Text(text) => {
                    if ws_sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                WsOutgoing::Close(code, reason) => {
                    let frame = CloseFrame {
                        code: CloseCode::from(code),
                        reason: reason.into(),
                    };
                    let _ = ws_sink.send(Message::Close(Some(frame))).await;
                    let _ = ws_sink.close().await;
                    break;
                }
            }
        }
    });

    while let Some(msg_res) = ws_source.next().await {
        let Ok(msg) = msg_res else {
            break;
        };
        match msg {
            Message::Text(t) => {
                let s = Arc::clone(&session);
                let raw = t.to_string();
                tokio::spawn(async move {
                    s.on_cdp_client_message(&raw).await;
                });
            }
            Message::Binary(b) => {
                let s = Arc::clone(&session);
                let raw = String::from_utf8_lossy(&b).to_string();
                tokio::spawn(async move {
                    s.on_cdp_client_message(&raw).await;
                });
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    session.cleanup_on_disconnect().await;
    drop(tx);
    let _ = writer_task.await;
}

async fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&payload).await;
    let _ = stream.flush().await;
}

fn pick_peer(hub: &HubInner, email: &str, peer_id: &str) -> Option<Arc<ExtensionPeer>> {
    let clean_peer_id = peer_id.trim();
    let clean_email = email.trim().to_lowercase();
    let mut alive: Vec<Arc<ExtensionPeer>> = hub
        .peers
        .lock()
        .ok()?
        .values()
        .filter(|p| p.is_alive())
        .cloned()
        .collect();
    if alive.is_empty() {
        return None;
    }
    if !clean_peer_id.is_empty() {
        return alive.into_iter().find(|p| p.id == clean_peer_id);
    }
    if !clean_email.is_empty() {
        if let Some(exact) = alive.iter().find(|p| p.profile_email == clean_email) {
            return Some(Arc::clone(exact));
        }
        if alive.len() == 1 && alive[0].profile_email.is_empty() {
            return Some(Arc::clone(&alive[0]));
        }
        return None;
    }
    alive.sort_by_key(|p| std::cmp::Reverse(p.last_seen_at.load(Ordering::SeqCst)));
    alive.into_iter().next()
}

async fn wait_for_peer(
    hub: &HubInner,
    email: &str,
    wait_ms: u64,
    peer_id: &str,
) -> Option<Arc<ExtensionPeer>> {
    if let Some(p) = pick_peer(hub, email, peer_id) {
        return Some(p);
    }
    if wait_ms == 0 {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    while Instant::now() < deadline {
        let notified = hub.peer_notify.notified();
        if let Some(p) = pick_peer(hub, email, peer_id) {
            return Some(p);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        let step = rem
            .min(Duration::from_millis(250))
            .max(Duration::from_millis(25));
        let _ = tokio::time::timeout(step, notified).await;
        if let Some(p) = pick_peer(hub, email, peer_id) {
            return Some(p);
        }
    }
    None
}

async fn handle_http_control(
    hub: Arc<HubInner>,
    port: u16,
    stream: &mut TcpStream,
    parsed: ParsedHeaders,
    pathname: &str,
) {
    let content_len: usize = parsed
        .headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    if content_len > 256 * 1024 {
        write_http_json(
            stream,
            400,
            &json!({ "ok": false, "error": { "code": "HUB_ERROR", "message": "Payload too large" } }),
        )
        .await;
        return;
    }
    let total_needed = parsed.header_end + content_len;
    let mut raw_req = vec![0u8; total_needed];
    if tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut raw_req))
        .await
        .is_err()
    {
        return;
    }

    if parsed.headers.contains_key("origin") {
        write_http_json(
            stream,
            403,
            &json!({
                "ok": false,
                "error": {
                    "code": "FORBIDDEN",
                    "message": "Browser origins cannot access hub control API."
                }
            }),
        )
        .await;
        return;
    }

    let expected_auth = format!("Bearer {}", hub.client_token);
    if parsed.headers.get("authorization").map(String::as_str) != Some(expected_auth.as_str()) {
        write_http_json(
            stream,
            401,
            &json!({
                "ok": false,
                "error": {
                    "code": "UNAUTHORIZED",
                    "message": "Invalid client token."
                }
            }),
        )
        .await;
        return;
    }

    let body_slice = &raw_req[parsed.header_end..];
    let parse_json_body = || -> Result<Value, AgyError> {
        if body_slice.is_empty() {
            Ok(json!({}))
        } else {
            serde_json::from_slice::<Value>(body_slice)
                .map_err(|e| AgyError::new("HUB_ERROR", format!("Invalid JSON body: {e}")))
        }
    };

    if parsed.method == "GET" && pathname == "/health" {
        let alive: Vec<Value> = hub
            .peers
            .lock()
            .map(|m| {
                m.values()
                    .filter(|p| p.is_alive())
                    .map(|p| {
                        json!({
                            "id": p.id,
                            "email": p.profile_email,
                            "version": p.version,
                            "product": p.product
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        write_http_json(
            stream,
            200,
            &json!({
                "ok": true,
                "pid": std::process::id(),
                "port": port,
                "hubVersion": env!("CARGO_PKG_VERSION"),
                "extensionCount": alive.len(),
                "profiles": alive
            }),
        )
        .await;
        return;
    }

    if parsed.method == "POST" && pathname == "/shutdown" {
        write_http_json(stream, 200, &json!({ "ok": true, "shuttingDown": true })).await;
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(80)).await;
            std::process::exit(0);
        });
        return;
    }

    if parsed.method == "POST" && pathname == "/reload-extension" {
        let body = match parse_json_body() {
            Ok(b) => b,
            Err(e) => {
                write_http_json(
                    stream,
                    400,
                    &json!({ "ok": false, "error": { "code": e.code, "message": e.message } }),
                )
                .await;
                return;
            }
        };
        let filter_email = body
            .get("email")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let filter_peer_id = body
            .get("peerId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        let targets: Vec<Arc<ExtensionPeer>> = hub
            .peers
            .lock()
            .map(|m| {
                m.values()
                    .filter(|p| p.is_alive())
                    .filter(|p| filter_peer_id.is_empty() || p.id == filter_peer_id)
                    .filter(|p| filter_email.is_empty() || p.profile_email == filter_email)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let mut details = Vec::with_capacity(targets.len());
        let mut reloaded_count = 0usize;
        let mut manual_required_count = 0usize;
        for peer in targets {
            let email = peer.profile_email.clone();
            let ver = peer.version.clone();
            match peer.rpc("agy.reloadExtension", json!({}), 2500).await {
                Ok(res) => {
                    reloaded_count += 1;
                    details.push(json!({
                        "peerId": peer.id,
                        "email": email,
                        "version": ver,
                        "reloaded": true,
                        "result": res
                    }));
                }
                Err(err) => {
                    manual_required_count += 1;
                    details.push(json!({
                        "peerId": peer.id,
                        "email": email,
                        "version": ver,
                        "reloaded": false,
                        "manualRequired": true,
                        "error": err.message
                    }));
                }
            }
        }

        write_http_json(
            stream,
            200,
            &json!({
                "ok": true,
                "reloadedCount": reloaded_count,
                "manualRequiredCount": manual_required_count,
                "details": details
            }),
        )
        .await;
        return;
    }

    if parsed.method == "POST" && pathname == "/sessions" {
        let body = match parse_json_body() {
            Ok(b) => b,
            Err(e) => {
                write_http_json(
                    stream,
                    400,
                    &json!({ "ok": false, "error": { "code": e.code, "message": e.message } }),
                )
                .await;
                return;
            }
        };
        let email = body.get("email").and_then(Value::as_str).unwrap_or("");
        let peer_id = body.get("peerId").and_then(Value::as_str).unwrap_or("");
        let wait_ms = body
            .get("waitMs")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .clamp(0.0, 8000.0) as u64;

        let Some(peer) = wait_for_peer(&hub, email, wait_ms, peer_id).await else {
            write_http_json(
                stream,
                404,
                &json!({
                    "ok": false,
                    "error": {
                        "code": "EXTENSION_NOT_CONNECTED",
                        "message": "AGY Chrome Extension is not connected for the requested profile."
                    }
                }),
            )
            .await;
            return;
        };

        let session_token = random_hex(24);
        let session = CdpClientSession::new(
            session_token.clone(),
            Arc::clone(&peer),
            email.to_string(),
            Arc::downgrade(&hub),
            Arc::downgrade(&hub.sessions),
        );
        if let Ok(mut map) = hub.sessions.lock() {
            map.insert(session_token.clone(), session);
        }
        write_http_json(
            stream,
            200,
            &json!({
                "ok": true,
                "sessionToken": session_token,
                "cdpWsUrl": format!("ws://127.0.0.1:{port}/cdp/{session_token}"),
                "profileEmail": peer.profile_email,
                "extensionVersion": peer.version
            }),
        )
        .await;
        return;
    }

    if parsed.method == "POST" {
        if let Some((tok, action)) = parse_session_action_path(pathname) {
            let session_opt = hub.sessions.lock().ok().and_then(|m| m.get(tok).cloned());
            let Some(session) = session_opt else {
                write_http_json(
                    stream,
                    404,
                    &json!({
                        "ok": false,
                        "error": {
                            "code": "SESSION_NOT_FOUND",
                            "message": "Extension CDP session not found."
                        }
                    }),
                )
                .await;
                return;
            };
            if session.is_closed() {
                write_http_json(
                    stream,
                    404,
                    &json!({
                        "ok": false,
                        "error": {
                            "code": "SESSION_NOT_FOUND",
                            "message": "Extension CDP session not found."
                        }
                    }),
                )
                .await;
                return;
            }

            let body = match parse_json_body() {
                Ok(b) => b,
                Err(e) => {
                    write_http_json(
                        stream,
                        400,
                        &json!({ "ok": false, "error": { "code": e.code, "message": e.message } }),
                    )
                    .await;
                    return;
                }
            };

            let outcome: Result<(u16, Value), AgyError> = match action {
                "list-user-tabs" => match session.resolve_peer() {
                    Ok(peer) => peer
                        .rpc("agy.listUserTabs", json!({}), 12000)
                        .await
                        .map(|res| {
                            let tabs = res.get("tabs").cloned().unwrap_or_else(|| json!([]));
                            (200, json!({ "ok": true, "tabs": tabs }))
                        }),
                    Err(e) => Err(e),
                },
                "claim-user-tab" => session.claim_user_tab(&body).await.map(|mut claimed| {
                    if let Some(obj) = claimed.as_object_mut() {
                        obj.insert("ok".to_string(), Value::Bool(true));
                    }
                    (200, claimed)
                }),
                "release-preserved" => {
                    session.release_preserved_tabs(&body).await.map(|mut rel| {
                        if let Some(obj) = rel.as_object_mut() {
                            obj.insert("ok".to_string(), Value::Bool(true));
                        }
                        (200, rel)
                    })
                }
                "tab-group-info" => {
                    let mut tab_id = body.get("tabId").and_then(Value::as_i64);
                    if tab_id.is_none() {
                        if let Some(want_url) = body.get("url").and_then(Value::as_str) {
                            if let Ok(st) = session.state.lock() {
                                for rec in st.tabs.values() {
                                    if rec.target_info.get("url").and_then(Value::as_str)
                                        == Some(want_url)
                                    {
                                        tab_id = Some(rec.tab_id);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if tab_id.is_none() {
                        if let Ok(st) = session.state.lock() {
                            if st.tabs.len() == 1 {
                                tab_id = st.tabs.keys().next().copied();
                            }
                        }
                    }
                    match tab_id {
                        None => Ok((
                            400,
                            json!({
                                "ok": false,
                                "error": {
                                    "code": "TAB_NOT_FOUND",
                                    "message": "No matching attached tabId."
                                }
                            }),
                        )),
                        Some(tid) => match session.resolve_peer() {
                            Ok(peer) => peer
                                .rpc("agy.getTabGroupInfo", json!({ "tabId": tid }), 8000)
                                .await
                                .map(|group_info| {
                                    (200, json!({ "ok": true, "groupInfo": group_info }))
                                }),
                            Err(e) => Err(e),
                        },
                    }
                }
                _ => Ok((
                    404,
                    json!({
                        "ok": false,
                        "error": {
                            "code": "NOT_FOUND",
                            "message": "Unknown endpoint."
                        }
                    }),
                )),
            };

            match outcome {
                Ok((status, payload)) => write_http_json(stream, status, &payload).await,
                Err(err) => {
                    let mut err_obj = serde_json::Map::new();
                    err_obj.insert("code".to_string(), Value::String(err.code));
                    err_obj.insert("message".to_string(), Value::String(err.message));
                    if let Some(det) = err.details {
                        err_obj.insert("details".to_string(), det);
                    }
                    write_http_json(
                        stream,
                        400,
                        &json!({
                            "ok": false,
                            "error": Value::Object(err_obj)
                        }),
                    )
                    .await;
                }
            }
            return;
        }
    }

    write_http_json(
        stream,
        404,
        &json!({
            "ok": false,
            "error": {
                "code": "NOT_FOUND",
                "message": "Unknown endpoint."
            }
        }),
    )
    .await;
}

/// Performs a raw loopback HTTP/1.1 request returning `(status_code, parsed_json)`.
pub async fn loopback_http_json(
    base_url: &str,
    path: &str,
    method: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
    timeout_ms: u64,
) -> AgyResult<(u16, Value)> {
    let parsed_url = Url::parse(&format!("{}{}", base_url.trim_end_matches('/'), path))
        .map_err(|e| AgyError::invalid_argument(format!("Invalid loopback HTTP URL: {e}")))?;
    let host = parsed_url.host_str().unwrap_or("127.0.0.1");
    let port = parsed_url.port_or_known_default().unwrap_or(80);
    let req_path = match parsed_url.query() {
        Some(q) => format!("{}?{q}", parsed_url.path()),
        None => parsed_url.path().to_string(),
    };

    let body_bytes = match body {
        Some(b) => serde_json::to_vec(b)
            .map_err(|e| AgyError::new("HTTP_ERROR", format!("Serialize body failed: {e}")))?,
        None => Vec::new(),
    };

    let work = async {
        let mut stream = TcpStream::connect((host, port))
            .await
            .map_err(|e| AgyError::new("HTTP_CONNECT_FAILED", format!("Connect failed: {e}")))?;
        let _ = stream.set_nodelay(true);

        let mut req =
            format!("{method} {req_path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n");
        for (k, v) in headers {
            req.push_str(k);
            req.push_str(": ");
            req.push_str(v);
            req.push_str("\r\n");
        }
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
        }
        req.push_str("\r\n");

        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| AgyError::new("HTTP_ERROR", format!("Write headers failed: {e}")))?;
        if !body_bytes.is_empty() {
            stream
                .write_all(&body_bytes)
                .await
                .map_err(|e| AgyError::new("HTTP_ERROR", format!("Write body failed: {e}")))?;
        }
        stream
            .flush()
            .await
            .map_err(|e| AgyError::new("HTTP_ERROR", format!("Flush failed: {e}")))?;

        let mut resp = Vec::with_capacity(4096);
        let mut buf = [0u8; 4096];
        let mut header_end: Option<usize> = None;
        let mut expected_total: Option<usize> = None;
        let mut chunked_header = false;

        loop {
            let n = stream
                .read(&mut buf)
                .await
                .map_err(|e| AgyError::new("HTTP_ERROR", format!("Read response failed: {e}")))?;
            if n == 0 {
                break;
            }
            resp.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = resp.windows(4).position(|w| w == b"\r\n\r\n") {
                    let body_start = pos + 4;
                    header_end = Some(pos);
                    if let Ok(h_str) = std::str::from_utf8(&resp[..pos]) {
                        for line in h_str.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                let k_trim = k.trim();
                                if k_trim.eq_ignore_ascii_case("content-length") {
                                    if let Ok(cl) = v.trim().parse::<usize>() {
                                        expected_total = Some(body_start + cl);
                                    }
                                } else if k_trim.eq_ignore_ascii_case("transfer-encoding")
                                    && v.to_ascii_lowercase().contains("chunked")
                                {
                                    chunked_header = true;
                                }
                            }
                        }
                    }
                }
            }
            if let Some(total) = expected_total {
                if resp.len() >= total {
                    resp.truncate(total);
                    break;
                }
            } else if chunked_header && header_end.is_some() && resp.ends_with(b"0\r\n\r\n") {
                break;
            }
        }

        let Some(split_pos) = header_end.or_else(|| resp.windows(4).position(|w| w == b"\r\n\r\n"))
        else {
            return Err(AgyError::new("HTTP_ERROR", "Malformed HTTP response"));
        };
        let head_str = std::str::from_utf8(&resp[..split_pos])
            .map_err(|_| AgyError::new("HTTP_ERROR", "Invalid UTF-8 in HTTP headers"))?;
        let status_line = head_str.lines().next().unwrap_or("");
        let status_code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(500);
        let raw_body = &resp[split_pos + 4..];

        // Decode chunked transfer encoding if present (e.g. Chrome /json/version)
        let is_chunked = head_str.lines().any(|l| {
            l.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
            })
        });
        let decoded_body = if is_chunked {
            decode_chunked_body(raw_body)
        } else {
            raw_body.to_vec()
        };

        let json_val = serde_json::from_slice::<Value>(&decoded_body).unwrap_or(Value::Null);
        Ok((status_code, json_val))
    };

    tokio::time::timeout(Duration::from_millis(timeout_ms), work)
        .await
        .map_err(|_| AgyError::new("HTTP_TIMEOUT", "Loopback HTTP request timed out."))?
}

fn decode_chunked_body(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < raw.len() {
        let Some(rel_end) = raw[idx..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&raw[idx..idx + rel_end]).unwrap_or("");
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex_part, 16) else {
            break;
        };
        idx += rel_end + 2;
        if chunk_len == 0 {
            break;
        }
        let end = (idx + chunk_len).min(raw.len());
        out.extend_from_slice(&raw[idx..end]);
        idx = (end + 2).min(raw.len());
    }
    out
}

async fn hub_fetch(
    info: &HubInfo,
    path: &str,
    method: &str,
    body: Option<&Value>,
    timeout_ms: u64,
) -> AgyResult<Value> {
    let auth = format!("Bearer {}", info.client_token);
    let (_status, val) = loopback_http_json(
        &info.http_url,
        path,
        method,
        &[("Authorization", &auth)],
        body,
        timeout_ms,
    )
    .await?;
    Ok(val)
}

/// Reads `%LOCALAPPDATA%\agy-computer-use\extension-hub.json` and verifies `/health` is alive.
pub async fn read_alive_hub_state() -> Option<HubInfo> {
    let file = hub_state_file_path();
    let raw = fs::read_to_string(&file).ok()?;
    let mut state: HubInfo = serde_json::from_str(&raw).ok()?;
    if state.http_url.is_empty()
        || state.client_token.is_empty()
        || state.ext_ws_url.is_empty()
        || state.ext_token.is_empty()
    {
        return None;
    }
    let health = hub_fetch(&state, "/health", "GET", None, 700).await.ok()?;
    if health.get("ok").and_then(Value::as_bool) == Some(true) {
        state.health = Some(health);
        Some(state)
    } else {
        None
    }
}

/// Ensures the persistent local `ExtensionRelayHub` daemon is running (reusing an existing alive daemon
/// of the same binary version, or seamlessly rolling forward to `<current_exe> --extension-hub-daemon`).
pub async fn ensure_extension_hub() -> AgyResult<HubInfo> {
    let _ = ensure_native_messaging_host_registered(false, None);
    if let Some(existing) = read_alive_hub_state().await {
        let running_ver = existing
            .health
            .as_ref()
            .and_then(|h| h.get("hubVersion"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if running_ver == env!("CARGO_PKG_VERSION") {
            return Ok(existing);
        }
        // Outdated background hub daemon detected after an update: request graceful shutdown
        // (and fall back to terminating its PID for pre-1.4.0 daemons without `/shutdown`).
        let old_pid = existing
            .health
            .as_ref()
            .and_then(|h| h.get("pid"))
            .and_then(Value::as_u64);
        let _ = hub_fetch(&existing, "/shutdown", "POST", Some(&json!({})), 600).await;
        tokio::time::sleep(Duration::from_millis(160)).await;
        if read_alive_hub_state().await.is_some() {
            if let Some(pid) = old_pid {
                if pid > 0 && pid != u64::from(std::process::id()) {
                    let mut kill_cmd = Command::new("taskkill.exe");
                    kill_cmd
                        .args(["/PID", &pid.to_string(), "/F"])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null());
                    #[cfg(windows)]
                    kill_cmd.creation_flags(CREATE_NO_WINDOW);
                    let _ = kill_cmd.status();
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
        }
    }

    let dir = agy_app_data_dir();
    let _ = fs::create_dir_all(&dir);

    let exe = env::current_exe().map_err(|e| {
        AgyError::new(
            "HUB_ERROR",
            format!("Cannot resolve current executable for hub daemon: {e}"),
        )
    })?;

    crate::util::spawn_detached_no_inherit(&exe, &["--extension-hub-daemon"]).map_err(|e| {
        AgyError::new(
            "HUB_ERROR",
            format!("Failed spawning ExtensionRelayHub daemon: {e}"),
        )
    })?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(ready) = read_alive_hub_state().await {
            return Ok(ready);
        }
        tokio::time::sleep(Duration::from_millis(90)).await;
    }

    Err(AgyError::new(
        "HUB_ERROR",
        "Failed to start AGY Extension Relay Hub daemon.",
    ))
}

/// Entrypoint for `agy-computer-use.exe --extension-hub-daemon`.
pub async fn run_extension_hub_daemon() -> AgyResult<()> {
    if read_alive_hub_state().await.is_some() {
        return Ok(());
    }
    let mut hub = ExtensionRelayHub::new(ExtensionRelayHubOptions::default());
    let mut started = hub.start(0).await?;
    started.started_at = Some(format!("{}", now_epoch_ms()));

    let file = hub_state_file_path();
    if let Some(parent) = file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let pretty = serde_json::to_string_pretty(&started)
        .map_err(|e| AgyError::new("HUB_ERROR", format!("Serialize hub state failed: {e}")))?;
    fs::write(&file, format!("{pretty}\n"))
        .map_err(|e| AgyError::new("HUB_ERROR", format!("Write hub state failed: {e}")))?;

    let _ = tokio::signal::ctrl_c().await;
    hub.stop().await;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ExtensionHubClient {
    pub hub_info: HubInfo,
}

impl ExtensionHubClient {
    pub async fn connect(custom: Option<HubInfo>) -> AgyResult<Self> {
        let info = match custom {
            Some(c) => c,
            None => ensure_extension_hub().await?,
        };
        Ok(Self { hub_info: info })
    }

    pub async fn health(&self) -> AgyResult<Value> {
        hub_fetch(&self.hub_info, "/health", "GET", None, 1500).await
    }

    pub async fn create_cdp_session(
        &self,
        email: &str,
        peer_id: &str,
        wait_ms: u64,
    ) -> AgyResult<Value> {
        let mut body = serde_json::Map::new();
        body.insert("email".to_string(), Value::String(email.to_string()));
        if !peer_id.is_empty() {
            body.insert("peerId".to_string(), Value::String(peer_id.to_string()));
        }
        body.insert("waitMs".to_string(), json!(wait_ms));
        hub_fetch(
            &self.hub_info,
            "/sessions",
            "POST",
            Some(&Value::Object(body)),
            3500.max(wait_ms + 2000),
        )
        .await
    }

    pub async fn list_user_tabs(&self, session_token: &str) -> AgyResult<Value> {
        hub_fetch(
            &self.hub_info,
            &format!("/sessions/{session_token}/list-user-tabs"),
            "POST",
            Some(&json!({})),
            6000,
        )
        .await
    }

    pub async fn claim_user_tab(
        &self,
        session_token: &str,
        tab_id: i64,
        expected_url: &str,
        expected_title: &str,
    ) -> AgyResult<Value> {
        hub_fetch(
            &self.hub_info,
            &format!("/sessions/{session_token}/claim-user-tab"),
            "POST",
            Some(&json!({
                "tabId": tab_id,
                "expectedUrl": expected_url,
                "expectedTitle": expected_title
            })),
            8000,
        )
        .await
    }

    pub async fn release_preserved_tabs(&self, session_token: &str) -> AgyResult<Value> {
        hub_fetch(
            &self.hub_info,
            &format!("/sessions/{session_token}/release-preserved"),
            "POST",
            Some(&json!({})),
            5000,
        )
        .await
    }

    pub async fn get_tab_group_info(&self, session_token: &str, query: &Value) -> AgyResult<Value> {
        hub_fetch(
            &self.hub_info,
            &format!("/sessions/{session_token}/tab-group-info"),
            "POST",
            Some(query),
            5000,
        )
        .await
    }
}

/// Sends a reload request to all Chrome extension peers currently connected to `ExtensionRelayHub`.
pub async fn reload_connected_extensions() -> AgyResult<Value> {
    let Some(hub) = read_alive_hub_state().await else {
        return Ok(json!({
            "ok": false,
            "hubAlive": false,
            "reloadedCount": 0,
            "message": "ExtensionRelayHub is not running or Chrome extension is not connected."
        }));
    };
    hub_fetch(&hub, "/reload-extension", "POST", Some(&json!({})), 4000).await
}
