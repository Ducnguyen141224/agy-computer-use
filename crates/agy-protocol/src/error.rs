use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fmt;

pub type AgyResult<T = Value> = Result<T, AgyError>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgyError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl AgyError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(
        code: impl Into<String>,
        message: impl Into<String>,
        details: Value,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: Some(details),
        }
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new("INVALID_ARGUMENT", message)
    }

    pub fn user_stopped(message: impl Into<String>) -> Self {
        Self::new("USER_STOPPED", message)
    }

    pub fn delivery(&self) -> Option<&str> {
        self.details
            .as_ref()
            .and_then(|d| d.get("delivery"))
            .and_then(Value::as_str)
    }
}

impl fmt::Display for AgyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AgyError {}

pub fn ok_envelope(data: Value) -> Value {
    let mut map = Map::new();
    map.insert("ok".to_string(), Value::Bool(true));
    map.insert("data".to_string(), data);
    Value::Object(map)
}

pub fn err_envelope(error: &AgyError) -> Value {
    let mut err_map = Map::new();
    err_map.insert("code".to_string(), Value::String(error.code.clone()));
    err_map.insert("message".to_string(), Value::String(error.message.clone()));
    if let Some(details) = &error.details {
        err_map.insert("details".to_string(), details.clone());
    }
    let mut map = Map::new();
    map.insert("ok".to_string(), Value::Bool(false));
    map.insert("error".to_string(), Value::Object(err_map));
    Value::Object(map)
}

pub fn result_to_envelope(reply: &AgyResult<Value>) -> Value {
    match reply {
        Ok(data) => ok_envelope(data.clone()),
        Err(err) => err_envelope(err),
    }
}

pub fn envelope_to_result(envelope: Value) -> AgyResult<Value> {
    let ok = envelope.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if ok {
        Ok(envelope.get("data").cloned().unwrap_or(Value::Null))
    } else if let Some(err_val) = envelope.get("error") {
        let code = err_val
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("NATIVE_ERROR")
            .to_string();
        let message = err_val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown error.")
            .to_string();
        let details = err_val.get("details").cloned().filter(|v| !v.is_null());
        Err(AgyError {
            code,
            message,
            details,
        })
    } else {
        Err(AgyError::new(
            "NATIVE_ERROR",
            "Malformed envelope response.",
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum McpContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallToolResult {
    #[serde(rename = "isError")]
    pub is_error: bool,
    pub content: Vec<McpContentBlock>,
}

fn extract_images(value: &Value, images: &mut Vec<String>, allow_images: bool) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|entry| extract_images(entry, images, allow_images))
                .collect(),
        ),
        Value::Object(entries) => {
            let mut result = Map::with_capacity(entries.len());
            for (key, entry) in entries {
                if allow_images && key == "image" {
                    if let Value::String(img_b64) = entry {
                        let idx = images.len();
                        images.push(img_b64.clone());
                        result.insert("image_index".to_string(), json!(idx));
                        continue;
                    }
                }
                let child_allow = allow_images && key != "result" && key != "emitted";
                result.insert(key.clone(), extract_images(entry, images, child_allow));
            }
            Value::Object(result)
        }
        other => other.clone(),
    }
}

fn is_js_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

// Report the same recovery contract for direct errors and nested workflow
// failures. This is advice for the host, never permission to resume by itself.
fn control_recovery() -> Value {
    json!({
        "requires_new_user_instruction": true,
        "action": "Only after the user explicitly asks to continue in a new message, make this direct call once. Verify paused=false and inspect current state. Never replay an uncertain action.",
        "tool": "desktop_system",
        "arguments": {"operation":"control_resume"}
    })
}

/// Formats an `AgyResult<Value>` into an MCP `CallToolResult`, matching the strict protocol specification:
/// - Strips `image` strings (except inside `result` or `emitted`) and replaces them in-place with `image_index`,
///   appending each stripped base64 PNG as `{ type: "image", data, mimeType: "image/png" }`.
/// - Marks `isError: true` when `reply` is `Err`, or when `verification == "failed"`, or any `results[*].ok` is falsy,
///   or `not_started > 0`.
/// - Never emits `structuredContent`.
pub fn tool_result(reply: &AgyResult<Value>) -> CallToolResult {
    match reply {
        Err(error) => {
            let mut envelope = err_envelope(error);
            if error.code == "USER_STOPPED" {
                envelope["control_recovery"] = control_recovery();
            }
            let text =
                serde_json::to_string(&envelope).unwrap_or_else(|_| {
                    r#"{"ok":false,"error":{"code":"INTERNAL_ERROR","message":"Serialization failed."}}"#
                        .to_string()
                });
            CallToolResult {
                is_error: true,
                content: vec![McpContentBlock::Text { text }],
            }
        }
        Ok(raw_data) => {
            let mut images = Vec::new();
            let data = extract_images(raw_data, &mut images, true);

            let verification_failed =
                data.get("verification").and_then(Value::as_str) == Some("failed");
            let batch_entry_failed = data
                .get("results")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|entry| !is_js_truthy(entry.get("ok"))));
            let not_started_gt_zero = data
                .get("not_started")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                > 0.0;

            let is_error = verification_failed || batch_entry_failed || not_started_gt_zero;

            let mut text_obj = Map::new();
            text_obj.insert("ok".to_string(), Value::Bool(!is_error));
            if let Value::Object(data_map) = data {
                for (k, v) in data_map {
                    text_obj.insert(k, v);
                }
            }

            if is_error && raw_data["error"]["code"] == "USER_STOPPED" {
                text_obj.insert("control_recovery".to_owned(), control_recovery());
            }
            let text = serde_json::to_string(&Value::Object(text_obj))
                .unwrap_or_else(|_| format!(r#"{{"ok":{}}}"#, !is_error));

            let mut content = Vec::with_capacity(1 + images.len());
            content.push(McpContentBlock::Text { text });
            for image in images {
                content.push(McpContentBlock::Image {
                    data: image,
                    mime_type: "image/png".to_string(),
                });
            }

            CallToolResult { is_error, content }
        }
    }
}

pub fn tool_result_from_envelope(reply: &Value) -> CallToolResult {
    if !is_js_truthy(reply.get("ok")) {
        let err_val = reply.get("error").cloned().unwrap_or(Value::Null);
        let mut outer = Map::new();
        outer.insert("ok".to_string(), Value::Bool(false));
        outer.insert("error".to_string(), err_val);
        let text = serde_json::to_string(&Value::Object(outer))
            .unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
        return CallToolResult {
            is_error: true,
            content: vec![McpContentBlock::Text { text }],
        };
    }
    let data = reply.get("data").cloned().unwrap_or(Value::Null);
    tool_result(&Ok(data))
}
