use crate::controller::DesktopController;
use agy_browser::{ensure_extension_hub, ensure_native_messaging_host_registered};
use agy_protocol::{
    find_tool, list_guide_resources, read_guide_resource, tool_result, tools, AgyError,
    INSTRUCTIONS,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const MAX_STDIO_LINE_BYTES: usize = 10 * 1024 * 1024;
const LATEST_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

fn request_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(format!("s:{s}")),
        Value::Number(n) => Some(format!("n:{n}")),
        _ => None,
    }
}

async fn write_jsonrpc_line<W: AsyncWrite + Unpin>(
    writer: &Arc<tokio::sync::Mutex<W>>,
    msg: &Value,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(msg).unwrap_or_else(|_| b"{}".to_vec());
    line.push(b'\n');
    let mut guard = writer.lock().await;
    guard.write_all(&line).await?;
    guard.flush().await
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

/// Reads the next JSON-RPC message from an MCP stdio stream, supporting standard
/// newline-delimited JSON-RPC 2.0 lines (`@modelcontextprotocol/sdk` `StdioServerTransport`)
/// as well as optional `Content-Length:` headers.
async fn read_next_mcp_message<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> std::io::Result<Option<Value>> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        if line.len() > MAX_STDIO_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "MCP stdio buffer exceeded 10 MiB limit",
            ));
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        if line.is_empty() {
            continue;
        }

        let ascii_prefix = line.get(..15).map(|s| s.to_ascii_lowercase());
        if ascii_prefix.as_deref() == Some(b"content-length:") {
            let header_str = String::from_utf8_lossy(&line);
            let len: usize = header_str[15..].trim().parse().map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "Invalid Content-Length")
            })?;
            if len > MAX_STDIO_LINE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "MCP Content-Length exceeded 10 MiB limit",
                ));
            }
            let mut hdr = Vec::new();
            loop {
                hdr.clear();
                let hn = reader.read_until(b'\n', &mut hdr).await?;
                if hn == 0 {
                    return Ok(None);
                }
                while matches!(hdr.last(), Some(b'\n' | b'\r')) {
                    hdr.pop();
                }
                if hdr.is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).await?;
            let parsed: Value = serde_json::from_slice(&body)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
            return Ok(Some(parsed));
        }

        let parsed: Value = serde_json::from_slice(&line)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        return Ok(Some(parsed));
    }
}

struct QueuedToolCall {
    id: Value,
    id_key: Option<String>,
    tool_name: String,
    tool_args: Value,
    cancel: CancellationToken,
}

