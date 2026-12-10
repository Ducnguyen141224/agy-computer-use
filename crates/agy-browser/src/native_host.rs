use crate::extension_hub::ensure_extension_hub;
use crate::util::{
    agy_app_data_dir, has_any_test_scope, AGY_EXTENSION_ORIGIN, AGY_NATIVE_HOST_NAME,
};
use agy_protocol::{AgyError, AgyResult};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static NATIVE_HOST_REGISTERED_ONCE: AtomicBool = AtomicBool::new(false);

/// Encodes a JSON value into Chrome Native Messaging 4-byte UInt32LE length-prefixed framing.
pub fn encode_native_message(payload: &Value) -> AgyResult<Vec<u8>> {
    let body = serde_json::to_vec(payload)
        .map_err(|e| AgyError::new("NATIVE_HOST_ERROR", format!("JSON serialize failed: {e}")))?;
    if body.len() > 1024 * 1024 {
        return Err(AgyError::new(
            "NATIVE_HOST_ERROR",
            "Native message too large.",
        ));
    }
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&(body.len() as u32).to_le_bytes());
    framed.extend_from_slice(&body);
    Ok(framed)
}

/// Reads a single Chrome Native Messaging 4-byte UInt32LE length-prefixed JSON message from `reader`.
pub fn read_native_message_from<R: Read>(reader: &mut R) -> AgyResult<Option<Value>> {
    let mut header = [0u8; 4];
    let mut header_read = 0usize;
    while header_read < 4 {
        match reader.read(&mut header[header_read..]) {
            Ok(0) => {
                if header_read == 0 {
                    return Ok(None);
                }
                return Err(AgyError::new(
                    "NATIVE_HOST_ERROR",
                    "Truncated native message header.",
                ));
            }
            Ok(n) => header_read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(AgyError::new(
                    "NATIVE_HOST_ERROR",
                    format!("Failed reading native message header: {e}"),
                ))
            }
        }
    }
    let expected_len = u32::from_le_bytes(header) as usize;
    if expected_len > 1024 * 1024 {
        return Err(AgyError::new(
            "NATIVE_HOST_ERROR",
            "Native message too large.",
        ));
    }
    let mut body = vec![0u8; expected_len];
    let mut body_read = 0usize;
    while body_read < expected_len {
        match reader.read(&mut body[body_read..]) {
            Ok(0) => {
                return Err(AgyError::new(
                    "NATIVE_HOST_ERROR",
                    "Truncated native message payload.",
                ))
            }
            Ok(n) => body_read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(AgyError::new(
                    "NATIVE_HOST_ERROR",
                    format!("Failed reading native message payload: {e}"),
                ))
            }
        }
    }
    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| AgyError::new("NATIVE_HOST_ERROR", format!("Invalid native JSON: {e}")))?;
    Ok(Some(parsed))
}

/// Writes a single Chrome Native Messaging 4-byte UInt32LE length-prefixed JSON message to `writer`.
pub fn write_native_message_to<W: Write>(writer: &mut W, payload: &Value) -> AgyResult<()> {
    let framed = encode_native_message(payload)?;
    writer
        .write_all(&framed)
        .and_then(|()| writer.flush())
        .map_err(|e| {
            AgyError::new(
                "NATIVE_HOST_ERROR",
                format!("Failed writing native message: {e}"),
            )
        })
}

