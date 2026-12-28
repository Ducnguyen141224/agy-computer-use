use agy_browser::{
    browser_url, build_diacritic_regex_pattern, encode_native_message, find_chrome_executable,
    find_chrome_profiles_with_extension, find_edge_executable,
    is_extension_installed_in_chrome_profile, loopback_http_json, read_native_message_from,
    BrowserController, CdpConnection, ChromeProfileInfo, ExtensionHubClient, ExtensionRelayHub,
    ExtensionRelayHubOptions, AGY_EXTENSION_ID, AGY_EXTENSION_ORIGIN,
};
use agy_protocol::{decode_png, AgyError, HostBridge, NoopHostBridge};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn env_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

// ============================================================================
// 1. URL Guard, Native Messaging Framing, Diacritic Regex & Profile Discovery
// ============================================================================

#[test]
fn url_guard_rejects_local_files_scripts_relative_urls_and_embedded_credentials() {
    for bad in [
        "file:///C:/Windows/win.ini",
        "javascript:alert(1)",
        "data:text/html,test",
        "chrome://settings",
        "/relative",
        "https://user:secret@example.com/",
    ] {
        let res = browser_url(bad);
        assert!(res.is_err(), "expected {bad} to fail browser_url");
        assert_eq!(res.unwrap_err().code, "INVALID_URL");
    }
    assert_eq!(browser_url("about:blank").unwrap(), "about:blank");
    assert_eq!(
        browser_url("https://example.com").unwrap(),
        "https://example.com/"
    );
}

#[test]
fn native_messaging_4byte_le_framing_roundtrips_and_enforces_size_limit() {
    let payload = json!({
        "ok": true,
        "wsUrl": "ws://127.0.0.1:54321/extension",
        "token": "abc123",
        "hubPid": 4242
    });
    let encoded = encode_native_message(&payload).unwrap();
    let expected_body_len = (encoded.len() - 4) as u32;
    assert_eq!(
        u32::from_le_bytes([encoded[0], encoded[1], encoded[2], encoded[3]]),
        expected_body_len
    );

    let mut cursor = Cursor::new(encoded);
    let decoded = read_native_message_from(&mut cursor).unwrap().unwrap();
    assert_eq!(decoded, payload);

    // Clean EOF returns Ok(None)
    let mut empty = Cursor::new(Vec::<u8>::new());
    assert_eq!(read_native_message_from(&mut empty).unwrap(), None);

    // Oversized (> 1 MiB) header rejected immediately
    let mut oversized = Vec::new();
    oversized.extend_from_slice(&(2 * 1024 * 1024u32).to_le_bytes());
    let mut bad_cursor = Cursor::new(oversized);
    assert!(read_native_message_from(&mut bad_cursor).is_err());
}