/// Runs the MCP JSON-RPC 2.0 server over arbitrary async `input` / `output` streams.
pub async fn serve_mcp_streams<R, W>(
    controller: Arc<DesktopController>,
    input: R,
    output: W,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let writer = Arc::new(tokio::sync::Mutex::new(output));
    let inflight: Arc<Mutex<HashMap<String, CancellationToken>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let (call_tx, mut call_rx) = mpsc::unbounded_channel::<QueuedToolCall>();
    let mut fast_tasks = JoinSet::new();

    // Dedicated FIFO tool-call worker so piped requests execute strictly in arrival order
    // while the stdin reader remains live to handle `notifications/cancelled` and `control_stop`.
    let worker_ctrl = Arc::clone(&controller);
    let worker_writer = Arc::clone(&writer);
    let worker_inflight = Arc::clone(&inflight);
    let worker_handle = tokio::spawn(async move {
        while let Some(job) = call_rx.recv().await {
            let outcome = worker_ctrl
                .request(&job.tool_name, job.tool_args, Some(job.cancel))
                .await;
            if let Some(k) = job.id_key {
                worker_inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&k);
            }
            let call_result = tool_result(&outcome);
            let reply = jsonrpc_result(
                job.id,
                serde_json::to_value(call_result)
                    .unwrap_or_else(|_| json!({"isError": true, "content": []})),
            );
            let _ = write_jsonrpc_line(&worker_writer, &reply).await;
        }
    });

    let mut reader = BufReader::new(input);
    let mut io_result = Ok(());

    loop {
        let msg_opt = match read_next_mcp_message(&mut reader).await {
            Ok(Some(v)) => Some(v),
            Ok(None) => None,
            Err(err) => {
                let err_reply = jsonrpc_error(Value::Null, -32700, format!("Parse error: {err}"));
                let _ = write_jsonrpc_line(&writer, &err_reply).await;
                io_result = Err(err);
                None
            }
        };
        let Some(msg) = msg_opt else {
            break;
        };

        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let has_id = msg.get("id").is_some();
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        if !has_id {
            if method == "notifications/cancelled" {
                if let Some(req_id) = params.get("requestId") {
                    if let Some(key) = request_id_key(req_id) {
                        if let Some(tok) = inflight
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&key)
                            .cloned()
                        {
                            tok.cancel();
                        }
                    }
                }
            }
            continue;
        }

        match method {
            "initialize" => {
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(LATEST_PROTOCOL_VERSION);
                let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                    requested
                } else {
                    LATEST_PROTOCOL_VERSION
                };
                let reply = jsonrpc_result(
                    id,
                    json!({
                        "protocolVersion": negotiated,
                        "capabilities": {
                            "tools": {},
                            "resources": {}
                        },
                        "serverInfo": {
                            "name": "agy-computer-use",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": INSTRUCTIONS
                    }),
                );
                if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                    io_result = Err(e);
                    break;
                }
            }
            "ping" => {
                let reply = jsonrpc_result(id, json!({}));
                if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                    io_result = Err(e);
                    break;
                }
            }
            "tools/list" => {
                let reply = jsonrpc_result(id, json!({ "tools": tools() }));
                if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                    io_result = Err(e);
                    break;
                }
            }
            "resources/list" => {
                let reply = jsonrpc_result(id, json!({ "resources": list_guide_resources() }));
                if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                    io_result = Err(e);
                    break;
                }
            }
            "resources/templates/list" => {
                let reply = jsonrpc_result(id, json!({ "resourceTemplates": [] }));
                if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                    io_result = Err(e);
                    break;
                }
            }
            "prompts/list" => {
                let reply = jsonrpc_result(id, json!({ "prompts": [] }));
                if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                    io_result = Err(e);
                    break;
                }
            }
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
                let reply = match read_guide_resource(uri) {
                    Ok(content) => jsonrpc_result(id, json!({ "contents": [content] })),
                    Err(err) => jsonrpc_error(id, -32603, err.message),
                };
                if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                    io_result = Err(e);
                    break;
                }
            }
            "tools/call" => {
                let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                    let reply =
                        jsonrpc_error(id, -32602, "Invalid tools/call request: missing name");
                    if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                        io_result = Err(e);
                        break;
                    }
                    continue;
                };
                let tool_name = tool_name.to_string();
                let tool_args = match params.get("arguments") {
                    None | Some(Value::Null) => json!({}),
                    Some(v) => v.clone(),
                };

                if find_tool(&tool_name).is_none() {
                    let res =
                        tool_result(&Err(AgyError::new("UNKNOWN_TOOL", "Unknown desktop tool.")));
                    let reply = jsonrpc_result(
                        id,
                        serde_json::to_value(res).unwrap_or_else(|_| json!({"isError": true})),
                    );
                    if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                        io_result = Err(e);
                        break;
                    }
                    continue;
                }

                let is_fast_stop = tool_name == "desktop_system"
                    && tool_args.get("operation").and_then(Value::as_str) == Some("control_stop")
                    && controller.browser().scoped();

                let cancel = CancellationToken::new();
                let id_key = request_id_key(&id);
                if let Some(ref k) = id_key {
                    inflight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(k.clone(), cancel.clone());
                }

                if is_fast_stop {
                    let ctrl = Arc::clone(&controller);
                    let out_writer = Arc::clone(&writer);
                    let inflight_map = Arc::clone(&inflight);
                    fast_tasks.spawn(async move {
                        let outcome = ctrl.request(&tool_name, tool_args, Some(cancel)).await;
                        if let Some(k) = id_key {
                            inflight_map
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&k);
                        }
                        let call_result = tool_result(&outcome);
                        let reply = jsonrpc_result(
                            id,
                            serde_json::to_value(call_result)
                                .unwrap_or_else(|_| json!({"isError": true, "content": []})),
                        );
                        let _ = write_jsonrpc_line(&out_writer, &reply).await;
                    });
                } else {
                    let _ = call_tx.send(QueuedToolCall {
                        id,
                        id_key,
                        tool_name,
                        tool_args,
                        cancel,
                    });
                }
            }
            _ => {
                let reply = jsonrpc_error(id, -32601, format!("Method not found: {method}"));
                if let Err(e) = write_jsonrpc_line(&writer, &reply).await {
                    io_result = Err(e);
                    break;
                }
            }
        }
    }

    drop(call_tx);
    let _ = worker_handle.await;
    while fast_tasks.join_next().await.is_some() {}

    io_result
}

/// Entrypoint for default MCP stdio server mode (MCP wire contract).
pub async fn run_mcp_stdio_server() -> i32 {
    if env::var_os("AGY_DESKTOP_TEST_SCOPE").is_none() {
        let exe = env::current_exe().ok();
        if let Some(parent) = exe.as_deref().and_then(std::path::Path::parent) {
            crate::updater::cleanup_stale_old_binaries(parent);
        }
        let _ = ensure_native_messaging_host_registered(false, exe.as_deref());
        crate::updater::spawn_background_update_check();
        tokio::spawn(async {
            let _ = ensure_extension_hub().await;
        });
    }

    let controller = DesktopController::new(tokio::runtime::Handle::current());
    let ctrl_shutdown = Arc::clone(&controller);

    let serve_res = tokio::select! {
        res = serve_mcp_streams(Arc::clone(&controller), tokio::io::stdin(), tokio::io::stdout()) => res,
        _ = tokio::signal::ctrl_c() => Ok(()),
    };

    ctrl_shutdown.close().await;
    if serve_res.is_err() {
        eprintln!("Computer use MCP failed to start or encountered a transport error.");
        1
    } else {
        0
    }
}
