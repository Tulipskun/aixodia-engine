//! Device / MCP gateway.
//!
//! The device registry lives in the engine's own state: `mcp/devices` is a
//! comma-separated
//! set of device names, and `mcp/upstream` is the MCP gateway that serves them.
//! An empty registry is a real answer — a machine with no phones attached —
//! and is reported as an empty list, never as an error.
//!
//! These routes sit behind the owner guard like every other `/api/*` route, so
//! only the person who owns this engine can drive a device.

use std::sync::Arc;
use std::time::Duration;

use aixodia_local::Store;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

const PROTOCOL_VERSION: &str = "2025-11-25";
const DEFAULT_UPSTREAM: &str = "https://mcp.aixodia.dpdns.org";

/// Tools the device exposes. Anything else is rejected so an arbitrary name is
/// never forwarded to the MCP server.
const DEVICE_TOOLS: &[&str] = &[
    "tap",
    "long_press",
    "swipe",
    "gesture",
    "multi_touch",
    "key_event",
    "input_text",
    "click_sequence",
    "screen_size",
    "ui_hierarchy",
    "screenshot",
    "act_and_observe",
];

/// Tools sent straight through as the MCP call; the rest are wrapped in the
/// `act_and_observe` action envelope (matching the old Worker).
const PASSTHROUGH_TOOLS: &[&str] = &[
    "screenshot",
    "screen_size",
    "ui_hierarchy",
    "act_and_observe",
];

pub struct Devices {
    store: Store,
    http: reqwest::Client,
    upstream: String,
}

struct McpError {
    code: &'static str,
    message: String,
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn device_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": message.into(), "code": code })),
    )
        .into_response()
}

fn valid_device_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !name.starts_with('-')
}

impl Devices {
    pub async fn new(store: Store) -> anyhow::Result<Arc<Self>> {
        let http = aixodia_net::client_builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(25))
            .build()?;
        let upstream = store
            .get("mcp/upstream")?
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_UPSTREAM.to_string())
            .trim()
            .trim_end_matches('/')
            .to_string();
        let parsed = url::Url::parse(&upstream)
            .map_err(|_| anyhow::anyhow!("the mcp/upstream setting is not a valid URL"))?;
        if parsed.scheme() != "https" || parsed.host_str().is_none() {
            anyhow::bail!("the mcp/upstream setting must be an https:// URL");
        }
        Ok(Arc::new(Self {
            store,
            http,
            upstream,
        }))
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/api/devices", get(list_devices))
            .route("/api/devices/:id/tools", get(device_tools))
            .route("/api/devices/:id/action", post(device_action))
            .with_state(self.clone())
    }

    /// The device names recorded in this engine's state, in order, without
    /// duplicates. Blank entries and unusable names are dropped rather than
    /// forwarded: a name is a path segment on the MCP upstream.
    async fn registered(&self) -> Result<Vec<String>, String> {
        let raw = self
            .store
            .get("mcp/devices")
            .map_err(|err| err.to_string())?
            .unwrap_or_default();
        let mut names = Vec::new();
        for name in raw.split(',') {
            let name = name.trim();
            if valid_device_name(name) && !names.iter().any(|held| held == name) {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    /// One JSON-RPC call to the device's MCP endpoint, with a per-request
    /// timeout and a single retry on transport errors / 5xx / 429.
    async fn mcp(
        &self,
        device: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        if !valid_device_name(device) {
            return Err(McpError {
                code: "INVALID_DEVICE",
                message: "Invalid device name".into(),
            });
        }
        let url = format!("{}/{}", self.upstream, device);
        let mut last = "upstream request failed".to_string();
        for attempt in 0..2u32 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let request = self
                .http
                .post(&url)
                .header("content-type", "application/json")
                .header("MCP-Protocol-Version", PROTOCOL_VERSION)
                .json(&payload)
                .timeout(timeout);
            match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    // A 200 with a non-JSON body is a broken upstream, not an
                    // empty success: report it instead of masking it as Null.
                    let value: Value = match response.json().await {
                        Ok(value) => value,
                        Err(err) if status.is_success() => {
                            return Err(McpError {
                                code: "BAD_UPSTREAM",
                                message: format!(
                                    "device answered HTTP {} with a non-JSON body: {err}",
                                    status.as_u16()
                                ),
                            });
                        }
                        Err(_) => Value::Null,
                    };
                    if !status.is_success() {
                        let message = value
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("Device returned HTTP {}", status.as_u16()));
                        let retryable = status.is_server_error() || status.as_u16() == 429;
                        if retryable && attempt == 0 {
                            last = message;
                            continue;
                        }
                        return Err(McpError {
                            code: "DEVICE_ERROR",
                            message,
                        });
                    }
                    if let Some(error) = value.get("error") {
                        let message = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("MCP request failed")
                            .to_string();
                        return Err(McpError {
                            code: "DEVICE_ERROR",
                            message,
                        });
                    }
                    return Ok(value.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(err) => last = err.to_string(),
            }
        }
        Err(McpError {
            code: "DEVICE_UNAVAILABLE",
            message: format!("MCP gateway unreachable: {last}"),
        })
    }

    async fn probe(&self, name: &str) -> Value {
        let payload = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "aixodia-engine", "version": "1.0" },
            },
        });
        let checked_at = now_iso();
        let started = std::time::Instant::now();
        match self.mcp(name, payload, Duration::from_secs(4)).await {
            Ok(result) => {
                let online =
                    result.pointer("/serverInfo/name").and_then(Value::as_str) == Some("Droid-MCP");
                json!({
                    "online": online,
                    "checkedAt": checked_at,
                    "reason": if online { Value::Null } else { json!("Unexpected MCP endpoint") },
                    "version": result.pointer("/serverInfo/version").cloned().unwrap_or(Value::Null),
                    "latencyMs": started.elapsed().as_millis(),
                })
            }
            Err(err) => json!({
                "online": false,
                "checkedAt": checked_at,
                "reason": err.message,
                "version": Value::Null,
                "latencyMs": started.elapsed().as_millis(),
            }),
        }
    }
}

