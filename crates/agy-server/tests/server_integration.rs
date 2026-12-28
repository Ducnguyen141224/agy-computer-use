use agy_protocol::INSTRUCTIONS;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use uuid::Uuid;

fn bin_exe() -> &'static str {
    env!("CARGO_BIN_EXE_agy-computer-use")
}

fn test_scope_hex() -> String {
    Uuid::new_v4().simple().to_string()
}

fn rpc_call(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    id: i64,
    method: &str,
    params: Value,
) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    });
    writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(!line.is_empty(), "EOF waiting for reply to {method}");
    serde_json::from_str(&line).unwrap()
}

#[test]
fn mcp_stdio_end_to_end_protocol_uia3_browser_and_quickjs_workflow() {
    let mut child = Command::new(bin_exe())
        .env("AGY_DESKTOP_TEST_SCOPE", test_scope_hex())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn agy-computer-use MCP stdio");

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);

    // 1. initialize + notifications/initialized
    let init = rpc_call(
        &mut stdin,
        &mut reader,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "server-integration-test", "version": "1.0.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "agy-computer-use");
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(init["result"]["instructions"], INSTRUCTIONS);

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized","params":{{}}}}"#
    )
    .unwrap();
    stdin.flush().unwrap();

    // 2. tools/list (20 tools) & resources/list (11 guides) & resources/read
    let tools_list = rpc_call(&mut stdin, &mut reader, 2, "tools/list", json!({}));
    assert_eq!(tools_list["result"]["tools"].as_array().unwrap().len(), 20);

    let res_list = rpc_call(&mut stdin, &mut reader, 3, "resources/list", json!({}));
    assert_eq!(
        res_list["result"]["resources"].as_array().unwrap().len(),
        11
    );

    let res_read = rpc_call(
        &mut stdin,
        &mut reader,
        4,
        "resources/read",
        json!({ "uri": "agy://guides/runtime" }),
    );
    assert!(res_read["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("desktop_run"));

    let bad_res = rpc_call(
        &mut stdin,
        &mut reader,
        5,
        "resources/read",
        json!({ "uri": "agy://guides/missing" }),
    );
    assert!(bad_res.get("error").is_some());

    // 3. browser_session info, desktop_help, desktop_context
    let b_info = rpc_call(
        &mut stdin,
        &mut reader,
        6,
        "tools/call",
        json!({ "name": "browser_session", "arguments": { "operation": "info" } }),
    );
    assert_eq!(b_info["result"]["isError"], false);
    let b_data: Value =
        serde_json::from_str(b_info["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(b_data["active"], false);

    let help_res = rpc_call(
        &mut stdin,
        &mut reader,
        7,
        "tools/call",
        json!({ "name": "desktop_help", "arguments": { "topic": "core" } }),
    );
    assert_eq!(help_res["result"]["isError"], false);

    let ctx_upd = rpc_call(
        &mut stdin,
        &mut reader,
        8,
        "tools/call",
        json!({
            "name": "desktop_context",
            "arguments": { "operation": "update", "goal": "Pure Rust E2E", "next_step": "Check status" }
        }),
    );
    assert_eq!(ctx_upd["result"]["isError"], false);
    let ctx_data: Value =
        serde_json::from_str(ctx_upd["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(ctx_data["goal"], "Pure Rust E2E");

    // 4. desktop_system status (UIA3 STA engine)
    let sys_status = rpc_call(
        &mut stdin,
        &mut reader,
        9,
        "tools/call",
        json!({ "name": "desktop_system", "arguments": { "operation": "status" } }),
    );
    assert_eq!(sys_status["result"]["isError"], false);
    let status_data: Value =
        serde_json::from_str(sys_status["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status_data["platform"], "windows");
    assert_eq!(status_data["accessibility"], "UIA3 (CUIAutomation8)");
    assert_eq!(status_data["version"], env!("CARGO_PKG_VERSION"));
    let is_interactive = status_data["interactive_desktop"]
        .as_bool()
        .unwrap_or(false);

    // 5. desktop_windows respects interactive_desktop security boundary
    let win_list = rpc_call(
        &mut stdin,
        &mut reader,
        10,
        "tools/call",
        json!({ "name": "desktop_windows", "arguments": { "limit": 3 } }),
    );
    let win_payload: Value =
        serde_json::from_str(win_list["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    if is_interactive {
        assert_eq!(win_list["result"]["isError"], false);
        assert!(win_payload["windows"].is_array());
    } else {
        assert_eq!(win_list["result"]["isError"], true);
        assert_eq!(win_payload["error"]["code"], "DESKTOP_UNAVAILABLE");
    }

    // 6. Browser-scoped QuickJS workflow (`browser_session` isolated headless + `desktop_run` persistent state)
    let b_start = rpc_call(
        &mut stdin,
        &mut reader,
        11,
        "tools/call",
        json!({
            "name": "browser_session",
            "arguments": { "operation": "start", "connection": "isolated", "headless": true }
        }),
    );
    if b_start["result"]["isError"] == json!(false) {
        let nested = rpc_call(
            &mut stdin,
            &mut reader,
            110,
            "tools/call",
            json!({"name":"desktop_run","arguments":{
                "browser_once":"existing", "code":"return 1;"
            }}),
        );
        assert_eq!(nested["result"]["isError"], true);
        assert!(nested.to_string().contains("BROWSER_SESSION_EXISTS"));
        // While browser_session is active, desktop_windows must be blocked with BROWSER_SCOPE_ACTIVE
        let blocked = rpc_call(
            &mut stdin,
            &mut reader,
            12,
            "tools/call",
            json!({ "name": "desktop_windows", "arguments": { "limit": 1 } }),
        );
        assert_eq!(blocked["result"]["isError"], true);
        let blocked_data: Value =
            serde_json::from_str(blocked["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(blocked_data["error"]["code"], "BROWSER_SCOPE_ACTIVE");

        let run1 = rpc_call(
            &mut stdin,
            &mut reader,
            13,
            "tools/call",
            json!({
                "name": "desktop_run",
                "arguments": {
                    "code": "state.counter = (state.counter || 0) + 1; const t = browser.openTab('about:blank'); return { counter: state.counter, tabId: t.tabId };"
                }
            }),
        );
        assert_eq!(run1["result"]["isError"], false, "run1 failed: {run1}");
        let run1_data: Value =
            serde_json::from_str(run1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(run1_data["result"]["counter"], 1);

        let run2 = rpc_call(
            &mut stdin,
            &mut reader,
            14,
            "tools/call",
            json!({
                "name": "desktop_run",
                "arguments": {
                    "code": "state.counter += 1; const listed = browser.tabs({ operation: 'list' }); return { counter: state.counter, tabs: listed.tabs.length };"
                }
            }),
        );
        assert_eq!(run2["result"]["isError"], false, "run2 failed: {run2}");
        let run2_data: Value =
            serde_json::from_str(run2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(run2_data["result"]["counter"], 2);
        assert_eq!(run2_data["result"]["tabs"], 1);

        let b_end = rpc_call(
            &mut stdin,
            &mut reader,
            15,
            "tools/call",
            json!({ "name": "browser_session", "arguments": { "operation": "end" } }),
        );
        assert_eq!(b_end["result"]["isError"], false);

        // A single MCP call owns its session. Both outcomes must clean up,
        // and browser-only code must never inherit desktop permissions.
        for (id, code, fails) in [
            (160, "const t=browser.openTab('about:blank'); return {count:browser.tabs({operation:'list'}).tabs.length};", false),
            (162, "desktop.windows({});", true),
        ] {
            let once = rpc_call(
                &mut stdin, &mut reader, id, "tools/call",
                json!({"name":"desktop_run","arguments":{
                    "browser_once":"isolated_headless", "code":code
                }}),
            );
            assert_eq!(once["result"]["isError"], fails, "{once}");
            let body: Value = serde_json::from_str(once["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            if fails {
                assert!(body.to_string().contains("BROWSER_SCOPE_ACTIVE"), "{body}");
            } else {
                assert_eq!(body["result"]["count"], 1);
            }
            let info = rpc_call(
                &mut stdin, &mut reader, id + 1, "tools/call",
                json!({"name":"browser_session","arguments":{"operation":"info"}}),
            );
            let state: Value = serde_json::from_str(info["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(state["scoped"], false, "{state}");
        }

        // Starting again and calling `desktop_system { operation: "control_end" }` must also end browser scope cleanly
        let b_start2 = rpc_call(
            &mut stdin,
            &mut reader,
            150,
            "tools/call",
            json!({
                "name": "browser_session",
                "arguments": { "operation": "start", "connection": "isolated", "headless": true }
            }),
        );
        assert_eq!(b_start2["result"]["isError"], false);

        let c_end = rpc_call(
            &mut stdin,
            &mut reader,
            151,
            "tools/call",
            json!({ "name": "desktop_system", "arguments": { "operation": "control_end" } }),
        );
        assert_eq!(c_end["result"]["isError"], false, "control_end failed: {c_end}");

        let b_info_after = rpc_call(
            &mut stdin,
            &mut reader,
            152,
            "tools/call",
            json!({ "name": "browser_session", "arguments": { "operation": "info" } }),
        );
        let b_info_data: Value = serde_json::from_str(
            b_info_after["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(b_info_data["active"], false);
        assert_eq!(b_info_data["scoped"], false);

        // One stop must block every retry, including browser_once, until
        // the host sends an explicit direct resume after new user input.
        let mut call = |id, name: &str, arguments: Value| -> Value {
            let reply = rpc_call(
                &mut stdin,
                &mut reader,
                id,
                "tools/call",
                json!({"name":name, "arguments":arguments}),
            );
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let start = json!({"operation":"start","connection":"isolated","headless":true});
        assert_eq!(call(170, "browser_session", start)["ok"], true);
        let stopped = call(171, "desktop_system", json!({"operation":"control_stop"}));
        assert_eq!(stopped["paused"], true, "{stopped}");
        for (id, args) in [
            (172, json!({"code":"return 1;"})),
            (173, json!({"browser_once":"isolated_headless","code":"return 2;"})),
        ] {
            let blocked = call(id, "desktop_run", args);
            assert_eq!(blocked["error"]["code"], "USER_STOPPED", "{blocked}");
            assert_eq!(blocked["error"]["details"]["delivery"], "not_sent");
            assert_eq!(blocked["control_recovery"]["requires_new_user_instruction"], true);
            assert_eq!(blocked["control_recovery"]["arguments"]["operation"], "control_resume");
        }
        assert_eq!(call(174, "desktop_system", json!({"operation":"control_status"}))["paused"], true);
        let resumed = call(175, "desktop_system", json!({"operation":"control_resume"}));
        assert_eq!(resumed["paused"], false, "{resumed}");
        assert_eq!(call(176, "browser_session", json!({"operation":"info"}))["scoped"], false);
        let fresh = call(177, "desktop_run", json!({
            "browser_once":"isolated_headless", "code":"return browser.openTab('about:blank').id.length > 0;"
        }));
        assert_eq!(fresh["result"], true, "{fresh}");
    }

    let _ = rpc_call(
        &mut stdin,
        &mut reader,
        16,
        "tools/call",
        json!({ "name": "desktop_system", "arguments": { "operation": "control_end" } }),
    );

    drop(stdin);
    let status = child.wait().expect("MCP server exits cleanly on stdin EOF");
    assert!(status.success());
}

#[test]
fn cli_named_pipe_daemon_reuse_and_shutdown() {
    let pipe = format!("agy-srv-cli-{}", Uuid::new_v4().simple());
    let scope = test_scope_hex();

    let out1 = Command::new(bin_exe())
        .env("AGY_DESKTOP_TEST_SCOPE", &scope)
        .args(["status", "--pipe", &pipe])
        .output()
        .expect("run CLI status 1");
    assert!(
        out1.status.success(),
        "CLI status 1 failed: {}",
        String::from_utf8_lossy(&out1.stdout)
    );
    let j1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(j1["ok"], true);
    assert_eq!(j1["data"]["platform"], "windows");
    let pid1 = j1["data"]["process_id"].as_i64().unwrap();

    let out2 = Command::new(bin_exe())
        .env("AGY_DESKTOP_TEST_SCOPE", &scope)
        .args(["status", "--pipe", &pipe])
        .output()
        .expect("run CLI status 2");
    assert!(out2.status.success());
    let j2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(j2["data"]["process_id"].as_i64().unwrap(), pid1);

    let stop = Command::new(bin_exe())
        .env("AGY_DESKTOP_TEST_SCOPE", &scope)
        .args(["daemon-stop", "--pipe", &pipe])
        .output()
        .expect("run CLI daemon-stop");
    assert!(stop.status.success());
    let jstop: Value = serde_json::from_slice(&stop.stdout).unwrap();
    assert_eq!(jstop["data"]["stopped"], true);

    // Stopping a non-running daemon must still exit 0 (idempotent daemon stop)
    let stop_again = Command::new(bin_exe())
        .env("AGY_DESKTOP_TEST_SCOPE", &scope)
        .args(["daemon-stop", "--pipe", &pipe])
        .output()
        .expect("run CLI daemon-stop when already stopped");
    assert!(stop_again.status.success());
    let jstop2: Value = serde_json::from_slice(&stop_again.stdout).unwrap();
    assert_eq!(jstop2["ok"], false);
}

#[test]
fn native_messaging_host_stdio_framing_ping() {
    let mut child = Command::new(bin_exe())
        .env("AGY_DESKTOP_TEST_SCOPE", test_scope_hex())
        .args([
            "--native-host",
            "chrome-extension://mpgcmkbhhailhoejnoojlllppnibibok/",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn --native-host");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    let payload = br#"{"op":"ping"}"#;
    stdin
        .write_all(&(payload.len() as u32).to_le_bytes())
        .unwrap();
    stdin.write_all(payload).unwrap();
    stdin.flush().unwrap();

    let mut len_buf = [0u8; 4];
    stdout.read_exact(&mut len_buf).unwrap();
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut body = vec![0u8; len];
    stdout.read_exact(&mut body).unwrap();

    let reply: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["ok"], true);

    drop(stdin);
    let _ = child.wait();
}

#[test]
fn ffi_c_abi_auto_launches_daemon_calls_windows_engine_and_shuts_down() {
    use agy_desktop::{
        agy_call, agy_client, agy_client_create, agy_client_destroy, agy_free, agy_init,
        AGY_ABI_VERSION, AGY_OK,
    };
    use std::ffi::{c_char, CStr, CString};
    use std::ptr;

    let pipe_str = format!("agy-srv-ffi-{}", Uuid::new_v4().simple());
    let helper_wide: Vec<u16> = bin_exe().encode_utf16().chain(std::iter::once(0)).collect();
    let pipe_wide: Vec<u16> = pipe_str.encode_utf16().chain(std::iter::once(0)).collect();

    assert_eq!(agy_init(AGY_ABI_VERSION), AGY_OK);
    let mut client: *mut agy_client = ptr::null_mut();
    assert_eq!(
        unsafe { agy_client_create(helper_wide.as_ptr(), pipe_wide.as_ptr(), &mut client) },
        AGY_OK
    );
    assert!(!client.is_null());

    let call_json = |method: &str, params: &str| -> Value {
        let m = CString::new(method).unwrap();
        let p = CString::new(params).unwrap();
        let mut resp: *mut c_char = ptr::null_mut();
        let code = unsafe { agy_call(client, m.as_ptr(), p.as_ptr(), &mut resp) };
        assert_eq!(code, AGY_OK, "agy_call({method}) returned status {code}");
        assert!(!resp.is_null());
        let text = unsafe { CStr::from_ptr(resp) }
            .to_str()
            .unwrap()
            .to_string();
        unsafe {
            agy_free(resp);
        }
        serde_json::from_str(&text).unwrap()
    };

    let status = call_json("system", "{\n  \"operation\": \"status\"\n}");
    assert_eq!(status["ok"], true);
    assert_eq!(status["data"]["platform"], "windows");
    assert_eq!(status["data"]["accessibility"], "UIA3 (CUIAutomation8)");

    let stopped = call_json("shutdown", "{}");
    assert_eq!(stopped["ok"], true);
    assert_eq!(stopped["data"]["stopped"], true);

    unsafe {
        agy_client_destroy(client);
    }
}

#[test]
fn setup_extension_spawns_hub_without_inheriting_stdio_pipes() {
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp_state = std::env::temp_dir().join(format!("agy-hub-pipe-{}.json", Uuid::new_v4().simple()));
    let (tx, rx) = mpsc::channel();
    let exe = bin_exe();
    let state_arg = tmp_state.clone();
    std::thread::spawn(move || {
        let out = Command::new(exe)
            .arg("--setup-extension")
            .env("AGY_DESKTOP_TEST_SCOPE", test_scope_hex())
            .env("AGY_EXTENSION_HUB_STATE_FILE", &state_arg)
            .output();
        let _ = tx.send(out);
    });

    let output = rx
        .recv_timeout(Duration::from_secs(8))
        .expect("--setup-extension hung waiting for child stdout/stderr EOF")
        .expect("run --setup-extension");
    assert!(
        output.status.success(),
        "--setup-extension exited non-zero: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid setup-extension json");
    assert_eq!(parsed["extension_hub_ready"], true);

    if let Ok(raw) = std::fs::read_to_string(&tmp_state) {
        if let Ok(st) = serde_json::from_str::<Value>(&raw) {
            if let Some(pid) = st.get("pid").and_then(Value::as_u64) {
                let _ = Command::new("taskkill.exe")
                    .args(["/PID", &pid.to_string(), "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    let _ = std::fs::remove_file(&tmp_state);
}

#[test]
fn self_test_flag_reports_20_tools_and_exits_fast() {
    use std::time::{Duration, Instant};

    let fake_home = std::env::temp_dir().join(format!("agy-selftest-{}", Uuid::new_v4().simple()));
    let started = Instant::now();
    let out = Command::new(bin_exe())
        .arg("--self-test")
        .env("AGY_DESKTOP_TEST_SCOPE", test_scope_hex())
        .env("USERPROFILE", &fake_home)
        .output()
        .expect("run --self-test");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "--self-test took too long: {:?}",
        started.elapsed()
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid --self-test json");
    assert_eq!(parsed["mcp_tools_count"], 20);
    assert_eq!(parsed["guides_count"], 11);
    assert_eq!(parsed["version"], env!("CARGO_PKG_VERSION"));
    let _ = std::fs::remove_dir_all(&fake_home);
}