/// Registers `%LOCALAPPDATA%\agy-computer-use\com.antigravity.computer_use.json` and `native-host.cmd`
/// pointing to `<exe> --native-host`, and writes `HKCU` registry keys for Google Chrome & Microsoft Edge.
///
/// Safety guard: never overwrites registry if `AGY_DESKTOP_TEST_SCOPE` is set (unless `force == true`)
/// or if `current_exe()` is a `cargo test` harness binary rather than `agy-computer-use.exe` (unless `explicit_exe` is given).
pub fn ensure_native_messaging_host_registered(force: bool, explicit_exe: Option<&Path>) -> bool {
    if NATIVE_HOST_REGISTERED_ONCE.load(Ordering::SeqCst) && !force {
        return true;
    }
    if !cfg!(windows) {
        return false;
    }
    if has_any_test_scope() && !force && explicit_exe.is_none() {
        return false;
    }

    let exe_buf = match explicit_exe {
        Some(p) => p.to_path_buf(),
        None => {
            let Ok(cur) = env::current_exe() else {
                return false;
            };
            // Avoid accidentally registering a transient `agy_browser-<hash>.exe` test binary into HKCU!
            let stem = cur
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !force && stem != "agy-computer-use" && stem != "agy_computer_use" {
                return false;
            }
            cur
        }
    };

    let dir = agy_app_data_dir();
    if fs::create_dir_all(&dir).is_err() {
        return false;
    }

    let cmd_path = dir.join("native-host.cmd");
    let manifest_path = dir.join(format!("{AGY_NATIVE_HOST_NAME}.json"));
    let expected_cmd = format!(
        "@echo off\r\n\"{}\" --native-host %*\r\n",
        exe_buf.display()
    );

    let needs_cmd_write = fs::read_to_string(&cmd_path)
        .map(|existing| existing != expected_cmd)
        .unwrap_or(true);
    if needs_cmd_write && fs::write(&cmd_path, expected_cmd.as_bytes()).is_err() {
        return false;
    }

    let manifest_obj = json!({
        "name": AGY_NATIVE_HOST_NAME,
        "description": "AGY Computer Use Chrome Extension Native Bridge",
        "path": cmd_path.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": [format!("{AGY_EXTENSION_ORIGIN}/")]
    });
    let Ok(pretty_manifest) = serde_json::to_string_pretty(&manifest_obj) else {
        return false;
    };
    let expected_manifest = format!("{pretty_manifest}\n");

    let needs_manifest_write = fs::read_to_string(&manifest_path)
        .map(|existing| existing != expected_manifest)
        .unwrap_or(true);
    if needs_manifest_write && fs::write(&manifest_path, expected_manifest.as_bytes()).is_err() {
        return false;
    }

    let manifest_str = manifest_path.to_string_lossy().to_string();
    for reg_key in [
        format!("HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\{AGY_NATIVE_HOST_NAME}"),
        format!("HKCU\\Software\\Microsoft\\Edge\\NativeMessagingHosts\\{AGY_NATIVE_HOST_NAME}"),
    ] {
        let mut cmd = Command::new("reg.exe");
        cmd.args([
            "add",
            &reg_key,
            "/ve",
            "/t",
            "REG_SZ",
            "/d",
            &manifest_str,
            "/f",
        ]);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let Ok(status) = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        else {
            return false;
        };
        if !status.success() {
            return false;
        }
    }

    NATIVE_HOST_REGISTERED_ONCE.store(true, Ordering::SeqCst);
    true
}

/// Entrypoint for `agy-computer-use.exe --native-host`:
/// Reads 1 Chrome Native Messaging request on stdin, ensures the local `ExtensionRelayHub` is running,
/// and replies `{ "ok": true, "wsUrl": ..., "token": ..., "hubPid": ... }` on stdout.
pub async fn run_native_host_stdio() -> AgyResult<()> {
    let msg_res = tokio::task::spawn_blocking(|| {
        let stdin = std::io::stdin();
        let mut locked = stdin.lock();
        read_native_message_from(&mut locked)
    })
    .await
    .map_err(|e| AgyError::new("NATIVE_HOST_ERROR", format!("Stdin reader join error: {e}")))?;

    let reply = match msg_res {
        Ok(Some(_msg)) => match ensure_extension_hub().await {
            Ok(hub) => json!({
                "ok": true,
                "wsUrl": hub.ext_ws_url,
                "token": hub.ext_token,
                "hubPid": hub.pid
            }),
            Err(err) => json!({
                "ok": false,
                "error": err.message
            }),
        },
        Ok(None) => return Ok(()),
        Err(err) => json!({
            "ok": false,
            "error": err.message
        }),
    };

    tokio::task::spawn_blocking(move || {
        let stdout = std::io::stdout();
        let mut locked = stdout.lock();
        let _ = write_native_message_to(&mut locked, &reply);
    })
    .await
    .map_err(|e| {
        AgyError::new(
            "NATIVE_HOST_ERROR",
            format!("Stdout writer join error: {e}"),
        )
    })?;

    Ok(())
}