async fn list_devices(State(devices): State<Arc<Devices>>) -> Response {
    let names = match devices.registered().await {
        Ok(names) => names,
        Err(err) => {
            tracing::error!("device registry read failed: {err}");
            return device_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "DEVICE_REGISTRY_UNAVAILABLE",
                "the local device registry could not be read",
            );
        }
    };
    if names.is_empty() {
        return (
            StatusCode::OK,
            Json(json!({
                "devices": [],
                "items": [],
                "checkedAt": now_iso(),
                "ephemeral": true,
                "source": "local:mcp/devices",
                "note": "No devices are registered; set the mcp/devices setting to add some.",
            })),
        )
            .into_response();
    }
    // Bounded fan-out: the registry is a free-form list, and probing every
    // entry at once is a self-inflicted thundering herd.
    use futures_util::StreamExt as _;
    let mut statuses: Vec<(String, Value)> = futures_util::stream::iter(names.iter().cloned())
        .map(|name| {
            let devices = devices.clone();
            async move {
                let status = devices.probe(&name).await;
                (name, status)
            }
        })
        .buffer_unordered(8)
        .collect()
        .await;
    statuses.sort_by(|a, b| a.0.cmp(&b.0));
    let items: Vec<Value> = statuses
        .into_iter()
        .map(|(name, status)| {
            json!({
                "id": name,
                "name": name,
                "host": format!("{}/{}", devices.upstream, name),
                "status": status,
            })
        })
        .collect();
    (
        StatusCode::OK,
        Json(json!({
            "devices": items,
            "items": items,
            "checkedAt": now_iso(),
            "ephemeral": true,
            "source": "local:mcp/devices",
        })),
    )
        .into_response()
}

async fn device_tools(State(devices): State<Arc<Devices>>, Path(id): Path<String>) -> Response {
    if !valid_device_name(&id) {
        return device_error(
            StatusCode::BAD_REQUEST,
            "INVALID_DEVICE",
            "Invalid device name",
        );
    }
    let payload = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} });
    match devices.mcp(&id, payload, Duration::from_secs(5)).await {
        Ok(result) => {
            let tools = result.get("tools").cloned().unwrap_or_else(|| json!([]));
            (StatusCode::OK, Json(json!({ "tools": tools }))).into_response()
        }
        Err(err) => device_error(StatusCode::BAD_GATEWAY, err.code, err.message),
    }
}

async fn device_action(
    State(devices): State<Arc<Devices>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if !valid_device_name(&id) {
        return device_error(
            StatusCode::BAD_REQUEST,
            "INVALID_DEVICE",
            "Invalid device name",
        );
    }
    let action = match Action::parse(&body) {
        Ok(action) => action,
        Err(refusal) => return refusal.response(),
    };
    let payload = json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": { "name": action.mcp_tool, "arguments": action.arguments },
    });
    match devices.mcp(&id, payload, Duration::from_secs(20)).await {
        Ok(result) => action_report(&result, &id, &action.tool),
        Err(err) => device_error(StatusCode::BAD_GATEWAY, err.code, err.message),
    }
}

