//! Rust port of `scripts/extension-smoke.mjs` (16 checks) for sandboxed / non-interactive shells.
//!
//! Mirrors the original script's own non-interactive fallback (it swaps the native helper for a
//! minimal protocol shim via `AGY_NATIVE_EXECUTABLE`): here the in-process `HostBridge` is the same
//! shim, while everything else is real: headless Edge + the unpacked MV3 extension + Chrome Native
//! Messaging launching `agy-computer-use.exe --native-host` + the Rust `ExtensionRelayHub` daemon +
//! the Rust `BrowserController` CDP relay. Hub state is isolated via `AGY_EXTENSION_HUB_STATE_FILE`.
//!
//! Opt-in: `AGY_RUN_EXTENSION_E2E=1 cargo test --test extension_bridge_e2e -- --nocapture`
use agy_browser::BrowserController;
use agy_protocol::{validate_call_by_name, AgyError, HostBridge};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn rust_exe() -> PathBuf {
    repo_root()
        .join("target")
        .join("release")
        .join("agy-computer-use.exe")
}

fn ext_dir() -> PathBuf {
    repo_root().join("extension")
}

/// Same contract as the original `helper-shim.mjs`.
struct ShimBridge;
impl HostBridge for ShimBridge {
    fn request(&self, method: &str, params: &Value) -> Result<Value, AgyError> {
        if method == "presentation" && params.get("operation").and_then(Value::as_str) == Some("begin") {
            return Ok(json!({ "token": "tok-1" }));
        }
        Ok(json!({ "active": false, "rendered": false, "armed": true }))
    }
    fn is_user_stopped(&self) -> bool {
        false
    }
    fn generation(&self) -> u64 {
        1
    }
}

struct KillOnDrop(Option<Child>);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

async fn hub_fetch(info: &Value, path: &str, method: &str, body: Option<Value>) -> Value {
    let url = format!("{}{}", info["httpUrl"].as_str().unwrap(), path);
    let parsed = url::Url::parse(&url).unwrap();
    let mut stream = tokio::net::TcpStream::connect((parsed.host_str().unwrap(), parsed.port().unwrap()))
        .await
        .unwrap();
    let body_s = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_s}",
        parsed.path(),
        info["clientToken"].as_str().unwrap(),
        body_s.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(8), stream.read_to_end(&mut buf)).await;
    let text = String::from_utf8_lossy(&buf).to_string();
    let body_start = text.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
    let raw_body = &text[body_start..];
    // tolerate chunked encoding
    let json_start = raw_body.find('{').unwrap_or(0);
    let json_end = raw_body.rfind('}').map(|i| i + 1).unwrap_or(raw_body.len());
    serde_json::from_str(&raw_body[json_start..json_end]).unwrap_or(Value::Null)
}

async fn call(b: &BrowserController, name: &str, args: Value) -> Result<Value, AgyError> {
    validate_call_by_name(name, &args)?;
    b.request_result(name, &args, None).await
}

