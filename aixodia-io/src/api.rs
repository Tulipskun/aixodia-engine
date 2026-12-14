//! The settings and log routes, after the chat removal.
//!
//! Chat history, providers and per-chat agent settings are gone. What remains
//! is the machine's local settings blob and the recent engine log tail, both of
//! which the operator surface still needs.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::Value;

use crate::gateway::{write_error, write_raw, Gateway};

pub const SETTINGS_STATE_KEY: &str = "engine/settings";

/// The settings blob on a machine that has never saved one. With no chat to
/// route, there are no provider or model fields left; the stored JSON is kept
/// opaque so an app that still sends extra fields does not lose them.
pub fn default_settings() -> String {
    r#"{}"#.to_string()
}

pub async fn api_get_settings(State(g): State<Arc<Gateway>>) -> Response {
    let stored = match g.stored_settings().await {
        Ok(stored) => stored,
        Err(err) => {
            return write_error(StatusCode::BAD_GATEWAY, "database_error", &err.to_string())
        }
    };
    let usable = stored
        .as_deref()
        .filter(|stored| !stored.is_empty())
        .filter(|stored| serde_json::from_str::<Value>(stored).is_ok());
    match usable {
        Some(stored) => write_raw(StatusCode::OK, stored.to_string()),
        None => write_raw(StatusCode::OK, default_settings()),
    }
}

pub async fn api_put_settings(State(g): State<Arc<Gateway>>, body: Bytes) -> Response {
    let raw = match std::str::from_utf8(&body) {
        Ok(raw) => raw.to_string(),
        Err(_) => {
            return write_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "request body is not valid UTF-8; send the message as UTF-8 text",
            )
        }
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(_)) => {}
        _ => {
            return write_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "settings must be a JSON object",
            )
        }
    }
    if g.stored_settings().await.is_err() {
        return write_error(
            StatusCode::BAD_GATEWAY,
            "database_error",
            "the engine state store is not open",
        );
    }
    let Some(store) = g.state_store() else {
        return write_error(
            StatusCode::BAD_GATEWAY,
            "database_error",
            "the engine state store is not open",
        );
    };
    if let Err(err) = store.put_state(SETTINGS_STATE_KEY, &raw).await {
        return write_error(StatusCode::BAD_GATEWAY, "database_error", &err.to_string());
    }
    write_raw(StatusCode::OK, raw)
}

#[derive(Debug, Default, Deserialize)]
pub struct LogsQuery {
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub level: Option<String>,
}

/// `GET /api/logs` returns recent engine log entries, newest first. Logs live
/// on the engine machine (local SQLite), not in D1.
pub async fn api_logs(State(g): State<Arc<Gateway>>, Query(query): Query<LogsQuery>) -> Response {
    let mut limit = 200;
    if let Some(value) = query.limit {
        if value > 0 && value <= 2000 {
            limit = value;
        }
    }
    let level = query.level.unwrap_or_default();
    let logs = g.read_logs(limit, &level);
    let count = logs.len();
    crate::gateway::write_json(
        StatusCode::OK,
        serde_json::json!({"logs": logs, "count": count}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_is_a_json_object() {
        assert!(
            serde_json::from_str::<Value>(&default_settings()).is_ok_and(|value| value.is_object())
        );
    }
}