/// One action, already checked against the tools this engine allows and
/// translated into the call the phone's MCP server will receive.
struct Action {
    /// The tool the phone named, echoed back in the reply.
    tool: String,
    mcp_tool: String,
    arguments: Value,
}

/// A request that never reached the device: what to tell the phone, and why.
///
/// Kept as the code-and-message pair rather than a finished `Response`: every
/// refusal is a `400`, and the response is built once, where it is returned.
struct Refusal {
    code: &'static str,
    message: &'static str,
}

impl Refusal {
    fn response(self) -> Response {
        device_error(StatusCode::BAD_REQUEST, self.code, self.message)
    }
}

/// A refusal with a fixed code and message.
fn refusal(code: &'static str, message: &'static str) -> Refusal {
    Refusal { code, message }
}

impl Action {
    /// Everything that can be refused without talking to the device: the
    /// shape of the body, the tool name, and the arguments.
    fn parse(body: &[u8]) -> Result<Self, Refusal> {
        let parsed: Value = serde_json::from_slice(body)
            .map_err(|_| refusal("INVALID_REQUEST", "Body must be JSON with a `tool` string"))?;
        let tool = match parsed.get("tool").and_then(Value::as_str) {
            Some(tool) if !tool.is_empty() => tool.to_string(),
            _ => return Err(refusal("INVALID_REQUEST", "`tool` is required")),
        };
        if !DEVICE_TOOLS.contains(&tool.as_str()) {
            return Err(refusal("INVALID_TOOL", "Tool is not allowed"));
        }
        let arguments = parsed
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let arguments = match arguments {
            Value::Object(map) => map,
            Value::Null => serde_json::Map::new(),
            _ => return Err(refusal("INVALID_ARGUMENTS", "Arguments must be an object")),
        };
        let (mcp_tool, arguments) = translate(&tool, arguments);
        Ok(Self {
            tool,
            mcp_tool,
            arguments,
        })
    }
}

/// The phone's MCP surface has two shapes: tools that are passed straight
/// through, and everything else, which is one `act_and_observe` call with the
/// tool's name and its own arguments folded into the action.
fn translate(tool: &str, arguments: serde_json::Map<String, Value>) -> (String, Value) {
    if PASSTHROUGH_TOOLS.contains(&tool) {
        return (tool.to_string(), Value::Object(arguments));
    }
    let mut action = arguments;
    // Inserted last so a caller-supplied "name" argument cannot overwrite
    // the wrapped tool name the allowlist just approved.
    action.insert("name".into(), json!(tool));
    (
        "act_and_observe".to_string(),
        json!({ "action": Value::Object(action), "settle_ms": 500, "include_image": true }),
    )
}

/// What the device answered: the text it produced, and the screen it saw.
fn action_report(result: &Value, id: &str, tool: &str) -> Response {
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let image = content.iter().find(|item| {
        item.get("type").and_then(Value::as_str) == Some("image")
            && item.get("data").and_then(Value::as_str).is_some()
    });
    let screenshot = image.map(|item| {
        json!({
            "mimeType": item.get("mimeType").and_then(Value::as_str).unwrap_or("image/png"),
            "data": item.get("data").and_then(Value::as_str).unwrap_or(""),
        })
    });
    let text = content
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = if is_error {
        StatusCode::BAD_GATEWAY
    } else {
        StatusCode::OK
    };
    (
        status,
        Json(json!({
            "ok": !is_error,
            "device": id,
            "tool": tool,
            "text": text,
            "screenshot": screenshot,
            "at": now_iso(),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registry_entry_is_a_usable_name_or_it_is_not_forwarded() {
        assert!(valid_device_name("phone"));
        assert!(valid_device_name("pixel_7"));
        assert!(!valid_device_name(""));
        assert!(!valid_device_name("../etc"));
        assert!(!valid_device_name("a/b"));
        assert!(!valid_device_name(&"a".repeat(64)));
    }

    #[test]
    fn the_registry_is_read_as_a_comma_separated_set() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("state.db")).unwrap();
        store
            .put("mcp/devices", " phone , pixel_7 ,, phone , bad/name ")
            .unwrap();
        let devices = Devices {
            store,
            http: reqwest::Client::new(),
            upstream: DEFAULT_UPSTREAM.to_string(),
        };
        let names = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(devices.registered())
            .expect("the local registry reads");
        assert_eq!(names, vec!["phone", "pixel_7"]);
    }
}