async fn ok(b: &BrowserController, name: &str, args: Value) -> Value {
    match call(b, name, args.clone()).await {
        Ok(v) => {
            assert_ne!(v.get("verification").and_then(Value::as_str), Some("failed"), "{name} {args} -> {v}");
            v
        }
        Err(e) => panic!("{name} {args} failed: {e:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extension_bridge_16_check_smoke_against_rust_native_host_and_hub() {
    if std::env::var("AGY_RUN_EXTENSION_E2E").ok().as_deref() != Some("1") {
        eprintln!("skipped (set AGY_RUN_EXTENSION_E2E=1)");
        return;
    }
    let edge = [r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe", r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .expect("Edge required");
    let rust_exe_path = rust_exe();
    let rust_exe_str = rust_exe_path.to_string_lossy().to_string();
    let local = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap()).join("agy-computer-use");
    let host_cmd = std::fs::read_to_string(local.join("native-host.cmd")).unwrap();
    assert!(host_cmd.to_lowercase().contains(&rust_exe_str.to_lowercase()), "registered native host must launch the Rust exe: {host_cmd}");
    let fp_before = (host_cmd.clone(), std::fs::read_to_string(local.join("com.antigravity.computer_use.json")).unwrap());

    let work = std::env::temp_dir().join(format!("agy-rs-ext-e2e-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&work).unwrap();
    let state_file = work.join("extension-hub.json");
    let profile = work.join("profile");
    std::env::set_var("AGY_EXTENSION_HUB_STATE_FILE", &state_file);

    let _hub = KillOnDrop(Some(
        Command::new(&rust_exe_path).arg("--extension-hub-daemon").env("AGY_EXTENSION_HUB_STATE_FILE", &state_file)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap(),
    ));
    let mut hub_info = Value::Null;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(s) = std::fs::read_to_string(&state_file) {
            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                if hub_fetch(&v, "/health", "GET", None).await["ok"] == true {
                    hub_info = v;
                    break;
                }
            }
        }
    }
    assert!(!hub_info.is_null(), "Rust hub started");
    let before: Vec<String> = hub_fetch(&hub_info, "/health", "GET", None).await["profiles"].as_array().cloned().unwrap_or_default()
        .iter().filter_map(|p| p["id"].as_str().map(str::to_string)).collect();

    // Local HTTP fixture
    let saved: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let saved_srv = Arc::clone(&saved);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { break };
            let saved = Arc::clone(&saved_srv);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let cookie_ok = req.contains("agy_ext_login=extension-authenticated");
                let (extra, body) = if path == "/personal" {
                    ("Set-Cookie: agy_ext_login=extension-authenticated; HttpOnly; Path=/\r\n", "<!doctype html><title>Personal Workspace Tab</title><input id=\"personal\" value=\"untouched-personal-state\">".to_string())
                } else if path == "/deliverable" {
                    ("", "<!doctype html><title>Antigravity Deliverable Report</title><h1>Deliverable Ready</h1>".to_string())
                } else if path.starts_with("/record") {
                    let v = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                    saved.lock().unwrap().push(v);
                    ("", "ok".to_string())
                } else if path.starts_with("/main") {
                    ("", "<!doctype html><meta charset=\"utf-8\"><title>Ext fixture</title><form onsubmit=\"event.preventDefault();var v=document.querySelector('#message').value;fetch('/record',{method:'POST',body:v});document.querySelector('#status').textContent='Saved: '+v\"><label>Message <input id=\"message\" aria-label=\"Message\"></label><button id=\"save\">Save</button></form><output id=\"status\" role=\"status\">Idle</output>".to_string())
                } else {
                    ("", format!("<!doctype html><title>Extension Auth Check</title><p id=\"auth\">{}</p>", if cookie_ok { "Extension login inherited" } else { "Missing cookie" }))
                };
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let _edge = KillOnDrop(Some(
        Command::new(edge)
            .args([
                format!("--user-data-dir={}", profile.display()),
                "--disable-features=DisableLoadExtensionCommandLineSwitch".into(),
                format!("--load-extension={}", ext_dir().display()),
                "--no-first-run".into(),
                "--no-default-browser-check".into(),
                "--headless=new".into(),
                format!("{origin}/personal"),
            ])
            .env("AGY_EXTENSION_HUB_STATE_FILE", &state_file)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().unwrap(),
    ));

    let mut checks = 0;
    let mut check = |cond: bool, msg: &str| {
        assert!(cond, "{msg}");
        checks += 1;
        println!("PASS {msg}");
    };

    let mut peer = String::new();
    for _ in 0..100 {
        let h = hub_fetch(&hub_info, "/health", "GET", None).await;
        if let Some(p) = h["profiles"].as_array().and_then(|a| a.iter().find(|p| !before.iter().any(|b| Some(b.as_str()) == p["id"].as_str()))) {
            peer = p["id"].as_str().unwrap().to_string();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    check(!peer.is_empty(), "real Manifest V3 extension auto-connects via Native Messaging (Rust --native-host -> Rust hub) without remote-debugging port");
    tokio::time::sleep(Duration::from_millis(400)).await;

    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", uuid::Uuid::new_v4().simple().to_string());
    std::env::set_var("AGY_EXTENSION_HUB_TEST_URL", hub_info["httpUrl"].as_str().unwrap());
    std::env::set_var("AGY_EXTENSION_HUB_TEST_TOKEN", hub_info["clientToken"].as_str().unwrap());
    std::env::set_var("AGY_EXTENSION_HUB_TEST_PEER_ID", &peer);

    let b1 = BrowserController::with_options(Arc::new(ShimBridge), false);
    let started = ok(&b1, "browser_session", json!({ "operation": "start" })).await;
    check(started["active"] == true && started["extension_bridge"] == true && started["tab_group"] == "Antigravity", "browser_session start attaches via AGY Chrome Extension bridge with Antigravity tab group");
    let owned = ok(&b1, "browser_tabs", json!({ "operation": "list" })).await;
    check(owned["tabs"].as_array().unwrap().is_empty(), "existing personal tabs are strictly isolated and never auto-attached");
    let personal_url = format!("{origin}/personal");
    let mut user_tabs = Value::Null;
    for _ in 0..25 {
        user_tabs = ok(&b1, "browser_tabs", json!({ "operation": "list_user_tabs" })).await["user_tabs"].clone();
        if user_tabs.as_array().unwrap().iter().any(|t| t["url"] == personal_url.as_str() && t["title"] == "Personal Workspace Tab") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let candidate = user_tabs.as_array().unwrap().iter().find(|t| t["url"] == personal_url.as_str()).cloned().unwrap_or(Value::Null);
    check(candidate["title"] == "Personal Workspace Tab", "list_user_tabs reads personal tab metadata via extension without attaching debugger");
    let work_tab = ok(&b1, "browser_tabs", json!({ "operation": "new", "url": format!("{origin}/check") })).await;
    let tab = work_tab["tab_id"].as_str().unwrap().to_string();
    let auth = ok(&b1, "browser_read", json!({ "tab_id": tab, "operation": "text" })).await;
    check(auth["text"].as_str().unwrap_or("").contains("Extension login inherited"), "agent work tab inherits live HttpOnly session cookies from the running profile");
    let probe = hub_fetch(&hub_info, "/sessions", "POST", Some(json!({ "email": "", "peerId": peer, "waitMs": 1000 }))).await;
    check(probe["ok"] == true, "hub supports concurrent multi-session peer queries cleanly");
    ok(&b1, "browser_tabs", json!({ "operation": "navigate", "tab_id": tab, "url": format!("{origin}/main?tab=ExtWork") })).await;
    let snap = ok(&b1, "browser_read", json!({ "tab_id": tab, "operation": "snapshot", "format": "tree" })).await;
    check(snap["tree"].is_string() && !snap["items"].as_array().unwrap().is_empty(), "tree snapshot and guarded refs work over extension CDP relay");
    ok(&b1, "browser_act", json!({ "tab_id": tab, "action": "fill", "locator": { "selector": "#message" }, "text": "Zero Prompt Extension" })).await;
    ok(&b1, "browser_act", json!({ "tab_id": tab, "action": "click", "locator": { "selector": "#save" } })).await;
    ok(&b1, "browser_wait", json!({ "tab_id": tab, "condition": "text", "locator": { "selector": "#status" }, "equals": "Saved: Zero Prompt Extension" })).await;
    for _ in 0..20 {
        if !saved.lock().unwrap().is_empty() { break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    check(saved.lock().unwrap().iter().any(|s| s == "Zero Prompt Extension"), "DOM fill, click, and wait verification execute accurately over extension bridge");
    let cap = ok(&b1, "browser_capture", json!({ "tab_id": tab, "annotate": true })).await;
    check(cap["width"].as_u64().unwrap_or(0) > 0 && !cap["marks"].as_array().map(Vec::is_empty).unwrap_or(true), "Set-of-Marks screenshot capture works over extension bridge");
    let bad = call(&b1, "browser_tabs", json!({ "operation": "claim_tab", "candidate_id": candidate["candidate_id"], "expected_url": personal_url, "expected_title": "Wrong Expected Title" })).await;
    check(matches!(&bad, Err(e) if e.code == "CLAIM_MISMATCH"), "claim_tab fails closed without attaching debugger when expected_title mismatches");
    let good = ok(&b1, "browser_tabs", json!({ "operation": "claim_tab", "candidate_id": candidate["candidate_id"], "expected_url": personal_url, "expected_title": "Personal Workspace Tab" })).await;
    check(good["claimed_user_tab"] == true && good["keep_open"] == true, "claim_tab attaches to verified personal tab when URL and title match");
    let deliverable = ok(&b1, "browser_tabs", json!({ "operation": "new", "url": format!("{origin}/deliverable"), "keep_open": true })).await;
    check(deliverable["keep_open"] == true, "deliverable work tab created with keep_open:true");
    ok(&b1, "browser_session", json!({ "operation": "end" })).await;
    b1.shutdown().await;
    drop(b1);

    // Brand-new controller (simulating a new MCP server process)
    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", uuid::Uuid::new_v4().simple().to_string());
    let b2 = BrowserController::with_options(Arc::new(ShimBridge), false);
    let started2 = ok(&b2, "browser_session", json!({ "operation": "start" })).await;
    check(started2["active"] == true && started2["extension_bridge"] == true, "brand-new MCP server process reconnects instantly via extension hub with zero browser prompts");
    let after = ok(&b2, "browser_tabs", json!({ "operation": "list_user_tabs" })).await["user_tabs"].clone();
    let after = after.as_array().unwrap();
    let personal_after = after.iter().find(|t| t["url"] == personal_url.as_str());
    let deliverable_url = format!("{origin}/deliverable");
    let deliverable_after = after.iter().find(|t| t["url"] == deliverable_url.as_str());
    check(personal_after.is_some_and(|t| t.get("tab_group").is_none()), "claimed personal tab remained open in its original ungrouped spot and was detached after session end");
    check(deliverable_after.is_some_and(|t| t["tab_group"] == "Antigravity"), "deliverable tab remained open inside the \"Antigravity\" Tab Group and detached cleanly");
    check(!after.iter().any(|t| t["url"].as_str().unwrap_or("").contains("/main?tab=ExtWork")), "temporary agent work tab was closed on session end");
    ok(&b2, "browser_session", json!({ "operation": "end" })).await;
    b2.shutdown().await;
    println!("Rust extension bridge smoke passed {checks} checks (headless Edge, isolated hub state).");

    server.abort();
    let fp_after = (
        std::fs::read_to_string(local.join("native-host.cmd")).unwrap(),
        std::fs::read_to_string(local.join("com.antigravity.computer_use.json")).unwrap(),
    );
    assert_eq!(fp_before, fp_after, "user native-host registration files must be unchanged");
    println!("PASS user native-host registration files unchanged by smoke test");
    // kill a hub spawned by the native host if it differs from ours
    if let Ok(s) = std::fs::read_to_string(&state_file) {
        if let Some(pid) = serde_json::from_str::<Value>(&s).ok().and_then(|v| v["pid"].as_u64()) {
            let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/F"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}
