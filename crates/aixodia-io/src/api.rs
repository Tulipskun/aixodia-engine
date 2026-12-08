//! `GET /api/logs` — the recent engine log tail the app's diagnostics read.
//!
//! Everything else this module used to carry (providers, keys, models, the
//! engine settings blob, per-session agent settings) left with the chat
//! feature; the log tail is machine-shaped and stays.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use crate::gateway::{write_json, Gateway};

#[derive(Debug, Default, Deserialize)]
pub struct LogsQuery {
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub level: Option<String>,
}

/// `GET /api/logs` returns recent engine log entries (newest first). Logs
/// live on the engine machine (local SQLite), not in D1.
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
    write_json(StatusCode::OK, json!({"logs": logs, "count": count}))
}