#[test]
fn vietnamese_diacritic_regex_and_chrome_profile_preference_inspection() {
    let pat = build_diacritic_regex_pattern("dang bai viet").unwrap();
    let re = Regex::new(&format!("(?i){pat}")).unwrap();
    assert!(re.is_match("Đăng bài viết"));
    assert!(re.is_match("ĐĂNG BÀI VIẾT"));
    assert!(!re.is_match("Khác nhau"));

    let temp_dir = std::env::temp_dir().join(format!("agy-prof-test-{}", Uuid::new_v4()));
    let def_dir = temp_dir.join("Default");
    let p1_dir = temp_dir.join("Profile 1");
    let p2_dir = temp_dir.join("Profile 2");
    fs::create_dir_all(&def_dir).unwrap();
    fs::create_dir_all(&p1_dir).unwrap();
    fs::create_dir_all(&p2_dir).unwrap();

    // Default: enabled extension
    fs::write(
        def_dir.join("Preferences"),
        serde_json::to_string(&json!({
            "extensions": {
                "settings": {
                    AGY_EXTENSION_ID: { "state": 1, "disable_reasons": 0 }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Profile 1: disabled extension (state == 0)
    fs::write(
        p1_dir.join("Preferences"),
        serde_json::to_string(&json!({
            "extensions": {
                "settings": {
                    AGY_EXTENSION_ID: { "state": 0 }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Profile 2: enabled in Secure Preferences
    fs::write(
        p2_dir.join("Secure Preferences"),
        serde_json::to_string(&json!({
            "extensions": {
                "settings": {
                    AGY_EXTENSION_ID: { "state": 1, "disable_reasons": [] }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    fs::write(
        temp_dir.join("Local State"),
        serde_json::to_string(&json!({
            "profile": {
                "info_cache": {
                    "Default": { "name": "Personal" },
                    "Profile 1": { "name": "Work Disabled" },
                    "Profile 2": { "name": "Work Active" }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    assert!(is_extension_installed_in_chrome_profile(&def_dir));
    assert!(!is_extension_installed_in_chrome_profile(&p1_dir));
    assert!(is_extension_installed_in_chrome_profile(&p2_dir));

    let mut installed = find_chrome_profiles_with_extension(Some(&temp_dir));
    installed.sort();
    assert_eq!(
        installed,
        vec!["Default".to_string(), "Profile 2".to_string()]
    );

    let _ = fs::remove_dir_all(&temp_dir);

    // Test profile choice resolution (exact dir, email, fuzzy, ambiguous, not found)
    let sample_profiles = vec![
        ChromeProfileInfo {
            dir: "Default".to_string(),
            name: "An".to_string(),
            gaia_name: "Nguyễn Văn An".to_string(),
            email: "an.personal@example.com".to_string(),
            label: "Nguyễn Văn An (an.personal@example.com)".to_string(),
            is_last_used: true,
            was_active: true,
            extension_installed: true,
        },
        ChromeProfileInfo {
            dir: "Profile 1".to_string(),
            name: "An Work".to_string(),
            gaia_name: "Nguyễn Văn An".to_string(),
            email: "an.work@example.com".to_string(),
            label: "Nguyễn Văn An (an.work@example.com)".to_string(),
            is_last_used: false,
            was_active: false,
            extension_installed: false,
        },
    ];
    assert_eq!(
        BrowserController::resolve_chrome_profile_choice(&sample_profiles, "Profile 1")
            .unwrap()
            .email,
        "an.work@example.com"
    );
    assert_eq!(
        BrowserController::resolve_chrome_profile_choice(
            &sample_profiles,
            "an.personal@example.com"
        )
        .unwrap()
        .dir,
        "Default"
    );
    let ambig =
        BrowserController::resolve_chrome_profile_choice(&sample_profiles, "nguyen van an")
            .unwrap_err();
    assert_eq!(ambig.code, "CHROME_PROFILE_AMBIGUOUS");
    let missing =
        BrowserController::resolve_chrome_profile_choice(&sample_profiles, "nobody@nowhere.test")
            .unwrap_err();
    assert_eq!(missing.code, "CHROME_PROFILE_NOT_FOUND");
}

// ============================================================================
// 2. ExtensionRelayHub Security Boundaries & Full Extension CDP Relay Tests
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extension_relay_hub_enforces_strict_origin_and_token_security_boundaries() {
    let mut hub = ExtensionRelayHub::new(ExtensionRelayHubOptions::default());
    let info = hub.start(0).await.unwrap();

    // 1. Cross-origin browser HTTP fetch to control API must fail 403
    let auth_hdr = format!("Bearer {}", info.client_token);
    let (status_403, body_403) = loopback_http_json(
        &info.http_url,
        "/health",
        "GET",
        &[
            ("Authorization", &auth_hdr),
            ("Origin", "https://malicious.example"),
        ],
        None,
        3000,
    )
    .await
    .unwrap();
    assert_eq!(status_403, 403);
    assert_eq!(body_403["error"]["code"], "FORBIDDEN");

    // 2. Missing/wrong clientToken must fail 401
    let (status_401, body_401) =
        loopback_http_json(&info.http_url, "/health", "GET", &[], None, 3000)
            .await
            .unwrap();
    assert_eq!(status_401, 401);
    assert_eq!(body_401["error"]["code"], "UNAUTHORIZED");

    // 3. Valid local clientToken succeeds 200
    let (status_200, health) = loopback_http_json(
        &info.http_url,
        "/health",
        "GET",
        &[("Authorization", &auth_hdr)],
        None,
        3000,
    )
    .await
    .unwrap();
    assert_eq!(status_200, 200);
    assert_eq!(health["ok"], true);
    assert_eq!(health["extensionCount"], 0);

    // 4. Spoofed web Origin trying to connect to /extension WebSocket is destroyed before handshake
    let mut evil_req = info.ext_ws_url.as_str().into_client_request().unwrap();
    evil_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://evil.example"));
    let evil_ws_res = tokio_tungstenite::connect_async(evil_req).await;
    assert!(
        evil_ws_res.is_err(),
        "Spoofed Origin on /extension must fail WebSocket handshake"
    );

    // 5. Wrong extToken in hello message is closed with exact code 1008
    let mut ext_req = info.ext_ws_url.as_str().into_client_request().unwrap();
    ext_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static(AGY_EXTENSION_ORIGIN));
    let (mut ws, _) = tokio_tungstenite::connect_async(ext_req).await.unwrap();
    ws.send(Message::Text(
        json!({
            "type": "hello",
            "token": "wrong-token",
            "extensionId": AGY_EXTENSION_ID
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let mut close_code = None;
    while let Some(Ok(msg)) = ws.next().await {
        if let Message::Close(Some(frame)) = msg {
            close_code = Some(u16::from(frame.code));
            break;
        }
    }
    assert_eq!(close_code, Some(1008));

    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extension_relay_hub_bridges_pure_rust_cdp_tab_groups_claim_and_preserved_release() {
    let mut hub = ExtensionRelayHub::new(ExtensionRelayHubOptions::default());
    let info = hub.start(0).await.unwrap();

    let mut ext_req = info.ext_ws_url.as_str().into_client_request().unwrap();
    ext_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static(AGY_EXTENSION_ORIGIN));
    let (ws, _) = tokio_tungstenite::connect_async(ext_req).await.unwrap();
    let (mut ext_sink, mut ext_source) = ws.split();

    ext_sink
        .send(Message::Text(
            json!({
                "type": "hello",
                "token": info.ext_token,
                "instanceId": "inst-1",
                "extensionId": AGY_EXTENSION_ID,
                "version": "1.3.0",
                "userAgent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/158.0.0.0",
                "profileEmail": "user@example.com"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let closed_tabs = Arc::new(Mutex::new(Vec::<i64>::new()));
    let detached_tabs = Arc::new(Mutex::new(Vec::<i64>::new()));
    let create_active_flags = Arc::new(Mutex::new(Vec::<Option<bool>>::new()));
    let closed_clone = Arc::clone(&closed_tabs);
    let detached_clone = Arc::clone(&detached_tabs);
    let create_active_clone = Arc::clone(&create_active_flags);

    // Mock MV3 background.js peer task
    let mock_ext_task = tokio::spawn(async move {
        let mut next_tab_id = 100i64;
        let mut tab_urls: HashMap<i64, String> = HashMap::new();
        tab_urls.insert(42, "https://ads.example.com/overview".to_string());

        while let Some(Ok(msg)) = ext_source.next().await {
            let Message::Text(raw) = msg else { continue };
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            if parsed.get("type").and_then(Value::as_str) == Some("ping") {
                let _ = ext_sink
                    .send(Message::Text(
                        json!({ "type": "pong", "ts": parsed["ts"] })
                            .to_string()
                            .into(),
                    ))
                    .await;
                continue;
            }
            let Some(id) = parsed.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let method = parsed.get("method").and_then(Value::as_str).unwrap_or("");
            let params = parsed.get("params").cloned().unwrap_or_default();

            let reply = match method {
                "agy.listUserTabs" => json!({
                    "id": id,
                    "result": {
                        "tabs": [{
                            "tabId": 42,
                            "windowId": 1,
                            "active": true,
                            "url": "https://ads.example.com/overview",
                            "title": "Ads Overview",
                            "groupId": 5,
                            "groupTitle": "Work"
                        }]
                    }
                }),
                "agy.getTabGroupInfo" => json!({
                    "id": id,
                    "result": {
                        "tabId": params["tabId"],
                        "windowId": 1,
                        "groupId": 7,
                        "groupTitle": "Antigravity",
                        "groupColor": "blue",
                        "collapsed": false
                    }
                }),
                "agy.claimUserTab" => {
                    let exp_url = params["expectedUrl"].as_str().unwrap_or("");
                    let exp_title = params["expectedTitle"].as_str().unwrap_or("");
                    if exp_url != "https://ads.example.com/overview" || exp_title != "Ads Overview"
                    {
                        json!({
                            "id": id,
                            "error": {
                                "code": "CLAIM_MISMATCH",
                                "message": "User tab URL or title changed before claim.",
                                "details": {
                                    "live_url": "https://ads.example.com/overview",
                                    "live_title": "Ads Overview"
                                }
                            }
                        })
                    } else {
                        let _ = ext_sink
                            .send(Message::Text(
                                json!({
                                    "type": "event",
                                    "event": "debugger.event",
                                    "params": {
                                        "tabId": 42,
                                        "cdpSessionId": Value::Null,
                                        "method": "Runtime.executionContextCreated",
                                        "params": {
                                            "context": {
                                                "id": 1,
                                                "auxData": { "isDefault": true, "frameId": "frame-42" }
                                            }
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        json!({
                            "id": id,
                            "result": {
                                "tabId": 42,
                                "windowId": 1,
                                "targetInfo": {
                                    "targetId": "ext-target-42",
                                    "type": "page",
                                    "url": "https://ads.example.com/overview",
                                    "title": "Ads Overview"
                                }
                            }
                        })
                    }
                }
                "agy.createWorkTab" => {
                    next_tab_id += 1;
                    let tid = next_tab_id;
                    create_active_clone
                        .lock()
                        .unwrap()
                        .push(params.get("active").and_then(Value::as_bool));
                    let u = params["url"].as_str().unwrap_or("about:blank").to_string();
                    tab_urls.insert(tid, u.clone());
                    json!({
                        "id": id,
                        "result": {
                            "tabId": tid,
                            "windowId": 1,
                            "groupId": 7,
                            "groupTitle": "Antigravity",
                            "targetInfo": {
                                "targetId": format!("ext-target-{tid}"),
                                "type": "page",
                                "url": u,
                                "title": "Work Tab"
                            }
                        }
                    })
                }
                "agy.closeTab" => {
                    if let Some(tid) = params["tabId"].as_i64() {
                        closed_clone.lock().unwrap().push(tid);
                    }
                    json!({ "id": id, "result": { "closed": true } })
                }
                "agy.detachTab" => {
                    if let Some(tid) = params["tabId"].as_i64() {
                        detached_clone.lock().unwrap().push(tid);
                    }
                    json!({ "id": id, "result": { "detached": true } })
                }
                "agy.cdpSend" => {
                    let tab_id = params["tabId"].as_i64().unwrap_or(0);
                    let cdp_method = params["cdpMethod"].as_str().unwrap_or("");
                    let cdp_params = params.get("cdpParams").cloned().unwrap_or_default();
                    let cur_url = tab_urls
                        .get(&tab_id)
                        .cloned()
                        .unwrap_or_else(|| "about:blank".to_string());
                    let res = match cdp_method {
                        "Runtime.enable" => {
                            let _ = ext_sink
                                .send(Message::Text(
                                    json!({
                                        "type": "event",
                                        "event": "debugger.event",
                                        "params": {
                                            "tabId": tab_id,
                                            "cdpSessionId": Value::Null,
                                            "method": "Runtime.executionContextCreated",
                                            "params": {
                                                "context": {
                                                    "id": 1,
                                                    "auxData": {
                                                        "isDefault": true,
                                                        "frameId": format!("frame-{tab_id}")
                                                    }
                                                }
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            json!({})
                        }
                        "Page.getFrameTree" => json!({
                            "frameTree": {
                                "frame": {
                                    "id": format!("frame-{tab_id}"),
                                    "loaderId": "ldr-1",
                                    "url": cur_url
                                }
                            }
                        }),
                        "Page.navigate" => {
                            let nav_u = cdp_params["url"]
                                .as_str()
                                .unwrap_or("about:blank")
                                .to_string();
                            tab_urls.insert(tab_id, nav_u.clone());
                            let _ = ext_sink
                                .send(Message::Text(
                                    json!({
                                        "type": "event",
                                        "event": "debugger.event",
                                        "params": {
                                            "tabId": tab_id,
                                            "cdpSessionId": Value::Null,
                                            "method": "Page.frameNavigated",
                                            "params": {
                                                "frame": {
                                                    "id": format!("frame-{tab_id}"),
                                                    "loaderId": "ldr-nav",
                                                    "url": nav_u
                                                }
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            let _ = ext_sink
                                .send(Message::Text(
                                    json!({
                                        "type": "event",
                                        "event": "debugger.event",
                                        "params": {
                                            "tabId": tab_id,
                                            "cdpSessionId": Value::Null,
                                            "method": "Page.lifecycleEvent",
                                            "params": {
                                                "frameId": format!("frame-{tab_id}"),
                                                "loaderId": "ldr-nav",
                                                "name": "DOMContentLoaded"
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            json!({ "frameId": format!("frame-{tab_id}"), "loaderId": "ldr-nav" })
                        }
                        "Runtime.evaluate" => {
                            let expr = cdp_params["expression"].as_str().unwrap_or("");
                            if expr.contains("document.title") {
                                json!({ "result": { "type": "string", "value": if tab_id == 42 { "Ads Overview" } else { "Work Tab" } } })
                            } else if expr.contains("readyState") {
                                json!({ "result": { "type": "string", "value": "complete" } })
                            } else {
                                json!({ "result": { "type": "object", "value": { "vis": true, "wx": 0, "wy": 0, "ww": 1200, "wh": 800, "vw": 1200, "vh": 720, "title": "Work Tab" } } })
                            }
                        }
                        _ => json!({}),
                    };
                    json!({ "id": id, "result": res })
                }
                _ => json!({ "id": id, "result": {} }),
            };

            let _ = ext_sink.send(Message::Text(reply.to_string().into())).await;
        }
    });

    let client = ExtensionHubClient::connect(Some(info.clone()))
        .await
        .unwrap();
    let probe_sess = client
        .create_cdp_session("user@example.com", "", 2000)
        .await
        .unwrap();
    assert_eq!(probe_sess["ok"], true);

    // Web Origin trying to hijack /cdp/<sessionToken> must be rejected before handshake!
    let cdp_ws_url = probe_sess["cdpWsUrl"].as_str().unwrap();
    let mut hijack_req = cdp_ws_url.into_client_request().unwrap();
    hijack_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://evil.example"));
    assert!(
        tokio_tungstenite::connect_async(hijack_req).await.is_err(),
        "Browser Origin must be blocked from connecting to /cdp/*"
    );

    // Verify getTabGroupInfo forwarding
    let grp = client
        .get_tab_group_info(
            probe_sess["sessionToken"].as_str().unwrap(),
            &json!({ "tabId": 99 }),
        )
        .await
        .unwrap();
    assert_eq!(grp["ok"], true);
    assert_eq!(grp["groupInfo"]["groupTitle"], "Antigravity");

    // Drive BrowserController end-to-end against ExtensionRelayHub!
    let _env_guard = env_test_lock().lock().await;
    std::env::remove_var("AGY_CHROME_CDP_TEST_ENDPOINT");
    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", "0123456789abcdef0123456789abcdef");
    std::env::set_var("AGY_EXTENSION_HUB_TEST_URL", &info.http_url);
    std::env::set_var("AGY_EXTENSION_HUB_TEST_TOKEN", &info.client_token);

    let bridge = Arc::new(NoopHostBridge::new());
    let controller = BrowserController::with_options(bridge, false);

    let s1 = controller
        .request("browser_session", &json!({ "operation": "start" }), None)
        .await;
    assert_eq!(s1["ok"], true, "start failed: {s1}");
    assert_eq!(s1["data"]["extension_bridge"], true);
    assert_eq!(s1["data"]["tab_group"], "Antigravity");
    assert_eq!(s1["data"]["reused_connection"], false);
    assert_eq!(s1["data"]["tab_count"], 0);

    let listed = controller
        .request(
            "browser_tabs",
            &json!({ "operation": "list_user_tabs" }),
            None,
        )
        .await;
    assert_eq!(listed["ok"], true);
    assert_eq!(listed["data"]["user_tabs"].as_array().unwrap().len(), 1);
    assert_eq!(listed["data"]["user_tabs"][0]["tab_group"], "Work");
    let cid = listed["data"]["user_tabs"][0]["candidate_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Fail-closed claim_tab on title mismatch
    let bad_claim = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "claim_tab",
                "candidate_id": cid,
                "expected_url": "https://ads.example.com/overview",
                "expected_title": "Wrong Title"
            }),
            None,
        )
        .await;
    assert_eq!(bad_claim["ok"], false);
    assert_eq!(bad_claim["error"]["code"], "CLAIM_MISMATCH");

    // Successful claim_tab
    let good_claim = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "claim_tab",
                "candidate_id": cid,
                "expected_url": "https://ads.example.com/overview",
                "expected_title": "Ads Overview"
            }),
            None,
        )
        .await;
    assert_eq!(good_claim["ok"], true, "good_claim failed: {good_claim}");
    assert_eq!(good_claim["data"]["claimed_user_tab"], true);
    assert_eq!(good_claim["data"]["keep_open"], true);

    // Open 1 temporary work tab + 1 deliverable tab
    let temp_tab = controller
        .request(
            "browser_tabs",
            &json!({ "operation": "new", "url": "https://example.com/temp" }),
            None,
        )
        .await;
    assert_eq!(temp_tab["ok"], true);
    let deliv_tab = controller
        .request(
            "browser_tabs",
            &json!({ "operation": "new", "url": "https://example.com/report" }),
            None,
        )
        .await;
    assert_eq!(deliv_tab["ok"], true);
    let marked = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "mark_deliverable",
                "tab_id": deliv_tab["data"]["tab_id"],
                "keep_open": true
            }),
            None,
        )
        .await;
    assert_eq!(marked["ok"], true);

    // End session: temporary work tab (101) closes, claimed user tab (42) and deliverable tab (102) detach!
    let ended = controller
        .request("browser_session", &json!({ "operation": "end" }), None)
        .await;
    assert_eq!(ended["ok"], true);

    assert_eq!(*closed_tabs.lock().unwrap(), vec![101]);
    assert_eq!(
        *create_active_flags.lock().unwrap(),
        vec![Some(true), Some(true)],
        "createWorkTab must always set active=true so Chrome 158+ initializes the Blink renderer immediately"
    );
    let mut det = detached_tabs.lock().unwrap().clone();
    det.sort();
    assert_eq!(det, vec![42, 102]);

    // Second start reuses pooled extension CDP connection!
    let s2 = controller
        .request("browser_session", &json!({ "operation": "start" }), None)
        .await;
    assert_eq!(s2["ok"], true);
    assert_eq!(s2["data"]["reused_connection"], true);

    let _ = controller
        .request("browser_session", &json!({ "operation": "end" }), None)
        .await;

    // Simulate Chrome MV3 Service Worker sleeping/disconnecting: while no extension WS is attached,
    // Browser.getVersion on the live CDP probe session must fail rather than returning stale cached info!
    mock_ext_task.abort();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let (probe_cdp_ws, _) = tokio_tungstenite::connect_async(cdp_ws_url).await.unwrap();
    let (mut probe_sink, mut probe_source) = probe_cdp_ws.split();
    probe_sink
        .send(Message::Text(
            json!({ "id": 999, "method": "Browser.getVersion", "params": {} })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let ver_reply_raw = tokio::time::timeout(Duration::from_secs(3), probe_source.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ver_reply: Value = serde_json::from_str(ver_reply_raw.to_text().unwrap()).unwrap();
    assert!(
        ver_reply.get("error").is_some(),
        "Browser.getVersion must fail when extension WebSocket is disconnected: {ver_reply}"
    );
    drop(probe_sink);
    drop(probe_source);

    let mut ext_req2 = info.ext_ws_url.clone().into_client_request().unwrap();
    ext_req2
        .headers_mut()
        .insert("Origin", HeaderValue::from_static(AGY_EXTENSION_ORIGIN));
    let (ws2, _) = tokio_tungstenite::connect_async(ext_req2).await.unwrap();
    let (mut ext_sink2, mut ext_source2) = ws2.split();
    ext_sink2
        .send(Message::Text(
            json!({
                "type": "hello",
                "token": info.ext_token,
                "instanceId": "inst-2",
                "extensionId": AGY_EXTENSION_ID,
                "version": "1.5.4",
                "userAgent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/158.0.0.0",
                "profileEmail": "user@example.com"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let mock_ext_task2 = tokio::spawn(async move {
        while let Some(Ok(msg)) = ext_source2.next().await {
            let Message::Text(raw) = msg else { continue };
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            if parsed.get("type").and_then(Value::as_str) == Some("ping") {
                let _ = ext_sink2
                    .send(Message::Text(
                        json!({ "type": "pong", "ts": parsed["ts"] })
                            .to_string()
                            .into(),
                    ))
                    .await;
                continue;
            }
            let Some(id) = parsed.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let method = parsed.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "agy.ping" {
                let _ = ext_sink2
                    .send(Message::Text(
                        json!({
                            "id": id,
                            "result": { "pong": true, "attachedCount": 0 }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;
            } else if method == "agy.listUserTabs" {
                let _ = ext_sink2
                    .send(Message::Text(
                        json!({
                            "id": id,
                            "result": {
                                "tabs": [{
                                    "tabId": 77,
                                    "windowId": 1,
                                    "active": true,
                                    "url": "https://reconnected.example.com/",
                                    "title": "Reconnected MV3 Tab"
                                }]
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Third start must hot-rebind seamlessly to the reconnected MV3 Extension peer without dropping!
    let s3 = controller
        .request("browser_session", &json!({ "operation": "start" }), None)
        .await;
    assert_eq!(s3["ok"], true, "s3 after MV3 reconnect failed: {s3}");
    assert_eq!(s3["data"]["reused_connection"], true);

    let ut3 = controller
        .request("browser_tabs", &json!({ "operation": "list_user_tabs" }), None)
        .await;
    assert_eq!(ut3["ok"], true, "list_user_tabs after MV3 reconnect failed: {ut3}");
    assert_eq!(
        ut3["data"]["user_tabs"][0]["url"],
        "https://reconnected.example.com/"
    );

    controller.close(true).await.unwrap();
    std::env::remove_var("AGY_EXTENSION_HUB_TEST_URL");
    std::env::remove_var("AGY_EXTENSION_HUB_TEST_TOKEN");
    std::env::remove_var("AGY_DESKTOP_TEST_SCOPE");
    drop(_env_guard);

    mock_ext_task2.abort();
    hub.stop().await;
}

// ============================================================================
// 3. Failure Reset, No-Fallback Guarantee & Late Presentation Lease Cleanup
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_chrome_connection_failure_never_falls_back_and_resets_scope() {
    let _env_guard = env_test_lock().lock().await;
    let bridge = Arc::new(NoopHostBridge::new());
    let controller = BrowserController::with_options(bridge, false);
    let isolated_called = Arc::new(AtomicBool::new(false));
    let iso_flag = Arc::clone(&isolated_called);

    controller.set_custom_connect_hook(Some(Arc::new(move |_ep, is_attached| {
        if !is_attached {
            iso_flag.store(true, Ordering::SeqCst);
        }
        Err(AgyError::new(
            "BROWSER_DISCONNECTED",
            "Chrome permission not granted",
        ))
    })));

    let reply = controller
        .request("browser_session", &json!({ "operation": "start" }), None)
        .await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "CHROME_CONNECTION_REQUIRED");
    assert_eq!(reply["error"]["details"]["fallback_opened"], false);
    assert!(!isolated_called.load(Ordering::SeqCst));
    assert!(!controller.scoped());
    assert!(!controller.active());

    // Failed isolated launch also resets scoped cleanly so next start does not fail with BROWSER_SESSION_EXISTS
    let iso_fail = controller
        .request(
            "browser_session",
            &json!({
                "operation": "start",
                "connection": "isolated",
                "browser": "chrome",
                "headless": true
            }),
            None,
        )
        .await;
    assert_eq!(iso_fail["ok"], false);
    assert!(!controller.scoped());
    let iso_second = controller
        .request(
            "browser_session",
            &json!({
                "operation": "start",
                "connection": "isolated",
                "browser": "chrome",
                "headless": true
            }),
            None,
        )
        .await;
    assert_ne!(iso_second["error"]["code"], "BROWSER_SESSION_EXISTS");
}

struct BlockingPresentationBridge {
    release_begin: Arc<(Mutex<bool>, Condvar)>,
    released_count: AtomicUsize,
    gen: AtomicU64,
}

impl HostBridge for BlockingPresentationBridge {
    fn request(&self, method: &str, params: &Value) -> Result<Value, AgyError> {
        let op = params
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("");
        if method == "presentation" && op == "begin" {
            let (lock, cvar) = &*self.release_begin;
            let mut ready = lock.lock().unwrap();
            while !*ready {
                ready = cvar.wait(ready).unwrap();
            }
            return Ok(json!({ "token": "late-token" }));
        }
        if method == "presentation" && op == "end" {
            self.released_count.fetch_add(1, Ordering::SeqCst);
            return Ok(json!({}));
        }
        Ok(json!({ "armed": true }))
    }

    fn is_user_stopped(&self) -> bool {
        false
    }

    fn generation(&self) -> u64 {
        self.gen.load(Ordering::SeqCst)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_presentation_lease_is_released_after_timeout_and_cannot_create_tab() {
    let _env_guard = env_test_lock().lock().await;
    // Minimal mock CDP WebSocket server counting Target.createTarget calls
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let created_targets = Arc::new(AtomicUsize::new(0));
    let created_clone = Arc::clone(&created_targets);

    let mock_cdp = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut source) = ws.split();
        while let Some(Ok(Message::Text(raw))) = source.next().await {
            let v: Value = serde_json::from_str(&raw).unwrap();
            let id = v["id"].as_u64().unwrap_or(0);
            let method = v["method"].as_str().unwrap_or("");
            if method == "Target.createTarget" {
                created_clone.fetch_add(1, Ordering::SeqCst);
            }
            let _ = sink
                .send(Message::Text(
                    json!({ "id": id, "result": {} }).to_string().into(),
                ))
                .await;
        }
    });

    let cdp_conn = CdpConnection::connect(&format!("ws://{addr}"), 3000)
        .await
        .unwrap();

    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let bridge = Arc::new(BlockingPresentationBridge {
        release_begin: Arc::clone(&gate),
        released_count: AtomicUsize::new(0),
        gen: AtomicU64::new(1),
    });
    let controller = BrowserController::with_options(bridge.clone(), false);
    let cdp_for_hook = Arc::clone(&cdp_conn);
    controller.set_custom_connect_hook(Some(Arc::new(move |_, _| Ok(Arc::clone(&cdp_for_hook)))));

    let started = controller
        .request("browser_session", &json!({ "operation": "start" }), None)
        .await;
    assert_eq!(started["ok"], true);

    // timeout_ms: 100 -> outer watchdog fires at 1100ms while presentation begin is blocked!
    let reply = controller
        .request(
            "browser_tabs",
            &json!({ "operation": "new", "timeout_ms": 100 }),
            None,
        )
        .await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "BROWSER_TIMEOUT");

    // Now unblock presentation begin -> late token must be released immediately and createTarget never called!
    {
        let (lock, cvar) = &*gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(bridge.released_count.load(Ordering::SeqCst), 1);
    assert_eq!(created_targets.load(Ordering::SeqCst), 0);

    controller.close(true).await.unwrap();
    mock_cdp.abort();
}

// ============================================================================
// 4. Live Headless Isolated Chrome/Edge End-to-End Pure-Rust CDP Smoke Test
// ============================================================================

struct OcrMockHostBridge {
    stopped: AtomicBool,
    gen: AtomicU64,
}

impl OcrMockHostBridge {
    fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            gen: AtomicU64::new(1),
        }
    }
}

impl HostBridge for OcrMockHostBridge {
    fn request(&self, method: &str, params: &Value) -> Result<Value, AgyError> {
        if self.is_user_stopped() {
            return Err(AgyError::user_stopped("Escape stopped control."));
        }
        if method == "ocr" {
            // Verify real PNG bytes arrived in RAM and return deterministic OCR phrases for CANVAS RUN button at (116, 286)
            let b64 = params
                .get("png_base64")
                .and_then(Value::as_str)
                .unwrap_or("");
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| AgyError::invalid_argument(format!("Bad PNG base64: {e}")))?;
            let decoded = decode_png(&bytes)?;
            assert!(decoded.width > 100 && decoded.height > 100);
            return Ok(json!({
                "text": "Smart SPA Fixture\nCANVAS RUN",
                "language": "en-US",
                "available_languages": ["en-US", "vi-VN"],
                "line_count": 2,
                "word_count": 5,
                "elapsed_ms": 12,
                "phrases": [{
                    "text": "CANVAS RUN",
                    "x": 116.0,
                    "y": 295.0,
                    "bounds": { "x": 36, "y": 273, "width": 160, "height": 44 }
                }]
            }));
        }
        Ok(json!({ "armed": true, "token": "tok-1" }))
    }

    fn is_user_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn generation(&self) -> u64 {
        self.gen.load(Ordering::SeqCst)
    }
}

struct InMemoryBrowserFixture {
    base_url: String,
    saved: Arc<Mutex<Vec<Value>>>,
    shutdown_tx1: Option<tokio::sync::oneshot::Sender<()>>,
    shutdown_tx2: Option<tokio::sync::oneshot::Sender<()>>,
}

impl InMemoryBrowserFixture {
    async fn start() -> Self {
        let frame_html = r#"<!doctype html><label>Frame message <input aria-label="Frame message"></label><button onclick="document.querySelector('output').textContent='Frame saved'">Frame save</button><output>Frame idle</output>"#;

        let frame_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let frame_port = frame_listener.local_addr().unwrap().port();
        let (tx2, mut rx2) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx2 => break,
                    Ok((mut s, _)) = frame_listener.accept() => {
                        tokio::spawn(async move {
                            let mut buf = [0u8; 2048];
                            let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(3), s.read(&mut buf)).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            let body = frame_html.as_bytes();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = s.write_all(resp.as_bytes()).await;
                            let _ = s.write_all(body).await;
                        });
                    }
                }
            }
        });

        let main_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let main_port = main_listener.local_addr().unwrap().port();
        let saved: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let saved_srv = Arc::clone(&saved);
        let (tx1, mut rx1) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx1 => break,
                    Ok((mut stream, _)) = main_listener.accept() => {
                        let saved_req = Arc::clone(&saved_srv);
                        tokio::spawn(async move {
                            let mut raw = Vec::with_capacity(4096);
                            let mut chunk = [0u8; 4096];
                            let mut header_end = None;
                            let mut content_len = 0usize;
                            loop {
                                let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut chunk)).await else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                raw.extend_from_slice(&chunk[..n]);
                                if header_end.is_none() {
                                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                        header_end = Some(pos + 4);
                                        let hdr_s = String::from_utf8_lossy(&raw[..pos]);
                                        for line in hdr_s.lines() {
                                            if let Some((k, v)) = line.split_once(':') {
                                                if k.trim().eq_ignore_ascii_case("content-length") {
                                                    content_len = v.trim().parse().unwrap_or(0);
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(he) = header_end {
                                    if raw.len() >= he + content_len {
                                        break;
                                    }
                                }
                            }
                            let req_str = String::from_utf8_lossy(&raw);
                            let first_line = req_str.lines().next().unwrap_or("GET / HTTP/1.1");
                            let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                            let parsed_u = url::Url::parse(&format!("http://127.0.0.1{target}"))
                                .unwrap_or_else(|_| url::Url::parse("http://127.0.0.1/").unwrap());
                            let path = parsed_u.path();
                            let tab_label = parsed_u
                                .query_pairs()
                                .find(|(k, _)| k == "tab")
                                .map(|(_, v)| v.to_string())
                                .unwrap_or_else(|| "fixture".to_string());

                            if path == "/record" {
                                if let Some(pos) = req_str.find("\r\n\r\n") {
                                    let body_part = &req_str[pos + 4..];
                                    if let Ok(v) = serde_json::from_str::<Value>(body_part) {
                                        saved_req.lock().unwrap().push(v);
                                    }
                                }
                                let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                                let _ = stream.write_all(resp.as_bytes()).await;
                                return;
                            }
                            if path == "/cookie-set" {
                                let body = b"<!doctype html><title>Cookie Set</title><h1>Cookie stored</h1>";
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nSet-Cookie: agy_session=retained_123; Path=/; Max-Age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(resp.as_bytes()).await;
                                let _ = stream.write_all(body).await;
                                return;
                            }
                            if path == "/cookie-read" {
                                let body = b"<!doctype html><title>Cookie Read</title><p id=\"ck\"></p><script>document.getElementById('ck').textContent='Cookie='+document.cookie;</script>";
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(resp.as_bytes()).await;
                                let _ = stream.write_all(body).await;
                                return;
                            }

                            let html = if path == "/next" {
                                format!(
                                    "<!doctype html><title>Next fixture</title><h1>Next page</h1><a href=\"/main?tab={tab_label}\">Return</a>"
                                )
                            } else if path == "/popup" {
                                "<!doctype html><title>Popup fixture</title><h1>Owned popup</h1><button>Popup action</button>".to_string()
                            } else if path == "/v11" {
                                r#"<!doctype html><meta charset="utf-8"><title>AGY v1.1 Smart SPA</title>
<style>body{font:15px Segoe UI;margin:20px}#composer-wrap{border:1px solid #888;padding:8px;width:320px;min-height:44px}#composer{outline:none;min-height:28px;white-space:pre-wrap}</style>
<h1>Smart SPA Fixture</h1>
<div id="composer-wrap" role="textbox" aria-placeholder="Bạn đang nghĩ gì?"><div id="composer" contenteditable="true">&#8203;</div></div>
<button id="vn-post" onclick="setTimeout(()=>{document.querySelector('#vn-out').value='Đã đăng: '+document.querySelector('#composer').innerText.replace(/\u200B/g,'').trim();},35)">Đăng bài viết</button>
<output id="vn-out">Chưa đăng</output>
<div><button onclick="this.textContent='Đã chọn 1'"> Nút trùng </button><button onclick="this.textContent='Đã chọn 2'"> Nút trùng </button></div>
<div style="position:relative;height:70px;margin-top:12px">
  <button id="covered-btn" style="position:absolute;left:10px;top:10px;width:130px;height:36px">Nút bị che</button>
  <div id="sticky-cover" style="position:absolute;left:0;top:0;width:220px;height:60px;background:#112233;color:#fff;z-index:10">Sticky bar</div>
</div>
<canvas id="cv" width="320" height="72" style="display:block;margin-top:10px;border:1px solid #666;background:#ffffff"></canvas>
<output id="cv-out">Canvas idle</output>
<div id="paste-target" contenteditable="true" style="border:1px solid #ccc;padding:4px;min-height:24px"></div>
<div id="sel-target">hello world!</div>
<script>
  const cv=document.querySelector('#cv'),ctx=cv.getContext('2d');
  ctx.fillStyle='#ffffff';ctx.fillRect(0,0,320,72);
  ctx.fillStyle='#0f172a';ctx.fillRect(16,14,200,44);
  cv.addEventListener('click',()=>{ document.querySelector('#cv-out').textContent='Canvas clicked!'; });
</script>"#.to_string()
                            } else {
                                format!(
                                    r#"<!doctype html><meta charset="utf-8"><title>AGY browser {tab_label}</title>
<style>body{{font:16px Segoe UI;margin:24px}}button,input,select{{margin:6px;padding:8px}}#pad{{width:160px;height:80px;background:rgb(30,110,220)}}#space{{height:1800px}}#scroller{{height:70px;width:200px;overflow:auto}}#inner{{height:400px}}iframe{{width:400px;height:130px}}</style>
<h1>Browser fixture {tab_label}</h1>
<div style="display:flex;gap:20px;height:50px"><div id="drag-source" role="button" aria-label="Drag source" draggable="true" ondragstart="event.dataTransfer.setData('text/plain','owned-drag')">Drag source</div><div id="drop-target" role="button" aria-label="Drop target" ondragover="event.preventDefault()" ondrop="event.preventDefault();this.textContent=event.dataTransfer.getData('text/plain')==='owned-drag'?'Drop received':'Wrong drag'">Drop idle</div></div>
<form id="form"><label>Message <input id="message" aria-label="Message"></label><button id="save">Save</button></form>
<input id="blocked" aria-label="Initially hidden" value="not changed" style="display:none"><button id="reveal" onclick="document.querySelector('#blocked').style.display='inline-block'">Reveal field</button>
<label>Secret <input type="password" value="password-secret-sentinel"></label>
<label><input type="checkbox" id="check"> Confirm</label>
<label>Size <select id="size"><option>Small</option><option>Large</option></select></label>
<button>Duplicate</button><button>Duplicate</button>
<button id="replace" onclick="document.querySelector('#victim').outerHTML='<button id=victim>Replacement target</button>'">Replace target</button><button id="victim">Original target</button>
<button id="popup" onclick="window.open('/popup','_blank')">Open popup</button>
<button id="confirm" onclick="document.querySelector('#dialog-result').textContent=confirm('Fixture confirm?')?'Accepted':'Dismissed'">Confirm dialog</button><output id="dialog-result">No dialog</output>
<button id="prompt" onclick="document.querySelector('#dialog-result').textContent=prompt('Fixture prompt?','initial')??'Cancelled'">Prompt dialog</button>
<button id="arm" onclick="setTimeout(()=>document.querySelector('#timer').textContent='Changed after capture',800)">Arm mutation</button><output id="timer">Timer idle</output>
<div id="pad" role="button" aria-label="Point pad" onclick="this.textContent='Point received'" oncontextmenu="event.preventDefault();this.textContent='Context received'">Point idle</div>
<output id="status" role="status">Idle</output>
<a href="/next?tab={tab_label}">Next page</a>
<iframe title="Fixture frame" src="http://127.0.0.1:{frame_port}/frame"></iframe>
<div id="shadow"></div>
<div id="scroller" role="region" aria-label="Scroll region"><div id="inner">Scroll contents</div></div>
<div id="space"></div><p>Bottom marker</p>
<script>const shadow=document.querySelector('#shadow').attachShadow({{mode:'open'}});shadow.innerHTML='<label>Shadow message <input aria-label="Shadow message"></label>';document.querySelector('#form').onsubmit=async event=>{{event.preventDefault();const value=document.querySelector('#message').value;await fetch('/record',{{method:'POST',body:JSON.stringify({{tab:{tab_json},value}})}});document.querySelector('#status').textContent='Saved: '+value;}};</script>"#,
                                    tab_json = serde_json::to_string(&tab_label).unwrap()
                                )
                            };

                            let body = html.as_bytes();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            let _ = stream.write_all(body).await;
                        });
                    }
                }
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{main_port}"),
            saved,
            shutdown_tx1: Some(tx1),
            shutdown_tx2: Some(tx2),
        }
    }

    fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx1.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.shutdown_tx2.take() {
            let _ = tx.send(());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opens an isolated visible Chrome for a local latency measurement"]
async fn chrome_action_latency() {
    struct Visible;
    impl HostBridge for Visible {
        fn request(&self, _: &str, _: &Value) -> Result<Value, AgyError> {
            Ok(json!({"token":"bench", "armed":true, "cued":true}))
        }
        fn is_user_stopped(&self) -> bool {
            false
        }
        fn generation(&self) -> u64 {
            1
        }
    }
    let _guard = env_test_lock().lock().await;
    let mut fixture = InMemoryBrowserFixture::start().await;
    let ctrl = BrowserController::with_options(Arc::new(Visible), false);
    ctrl.request_result(
        "browser_session",
        &json!({"operation":"start","connection":"isolated","browser":"chrome","headless":false}),
        None,
    )
    .await
    .unwrap();
    let tab = ctrl
        .request_result(
            "browser_tabs",
            &json!({"operation":"new","url":format!("{}/main?tab=A",fixture.base_url)}),
            None,
        )
        .await
        .unwrap();
    let id = &tab["tab_id"];
    for action in ["click", "scroll"] {
        let mut samples = Vec::new();
        for i in 0..11 {
            let args = if action == "click" {
                json!({"tab_id":id,"action":"click","locator":{"selector":"#check"}})
            } else {
                json!({"tab_id":id,"action":"scroll","direction":if i%2==0 {"down"} else {"up"},"pixels":650})
            };
            let start = Instant::now();
            ctrl.request_result("browser_act", &args, None)
                .await
                .unwrap();
            let ms = start.elapsed().as_secs_f64() * 1000.;
            let snap = ctrl
                .request_result(
                    "browser_read",
                    &json!({"tab_id":id,"operation":"snapshot","include_text":false,"limit":60}),
                    None,
                )
                .await
                .unwrap();
            if action == "click" {
                let el = snap["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|el| el["role"] == "checkbox")
                    .unwrap();
                assert_eq!(el["checked"], i % 2 == 0, "{el}");
            } else {
                let y = snap["scroll"]["y"].as_f64().unwrap();
                assert_eq!(y > 300., i % 2 == 0, "scroll={y}");
            }
            if i > 0 {
                samples.push(ms);
            }
        }
        samples.sort_by(f64::total_cmp);
        eprintln!(
            "{action} n=10 median={:.2}ms max={:.2}ms",
            (samples[4] + samples[5]) / 2.,
            samples[9]
        );
    }
    ctrl.shutdown().await;
    fixture.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_headless_browser_pure_rust_cdp_full_e2e_parity() {
    let _env_guard = env_test_lock().lock().await;
    let channel = if find_chrome_executable().is_some() {
        "chrome"
    } else if find_edge_executable().is_some() {
        "edge"
    } else {
        panic!("Neither Chrome nor Edge executable found on Windows test machine");
    };

    let mut fixture = InMemoryBrowserFixture::start().await;
    let bridge = Arc::new(OcrMockHostBridge::new());
    let controller = BrowserController::with_options(bridge.clone(), false);

    // 1. Start headless isolated session
    let started = controller
        .request(
            "browser_session",
            &json!({
                "operation": "start",
                "connection": "isolated",
                "browser": channel,
                "headless": true
            }),
            None,
        )
        .await;
    assert_eq!(started["ok"], true, "start failed: {started}");
    assert_eq!(started["data"]["active"], true);
    assert_eq!(started["data"]["scoped"], true);
    assert_eq!(started["data"]["personal_profile_attached"], false);

    // 2. Open two distinct owned tabs A & B
    let tab_a_res = controller
        .request(
            "browser_tabs",
            &json!({ "operation": "new", "url": format!("{}/main?tab=A", fixture.base_url) }),
            None,
        )
        .await;
    let tab_b_res = controller
        .request(
            "browser_tabs",
            &json!({ "operation": "new", "url": format!("{}/main?tab=B", fixture.base_url) }),
            None,
        )
        .await;
    assert_eq!(tab_a_res["ok"], true);
    assert_eq!(tab_b_res["ok"], true);
    let tab_a = tab_a_res["data"]["tab_id"].as_str().unwrap().to_string();
    let tab_b = tab_b_res["data"]["tab_id"].as_str().unwrap().to_string();
    assert_ne!(tab_a, tab_b);

    // Unowned tab id rejected
    let unowned = controller
        .request(
            "browser_read",
            &json!({ "tab_id": "unowned-tab", "operation": "text" }),
            None,
        )
        .await;
    assert_eq!(unowned["error"]["code"], "TAB_NOT_OWNED");

    // 3. Snapshot DOM read + password sentinel exclusion + tree/iframe snapshot
    let snap = controller
        .request(
            "browser_read",
            &json!({
                "tab_id": tab_a,
                "operation": "snapshot",
                "limit": 100,
                "format": "tree",
                "include_iframes": true
            }),
            None,
        )
        .await;
    assert_eq!(snap["ok"], true, "snapshot failed: {snap}");
    assert_eq!(snap["data"]["source"], "dom");
    assert!(snap["data"]["text"]
        .as_str()
        .unwrap()
        .contains("Browser fixture A"));
    assert!(snap["data"]["tree"].as_str().unwrap().contains("[iframe"));
    assert!(
        !serde_json::to_string(&snap)
            .unwrap()
            .contains("password-secret-sentinel"),
        "Password values must never leak into snapshot"
    );

    let items = snap["data"]["items"].as_array().unwrap();
    let msg_ref = items.iter().find(|i| i["name"] == "Message").unwrap()["ref"]
        .as_str()
        .unwrap()
        .to_string();
    let secret_ref = items
        .iter()
        .find(|i| i.get("password").and_then(Value::as_bool) == Some(true))
        .unwrap()["ref"]
        .as_str()
        .unwrap()
        .to_string();

    // Password field refused before dispatch
    let pw_act = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "fill",
                "ref": secret_ref,
                "text": "forbidden"
            }),
            None,
        )
        .await;
    assert_eq!(pw_act["error"]["code"], "PASSWORD_FIELD");

    // Cross-tab ref rejected
    let wrong_tab = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_b,
                "action": "fill",
                "ref": msg_ref,
                "text": "wrong"
            }),
            None,
        )
        .await;
    assert_eq!(wrong_tab["error"]["code"], "STALE_BROWSER_REF");

    // Duplicate labels fail with AMBIGUOUS_TARGET + candidate refs
    let dup = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "click",
                "locator": { "role": "button", "name": "Duplicate" }
            }),
            None,
        )
        .await;
    assert_eq!(dup["error"]["code"], "AMBIGUOUS_TARGET");
    assert_eq!(
        dup["error"]["details"]["candidates"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 4. Activate tab B, then send Unicode/Vietnamese fill + click to background tab A
    let _ = controller
        .request(
            "browser_tabs",
            &json!({ "operation": "activate", "tab_id": tab_b }),
            None,
        )
        .await;
    let fill_vn = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "fill",
                "ref": msg_ref,
                "text": "Tiếng Việt 🙂"
            }),
            None,
        )
        .await;
    assert_eq!(fill_vn["ok"], true, "fill_vn failed: {fill_vn}");
    let click_save = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "click",
                "locator": { "selector": "#save" }
            }),
            None,
        )
        .await;
    assert_eq!(click_save["ok"], true);
    let wait_saved = controller
        .request(
            "browser_wait",
            &json!({
                "tab_id": tab_a,
                "condition": "text",
                "locator": { "selector": "#status" },
                "equals": "Saved: Tiếng Việt 🙂",
                "timeout_ms": 3000
            }),
            None,
        )
        .await;
    assert_eq!(wait_saved["data"]["verification"], "passed");
    {
        let rec = fixture.saved.lock().unwrap();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0]["tab"], "A");
        assert_eq!(rec[0]["value"], "Tiếng Việt 🙂");
    }

    // 5. Checkbox idempotency, select_option, press End + type
    for i in 0..2 {
        let chk_res = controller
            .request(
                "browser_act",
                &json!({ "tab_id": tab_a, "action": "check", "locator": { "selector": "#check" } }),
                None,
            )
            .await;
        assert_eq!(chk_res["ok"], true, "check #{i} failed: {chk_res}");
    }
    let chk_wait = controller
        .request(
            "browser_wait",
            &json!({
                "tab_id": tab_a,
                "condition": "checked",
                "locator": { "selector": "#check" },
                "equals": true
            }),
            None,
        )
        .await;
    assert_eq!(
        chk_wait["data"]["verification"], "passed",
        "chk_wait failed: {chk_wait}"
    );
    let unchk_res = controller
        .request(
            "browser_act",
            &json!({ "tab_id": tab_a, "action": "uncheck", "locator": { "selector": "#check" } }),
            None,
        )
        .await;
    assert_eq!(unchk_res["ok"], true, "uncheck failed: {unchk_res}");
    let sel_opt_res = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "select_option",
                "locator": { "selector": "#size" },
                "option": "Large"
            }),
            None,
        )
        .await;
    assert_eq!(
        sel_opt_res["ok"], true,
        "select_option failed: {sel_opt_res}"
    );
    let sel_wait = controller
        .request(
            "browser_wait",
            &json!({
                "tab_id": tab_a,
                "condition": "value",
                "locator": { "selector": "#size" },
                "equals": "Large"
            }),
            None,
        )
        .await;
    assert_eq!(
        sel_wait["data"]["verification"], "passed",
        "sel_wait failed: {sel_wait}"
    );

    let r_fill = controller
        .request(
            "browser_act",
            &json!({ "tab_id": tab_a, "action": "fill", "locator": { "selector": "#message" }, "text": "Typed" }),
            None,
        )
        .await;
    assert_eq!(r_fill["ok"], true, "r_fill failed: {r_fill}");
    let r_press = controller
        .request(
            "browser_act",
            &json!({ "tab_id": tab_a, "action": "press", "locator": { "selector": "#message" }, "key": "End" }),
            None,
        )
        .await;
    assert_eq!(r_press["ok"], true, "r_press failed: {r_press}");
    let r_type = controller
        .request(
            "browser_act",
            &json!({ "tab_id": tab_a, "action": "type", "locator": { "selector": "#message" }, "text": " suffix" }),
            None,
        )
        .await;
    assert_eq!(r_type["ok"], true, "r_type failed: {r_type}");
    let r_wait_typed = controller
        .request(
            "browser_wait",
            &json!({
                "tab_id": tab_a,
                "condition": "value",
                "locator": { "selector": "#message" },
                "equals": "Typed suffix",
                "timeout_ms": 1500
            }),
            None,
        )
        .await;
    assert_eq!(
        r_wait_typed["data"]["verification"], "passed",
        "r_wait_typed failed: {r_wait_typed}"
    );

    // 6. Cross-origin iframe (`frame_id`) + Open Shadow DOM
    let child_frame = snap["data"]["frames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["main"] == false)
        .expect("cross-origin child frame listed");
    let frame_id = child_frame["frame_id"].as_str().unwrap();
    let frame_fill = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "fill",
                "locator": { "frame_id": frame_id, "role": "textbox", "name": "Frame message" },
                "text": "Frame-specific"
            }),
            None,
        )
        .await;
    assert_eq!(frame_fill["ok"], true, "frame_fill failed: {frame_fill}");
    assert_eq!(
        controller
            .request(
                "browser_wait",
                &json!({
                    "tab_id": tab_a,
                    "condition": "value",
                    "locator": { "frame_id": frame_id, "role": "textbox", "name": "Frame message" },
                    "equals": "Frame-specific"
                }),
                None
            )
            .await["data"]["verification"],
        "passed"
    );

    let shadow_fill = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "fill",
                "locator": { "role": "textbox", "name": "Shadow message" },
                "text": "Shadow-specific"
            }),
            None,
        )
        .await;
    assert_eq!(shadow_fill["ok"], true, "shadow_fill failed: {shadow_fill}");
    assert_eq!(
        controller
            .request(
                "browser_wait",
                &json!({
                    "tab_id": tab_a,
                    "condition": "value",
                    "locator": { "role": "textbox", "name": "Shadow message" },
                    "equals": "Shadow-specific"
                }),
                None
            )
            .await["data"]["verification"],
        "passed"
    );

    // 7. HTML5 Drag & Drop (`drag`)
    let drag_snap = controller
        .request(
            "browser_read",
            &json!({ "tab_id": tab_a, "operation": "snapshot", "limit": 100 }),
            None,
        )
        .await;
    let d_items = drag_snap["data"]["items"].as_array().unwrap();
    let drag_src_ref = d_items.iter().find(|i| i["name"] == "Drag source").unwrap()["ref"]
        .as_str()
        .unwrap();
    let drop_dst_ref = d_items.iter().find(|i| i["name"] == "Drop target").unwrap()["ref"]
        .as_str()
        .unwrap();
    let drag_res = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "drag",
                "ref": drag_src_ref,
                "to_ref": drop_dst_ref
            }),
            None,
        )
        .await;
    assert_eq!(drag_res["ok"], true, "drag failed: {drag_res}");
    assert_eq!(
        controller
            .request(
                "browser_wait",
                &json!({
                    "tab_id": tab_a,
                    "condition": "text",
                    "locator": { "selector": "#drop-target" },
                    "equals": "Drop received",
                    "timeout_ms": 2500
                }),
                None
            )
            .await["data"]["verification"],
        "passed"
    );

    // 8. Popup quarantine (`POPUP_NOT_ADOPTED` -> `adopt` -> `read` -> `close` -> `TAB_CLOSED`)
    let _ = controller
        .request(
            "browser_act",
            &json!({ "tab_id": tab_a, "action": "click", "locator": { "selector": "#popup" } }),
            None,
        )
        .await;
    let mut popup_id = None;
    for _ in 0..30 {
        let tabs_res = controller
            .request("browser_tabs", &json!({ "operation": "list" }), None)
            .await;
        if let Some(p) = tabs_res["data"]["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["managed"] == false)
        {
            popup_id = p["tab_id"].as_str().map(ToString::to_string);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let popup_id = popup_id.expect("popup tab detected and quarantined");
    assert_eq!(
        controller
            .request(
                "browser_read",
                &json!({ "tab_id": popup_id, "operation": "text" }),
                None
            )
            .await["error"]["code"],
        "POPUP_NOT_ADOPTED"
    );
    assert_eq!(
        controller
            .request(
                "browser_tabs",
                &json!({ "operation": "adopt", "tab_id": popup_id }),
                None
            )
            .await["ok"],
        true
    );
    let popup_txt = controller
        .request(
            "browser_read",
            &json!({ "tab_id": popup_id, "operation": "text" }),
            None,
        )
        .await;
    assert!(popup_txt["data"]["text"]
        .as_str()
        .unwrap()
        .contains("Owned popup"));
    let _ = controller
        .request(
            "browser_tabs",
            &json!({ "operation": "close", "tab_id": popup_id }),
            None,
        )
        .await;
    assert_eq!(
        controller
            .request(
                "browser_read",
                &json!({ "tab_id": popup_id, "operation": "text" }),
                None
            )
            .await["error"]["code"],
        "TAB_CLOSED"
    );

    // 9. JavaScript confirm & prompt dialogs (`pending_dialog`)
    let dlg_click = controller
        .request(
            "browser_act",
            &json!({ "tab_id": tab_a, "action": "click", "locator": { "selector": "#confirm" } }),
            None,
        )
        .await;
    assert_eq!(dlg_click["data"]["verification"], "pending_dialog");
    assert_eq!(
        controller
            .request(
                "browser_read",
                &json!({ "tab_id": tab_a, "operation": "text" }),
                None
            )
            .await["error"]["code"],
        "BROWSER_DIALOG_OPEN"
    );
    assert_eq!(
        controller
            .request(
                "browser_dialog",
                &json!({ "tab_id": tab_a, "operation": "inspect" }),
                None
            )
            .await["data"]["dialog"]["type"],
        "confirm"
    );
    let _ = controller
        .request(
            "browser_dialog",
            &json!({ "tab_id": tab_a, "operation": "dismiss" }),
            None,
        )
        .await;
    assert_eq!(
        controller
            .request(
                "browser_wait",
                &json!({
                    "tab_id": tab_a,
                    "condition": "text",
                    "locator": { "selector": "#dialog-result" },
                    "equals": "Dismissed"
                }),
                None
            )
            .await["data"]["verification"],
        "passed"
    );

    let _ = controller
        .request(
            "browser_act",
            &json!({ "tab_id": tab_a, "action": "click", "locator": { "selector": "#prompt" } }),
            None,
        )
        .await;
    let _ = controller
        .request(
            "browser_dialog",
            &json!({
                "tab_id": tab_a,
                "operation": "accept",
                "prompt_text": "Explicit prompt response"
            }),
            None,
        )
        .await;
    assert_eq!(
        controller
            .request(
                "browser_wait",
                &json!({
                    "tab_id": tab_a,
                    "condition": "text",
                    "locator": { "selector": "#dialog-result" },
                    "equals": "Explicit prompt response"
                }),
                None
            )
            .await["data"]["verification"],
        "passed"
    );

    // 10. Set-of-Marks capture, pixel verification, right_click, mouse_move + click_point single-use
    let shot = controller
        .request(
            "browser_capture",
            &json!({ "tab_id": tab_a, "annotate": true, "max_marks": 30 }),
            None,
        )
        .await;
    assert_eq!(shot["ok"], true, "capture failed: {shot}");
    assert_eq!(shot["data"]["width"], 1280);
    assert_eq!(shot["data"]["height"], 800);
    let cap_id = shot["data"]["capture_id"].as_str().unwrap().to_string();
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(shot["data"]["image"].as_str().unwrap())
        .unwrap();
    let decoded = decode_png(&png_bytes).unwrap();
    assert_eq!((decoded.width, decoded.height), (1280, 800));

    let check_mark = shot["data"]["marks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "checkbox")
        .unwrap()["mark"]
        .as_u64()
        .unwrap();
    assert_eq!(
        controller
            .request(
                "browser_act",
                &json!({
                    "tab_id": tab_a,
                    "action": "click_mark",
                    "capture_id": cap_id,
                    "mark": check_mark
                }),
                None
            )
            .await["ok"],
        true
    );
    assert_eq!(
        controller
            .request(
                "browser_act",
                &json!({
                    "tab_id": tab_a,
                    "action": "click_mark",
                    "capture_id": cap_id,
                    "mark": check_mark
                }),
                None
            )
            .await["error"]["code"],
        "STALE_CAPTURE"
    );

    // 11. Smart SPA v1.1..v1.3: contenteditable multiline fill, Vietnamese diacritic locator, occlusion, paste, select_text & OCR
    let _ = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "navigate",
                "tab_id": tab_a,
                "url": format!("{}/v11", fixture.base_url)
            }),
            None,
        )
        .await;
    let v11_snap = controller
        .request(
            "browser_read",
            &json!({ "tab_id": tab_a, "operation": "snapshot", "include_text": false }),
            None,
        )
        .await;
    let v11_items = v11_snap["data"]["items"].as_array().unwrap();
    let composer = v11_items
        .iter()
        .find(|i| i["role"] == "textbox" && i["name"] == "Bạn đang nghĩ gì?")
        .expect("composer found");
    assert_eq!(composer["value"], "");
    let covered = v11_items
        .iter()
        .find(|i| i["name"] == "Nút bị che")
        .expect("covered button found");
    assert_eq!(covered["occluded"], true);

    let _ = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "fill",
                "ref": composer["ref"],
                "text": "Dòng 1\nDòng 2"
            }),
            None,
        )
        .await;
    let post_act = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "click",
                "locator": { "role": "button", "name": "dang bai viet", "exact": false },
                "observe_after": "diff"
            }),
            None,
        )
        .await;
    assert_eq!(post_act["ok"], true, "post_act failed: {post_act}");
    let changed_status = post_act["data"]["observation"]["changed"]
        .as_array()
        .unwrap()
        .iter()
        .chain(
            post_act["data"]["observation"]["added"]
                .as_array()
                .unwrap()
                .iter(),
        )
        .find(|i| i["role"] == "status")
        .expect("async 35ms status caught by observe_after:diff");
    assert_eq!(changed_status["value"], "Đã đăng: Dòng 1\nDòng 2");

    // Virtual paste + select_text
    assert_eq!(
        controller
            .request(
                "browser_act",
                &json!({
                    "tab_id": tab_a,
                    "action": "paste",
                    "locator": { "selector": "#paste-target" },
                    "text": "Rich paste",
                    "html": "<b>Rich</b> paste"
                }),
                None
            )
            .await["ok"],
        true
    );
    assert_eq!(
        controller
            .request(
                "browser_act",
                &json!({
                    "tab_id": tab_a,
                    "action": "select_text",
                    "locator": { "selector": "#sel-target" },
                    "text": "world",
                    "prefix": "hello ",
                    "suffix": "!"
                }),
                None
            )
            .await["ok"],
        true
    );

    // OCR read + ocr_text wait + click_ocr on HTML5 <canvas>
    let ocr_read = controller
        .request(
            "browser_read",
            &json!({ "tab_id": tab_a, "operation": "ocr" }),
            None,
        )
        .await;
    assert_eq!(ocr_read["ok"], true, "ocr_read failed: {ocr_read}");
    assert_eq!(ocr_read["data"]["source"], "windows_ocr");
    let ocr_cap_id = ocr_read["data"]["capture_id"].as_str().unwrap();

    assert_eq!(
        controller
            .request(
                "browser_act",
                &json!({
                    "tab_id": tab_a,
                    "action": "click_ocr",
                    "capture_id": ocr_cap_id,
                    "text": "CANVAS RUN",
                    "exact": false
                }),
                None
            )
            .await["ok"],
        true
    );
    assert_eq!(
        controller
            .request(
                "browser_wait",
                &json!({
                    "tab_id": tab_a,
                    "condition": "text",
                    "locator": { "selector": "#cv-out" },
                    "equals": "Canvas clicked!"
                }),
                None
            )
            .await["data"]["verification"],
        "passed"
    );

    // 12. Actionability timeout -> RECONCILIATION_REQUIRED -> FRESH_READ_REQUIRED -> reconcile + CancellationToken tab close
    let _ = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "navigate",
                "tab_id": tab_a,
                "url": format!("{}/main?tab=Lifecycle", fixture.base_url)
            }),
            None,
        )
        .await;
    let timed_out = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "fill",
                "locator": { "selector": "#blocked" },
                "text": "must not appear",
                "timeout_ms": 200
            }),
            None,
        )
        .await;
    assert_eq!(timed_out["ok"], false);
    assert_eq!(timed_out["error"]["code"], "BROWSER_TIMEOUT");
    assert_eq!(timed_out["error"]["details"]["delivery"], "unknown");

    assert_eq!(
        controller
            .request(
                "browser_act",
                &json!({
                    "tab_id": tab_a,
                    "action": "fill",
                    "locator": { "selector": "#message" },
                    "text": "blocked"
                }),
                None
            )
            .await["error"]["code"],
        "RECONCILIATION_REQUIRED"
    );
    assert_eq!(
        controller
            .request(
                "browser_tabs",
                &json!({
                    "operation": "reconcile",
                    "tab_id": tab_a,
                    "recovery_note": "No read yet"
                }),
                None
            )
            .await["error"]["code"],
        "FRESH_READ_REQUIRED"
    );
    let _ = controller
        .request(
            "browser_read",
            &json!({ "tab_id": tab_a, "operation": "text" }),
            None,
        )
        .await;
    assert_eq!(
        controller
            .request(
                "browser_tabs",
                &json!({
                    "operation": "reconcile",
                    "tab_id": tab_a,
                    "recovery_note": "Hidden input remained unchanged."
                }),
                None
            )
            .await["ok"],
        true
    );

    // CancellationToken abort during mutating wait closes tab A while preserving tab B!
    let cancel_tok = CancellationToken::new();
    let cancel_trigger = cancel_tok.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(180)).await;
        cancel_trigger.cancel();
    });
    let t_abort = Instant::now();
    let cancelled_act = controller
        .request(
            "browser_act",
            &json!({
                "tab_id": tab_a,
                "action": "fill",
                "locator": { "selector": "#blocked" },
                "text": "aborted",
                "timeout_ms": 8000
            }),
            Some(cancel_tok),
        )
        .await;
    assert_eq!(cancelled_act["error"]["code"], "CANCELLED");
    assert!(t_abort.elapsed() < Duration::from_millis(2000));
    assert_eq!(
        controller
            .request(
                "browser_read",
                &json!({ "tab_id": tab_a, "operation": "text" }),
                None
            )
            .await["error"]["code"],
        "TAB_CLOSED"
    );
    assert!(controller
        .request(
            "browser_read",
            &json!({ "tab_id": tab_b, "operation": "text" }),
            None
        )
        .await["data"]["text"]
        .as_str()
        .unwrap()
        .contains("Browser fixture B"));

    // 13. USER_STOPPED interrupts in-flight browser_wait promptly
    let ctrl_arc = Arc::new(controller);
    let ctrl_wait = Arc::clone(&ctrl_arc);
    let tab_b_wait = tab_b.clone();
    let wait_task = tokio::spawn(async move {
        ctrl_wait
            .request(
                "browser_wait",
                &json!({
                    "tab_id": tab_b_wait,
                    "condition": "url",
                    "equals": "https://never.example/",
                    "timeout_ms": 10000
                }),
                None,
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    let stop_t0 = Instant::now();
    bridge.stopped.store(true, Ordering::SeqCst);
    let ((interrupted_wait, wait_elapsed), ()) = tokio::join!(
        async {
            let res = wait_task.await.unwrap();
            (res, stop_t0.elapsed())
        },
        ctrl_arc.stop("USER_STOPPED")
    );
    assert_eq!(interrupted_wait["error"]["code"], "USER_STOPPED");
    assert!(
        wait_elapsed < Duration::from_millis(1000),
        "expected prompt USER_STOPPED interruption, took {wait_elapsed:?}"
    );

    let _ = ctrl_arc
        .request("browser_session", &json!({ "operation": "end" }), None)
        .await;
    assert!(!ctrl_arc.scoped());

    fixture.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_headless_existing_cdp_connection_reuse_claim_tab_handoff_and_profile_persistence() {
    let channel = if find_chrome_executable().is_some() {
        "chrome"
    } else if find_edge_executable().is_some() {
        "edge"
    } else {
        panic!("Neither Chrome nor Edge executable found on Windows test machine");
    };

    let mut fixture = InMemoryBrowserFixture::start().await;
    let bridge = Arc::new(OcrMockHostBridge::new());
    let controller = BrowserController::with_options(bridge.clone(), false);

    // Part A: Named persistent isolated profile retains cookies across session restarts & supports clear_profile
    let profile_name = format!("parity-persist-{}", std::process::id());
    let _ = controller
        .request(
            "browser_session",
            &json!({ "operation": "clear_profile", "profile": profile_name }),
            None,
        )
        .await;

    let start_p1 = controller
        .request(
            "browser_session",
            &json!({
                "operation": "start",
                "connection": "isolated",
                "browser": channel,
                "headless": true,
                "profile": profile_name
            }),
            None,
        )
        .await;
    assert_eq!(start_p1["ok"], true, "start_p1 failed: {start_p1}");
    assert_eq!(start_p1["data"]["profile"], profile_name);

    let p1_tab = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "new",
                "url": format!("{}/cookie-set", fixture.base_url)
            }),
            None,
        )
        .await;
    assert_eq!(p1_tab["ok"], true);
    let p1_tab_id = p1_tab["data"]["tab_id"].as_str().unwrap().to_string();

    // Verify handoff blocks browser_act with USER_HANDOFF_ACTIVE and resume_handoff invalidates refs
    let _ = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "navigate",
                "tab_id": p1_tab_id,
                "url": format!("{}/main?tab=Handoff", fixture.base_url)
            }),
            None,
        )
        .await;
    let pre_handoff_snap = controller
        .request(
            "browser_read",
            &json!({ "tab_id": p1_tab_id, "operation": "snapshot", "include_text": false }),
            None,
        )
        .await;
    let old_ref = pre_handoff_snap["data"]["items"][0]["ref"]
        .as_str()
        .unwrap()
        .to_string();

    let handoff_res = controller
        .request(
            "browser_session",
            &json!({ "operation": "handoff", "reason": "Manual verification test" }),
            None,
        )
        .await;
    assert_eq!(handoff_res["ok"], true);
    assert_eq!(handoff_res["data"]["handoff"]["active"], true);

    let blocked_act = controller
        .request(
            "browser_act",
            &json!({ "tab_id": p1_tab_id, "action": "click", "ref": old_ref }),
            None,
        )
        .await;
    assert_eq!(blocked_act["error"]["code"], "USER_HANDOFF_ACTIVE");

    let resumed_res = controller
        .request(
            "browser_session",
            &json!({ "operation": "resume_handoff" }),
            None,
        )
        .await;
    assert_eq!(resumed_res["ok"], true);
    assert_eq!(resumed_res["data"]["handoff_resumed"], true);

    let stale_after_resume = controller
        .request(
            "browser_act",
            &json!({ "tab_id": p1_tab_id, "action": "click", "ref": old_ref }),
            None,
        )
        .await;
    assert_eq!(stale_after_resume["error"]["code"], "STALE_BROWSER_REF");
    assert!(
        stale_after_resume["error"]["details"]["fresh_snapshot"]["items"]
            .as_array()
            .is_some(),
        "expected inline fresh_snapshot on STALE_BROWSER_REF: {stale_after_resume}"
    );

    let _ = controller
        .request("browser_session", &json!({ "operation": "end" }), None)
        .await;

    let listed_profiles = controller
        .request(
            "browser_session",
            &json!({ "operation": "list_profiles" }),
            None,
        )
        .await;
    assert!(listed_profiles["data"]["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p.as_str() == Some(profile_name.as_str())));

    let start_p2 = controller
        .request(
            "browser_session",
            &json!({
                "operation": "start",
                "connection": "isolated",
                "browser": channel,
                "headless": true,
                "profile": profile_name
            }),
            None,
        )
        .await;
    assert_eq!(start_p2["ok"], true);
    let p2_tab = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "new",
                "url": format!("{}/cookie-read", fixture.base_url)
            }),
            None,
        )
        .await;
    let p2_tab_id = p2_tab["data"]["tab_id"].as_str().unwrap();
    let cookie_text = controller
        .request(
            "browser_read",
            &json!({ "tab_id": p2_tab_id, "operation": "text" }),
            None,
        )
        .await;
    assert!(
        cookie_text["data"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("agy_session=retained_123"),
        "expected retained cookie in {cookie_text}"
    );
    let _ = controller
        .request("browser_session", &json!({ "operation": "end" }), None)
        .await;
    let cleared = controller
        .request(
            "browser_session",
            &json!({ "operation": "clear_profile", "profile": profile_name }),
            None,
        )
        .await;
    assert_eq!(cleared["ok"], true);

    // Part B: Direct-CDP `connection: "existing"` mode against a live running Chrome
    // Verifies pooled `reused_connection: true`, user-tab isolation, fail-closed `claim_tab`, and `mark_deliverable` preservation!
    let pre_opened = agy_browser::IsolatedBrowserProcess::launch(channel, true, None, 20000)
        .await
        .expect("pre_opened browser launch");
    let ws_url = agy_browser::read_devtools_active_port_file(
        &pre_opened.profile_dir.join("DevToolsActivePort"),
    )
    .expect("DevToolsActivePort ws url");
    let parsed_ws = url::Url::parse(&ws_url).expect("parse ws url");
    let cdp_http_endpoint = format!("http://127.0.0.1:{}", parsed_ws.port().unwrap());

    // Pre-open a user tab inside the browser BEFORE `BrowserController` attaches
    let user_url = format!("{}/main?tab=UserPreExisting", fixture.base_url);
    let created_user = pre_opened
        .conn
        .send(
            None,
            "Target.createTarget",
            json!({ "url": user_url }),
            5000,
        )
        .await
        .expect("create user target");
    let user_target_id = created_user["targetId"].as_str().unwrap().to_string();

    // Wait briefly for the user tab title ("AGY browser UserPreExisting") to settle
    let mut user_ready = false;
    for _ in 0..40 {
        if let Ok(t_res) = pre_opened
            .conn
            .send(None, "Target.getTargets", json!({}), 2000)
            .await
        {
            if t_res["targetInfos"]
                .as_array()
                .map(|arr| {
                    arr.iter().any(|t| {
                        t["targetId"].as_str() == Some(user_target_id.as_str())
                            && t["title"].as_str() == Some("AGY browser UserPreExisting")
                    })
                })
                .unwrap_or(false)
            {
                user_ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(user_ready, "Pre-existing user tab did not finish loading");

    let _env_guard = env_test_lock().lock().await;
    std::env::remove_var("AGY_EXTENSION_HUB_TEST_URL");
    std::env::remove_var("AGY_EXTENSION_HUB_TEST_TOKEN");
    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", "0123456789abcdef0123456789abcdef");
    std::env::set_var("AGY_CHROME_CDP_TEST_ENDPOINT", &cdp_http_endpoint);

    // Omit `connection` so default `connection: "existing"` is exercised!
    let attach1 = controller
        .request("browser_session", &json!({ "operation": "start" }), None)
        .await;
    assert_eq!(attach1["ok"], true, "attach1 failed: {attach1}");
    assert_eq!(attach1["data"]["connection"], "existing");
    assert_eq!(attach1["data"]["reused_connection"], false);

    // Pre-existing user tab is NOT in owned `list`, but IS visible in `list_user_tabs`
    let owned_list = controller
        .request("browser_tabs", &json!({ "operation": "list" }), None)
        .await;
    assert!(owned_list["data"]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["url"].as_str() != Some(user_url.as_str())));

    let user_list = controller
        .request(
            "browser_tabs",
            &json!({ "operation": "list_user_tabs" }),
            None,
        )
        .await;
    assert_eq!(user_list["ok"], true);
    let cand = user_list["data"]["user_tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["url"].as_str() == Some(user_url.as_str()))
        .expect("found pre-existing user tab in list_user_tabs");
    let cid = cand["candidate_id"].as_str().unwrap();

    // Fail-closed claim_tab when expected_title mismatches
    let bad_claim = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "claim_tab",
                "candidate_id": cid,
                "expected_url": user_url,
                "expected_title": "Wrong Title"
            }),
            None,
        )
        .await;
    assert_eq!(bad_claim["error"]["code"], "CLAIM_MISMATCH");

    // Exact match claim_tab succeeds and sets keep_open: true
    let good_claim = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "claim_tab",
                "candidate_id": cid,
                "expected_url": user_url,
                "expected_title": "AGY browser UserPreExisting"
            }),
            None,
        )
        .await;
    assert_eq!(good_claim["ok"], true, "good_claim failed: {good_claim}");
    assert_eq!(good_claim["data"]["claimed_user_tab"], true);
    assert_eq!(good_claim["data"]["keep_open"], true);

    // Open an agent work tab & mark it deliverable; retrying `new` on the same URL reuses the existing tab instead of spawning duplicates
    let deliv_url = format!("{}/next?tab=Deliverable", fixture.base_url);
    let deliv_tab = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "new",
                "url": &deliv_url
            }),
            None,
        )
        .await;
    let deliv_id = deliv_tab["data"]["tab_id"].as_str().unwrap().to_string();
    let reused_tab_2 = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "new",
                "url": &deliv_url,
                "keep_open": true
            }),
            None,
        )
        .await;
    assert_eq!(reused_tab_2["ok"], true);
    assert_eq!(reused_tab_2["data"]["tab_id"].as_str().unwrap(), deliv_id);
    assert_eq!(reused_tab_2["data"]["reused_tab"], true);
    assert_eq!(reused_tab_2["data"]["keep_open"], true);
    let reused_tab_3 = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "new",
                "url": &deliv_url
            }),
            None,
        )
        .await;
    assert_eq!(reused_tab_3["ok"], true);
    assert_eq!(reused_tab_3["data"]["tab_id"].as_str().unwrap(), deliv_id);
    assert_eq!(reused_tab_3["data"]["reused_tab"], true);
    let listed_tabs = controller
        .request("browser_tabs", &json!({ "operation": "list" }), None)
        .await;
    let same_url_count = listed_tabs["data"]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["url"].as_str() == Some(deliv_url.as_str()))
        .count();
    assert_eq!(same_url_count, 1, "expected deduplicated work tab count == 1");
    let marked = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "mark_deliverable",
                "tab_id": deliv_id,
                "keep_open": true
            }),
            None,
        )
        .await;
    assert_eq!(marked["ok"], true);
    assert_eq!(marked["data"]["keep_open"], true);

    let end1 = controller
        .request("browser_session", &json!({ "operation": "end" }), None)
        .await;
    assert_eq!(end1["ok"], true);

    // Both the claimed user tab AND the deliverable work tab remain open in Chrome!
    let after_targets = pre_opened
        .conn
        .send(None, "Target.getTargets", json!({}), 4000)
        .await
        .expect("getTargets after end1");
    let open_urls: Vec<String> = after_targets["targetInfos"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["type"] == "page")
        .filter_map(|t| t["url"].as_str().map(ToString::to_string))
        .collect();
    assert!(open_urls.contains(&user_url));
    assert!(open_urls.contains(&format!("{}/next?tab=Deliverable", fixture.base_url)));

    // Second `browser_session start` reuses the pooled `cachedAttachedBrowser` WebSocket (`reused_connection: true`)!
    let attach2 = controller
        .request("browser_session", &json!({ "operation": "start" }), None)
        .await;
    assert_eq!(attach2["ok"], true, "attach2 failed: {attach2}");
    assert_eq!(attach2["data"]["reused_connection"], true);

    let _ = controller
        .request("browser_session", &json!({ "operation": "end" }), None)
        .await;
    assert!(!controller.scoped());

    // Live-mode `browser_tabs` (`new` / `list` / `list_user_tabs`) auto-starts `connection: "existing"`
    // when no session is scoped yet, and never auto-resumes after `USER_STOPPED`.
    controller.set_auto_start_on_tabs(true);
    let auto_tab = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "new",
                "url": format!("{}/next?tab=AutoAttach", fixture.base_url)
            }),
            None,
        )
        .await;
    assert_eq!(auto_tab["ok"], true, "auto_tab failed: {auto_tab}");
    assert!(controller.scoped());
    assert!(controller.active());

    controller.stop("USER_STOPPED").await;
    let blocked_after_stop = controller
        .request(
            "browser_tabs",
            &json!({
                "operation": "new",
                "url": format!("{}/next?tab=AfterStop", fixture.base_url)
            }),
            None,
        )
        .await;
    assert_eq!(blocked_after_stop["ok"], false);
    assert_eq!(blocked_after_stop["error"]["code"], "BROWSER_DISCONNECTED");
    assert!(!controller.active());

    let _ = controller
        .request("browser_session", &json!({ "operation": "end" }), None)
        .await;
    controller.shutdown().await;

    std::env::remove_var("AGY_CHROME_CDP_TEST_ENDPOINT");
    std::env::remove_var("AGY_DESKTOP_TEST_SCOPE");
    drop(_env_guard);
    pre_opened.close_and_cleanup().await;
    fixture.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_text_deltas_wait_and_reset_in_real_chrome() {
    let _guard = env_test_lock().lock().await;
    let mut fixture = InMemoryBrowserFixture::start().await;
    let ctrl = BrowserController::with_options(Arc::new(OcrMockHostBridge::new()), false);
    ctrl.request_result(
        "browser_session",
        &json!({"operation":"start","connection":"isolated","browser":"chrome","headless":true}),
        None,
    )
    .await
    .unwrap();
    let tab = ctrl
        .request_result(
            "browser_tabs",
            &json!({"operation":"new","url":format!("{}/main?tab=A",fixture.base_url)}),
            None,
        )
        .await
        .unwrap();
    let id = &tab["tab_id"];
    let first = ctrl
        .request_result(
            "browser_read",
            &json!({"tab_id":id,"operation":"live"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(first["kind"], "full");
    assert!(
        first["text"].as_str().unwrap().contains("Timer idle"),
        "{first}"
    );
    let same = ctrl
        .request_result(
            "browser_read",
            &json!({"tab_id":id,"operation":"live","after":first["revision"],"wait_ms":35}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(same["kind"], "unchanged");
    assert!(same.get("text").is_none());
    ctrl.request_result(
        "browser_act",
        &json!({"tab_id":id,"action":"click","locator":{"selector":"#arm"}}),
        None,
    )
    .await
    .unwrap();
    let now = Instant::now();
    let diff = ctrl
        .request_result(
            "browser_read",
            &json!({"tab_id":id,"operation":"live","after":first["revision"],"wait_ms":3000}),
            None,
        )
        .await
        .unwrap();
    assert!(now.elapsed().as_millis() < 2500);
    assert_eq!(diff["kind"], "delta", "{diff}");
    assert!(diff["lines"].to_string().contains("Changed after capture"));
    assert_ne!(diff["revision"], first["revision"]);
    assert!(diff.to_string().len() < first.to_string().len());
    eprintln!(
        "live bytes full={} unchanged={} delta={} wait={}ms",
        first.to_string().len(),
        same.to_string().len(),
        diff.to_string().len(),
        diff["elapsed_ms"]
    );
    for (after, tail) in [(&first["revision"], false), (&diff["revision"], true)] {
        let reset = ctrl
            .request_result(
                "browser_read",
                &json!({"tab_id":id,"operation":"live","after":after,"tail":tail}),
                None,
            )
            .await
            .unwrap();
        assert_eq!(reset["reset"], true);
        assert_eq!(reset["kind"], "full");
    }
    ctrl.shutdown().await;
    fixture.stop();
}
