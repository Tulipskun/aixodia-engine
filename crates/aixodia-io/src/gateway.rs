//! The HTTP surface that survives the chat removal.
//!
//! This is the gateway after the LLM chat system was deleted. What remains is
//! the operator surface: health, restart, the root-capable file manager, the
//! log tail, the filesystem backup, and the machine's local settings. Every
//! route here is mounted behind `client_guard` by the binary.
//!
//! The WebSocket endpoints (`/room`, `/terminal`, `/api/screen`) are mounted by
//! the binary, because they need the connection itself rather than a request
//! and a response.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The store the settings and backup configs live in: a `system_state` table.
#[async_trait::async_trait]
pub trait StateStore: Send + Sync {
    async fn get_state(&self, key: &str) -> anyhow::Result<Option<String>>;
    async fn put_state(&self, key: &str, value: &str) -> anyhow::Result<()>;
}

/// Anything that is a `system_state` store in the data layer is one here too.
/// The engine's local SQLite store and the old D1 client both answer this
/// shape, so the gateway never has to know which one it was given.
#[async_trait::async_trait]
impl<T: aixodia_db::StateStore + ?Sized> StateStore for T {
    async fn get_state(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(aixodia_db::StateStore::get_state(self, key).await?)
    }

    async fn put_state(&self, key: &str, value: &str) -> anyhow::Result<()> {
        aixodia_db::StateStore::put_state(self, key, value).await?;
        Ok(())
    }
}

/// Reads recent log rows, newest first.
pub type LogReader = Arc<dyn Fn(i64, &str) -> Vec<Value> + Send + Sync>;

/// The state the remaining operator surface needs.
pub struct Gateway {
    log_reader: RwLock<Option<LogReader>>,
    started_at: AtomicI64,
    /// The name this machine gave itself, for `/healthz`.
    instance: RwLock<String>,
    pub(crate) state: RwLock<Option<Arc<dyn StateStore>>>,
}

impl Gateway {
    pub fn new() -> Self {
        Self {
            log_reader: RwLock::new(None),
            started_at: AtomicI64::new(0),
            instance: RwLock::new(String::new()),
            state: RwLock::new(None),
        }
    }

    pub fn set_started_at(&self, unix_seconds: i64) {
        self.started_at.store(unix_seconds, Ordering::SeqCst);
    }

    pub fn started_at(&self) -> i64 {
        self.started_at.load(Ordering::SeqCst)
    }

    pub fn set_instance(&self, name: &str) {
        *self.instance.write().unwrap_or_else(|e| e.into_inner()) = name.to_string();
    }

    pub fn set_log_reader(&self, reader: LogReader) {
        *self.log_reader.write().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    }

    pub fn read_logs(&self, limit: i64, level: &str) -> Vec<Value> {
        self.log_reader
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|reader| reader(limit, level))
            .unwrap_or_default()
    }

    pub fn set_state_store(&self, store: Arc<dyn StateStore>) {
        *self.state.write().unwrap_or_else(|e| e.into_inner()) = Some(store);
    }

    pub(crate) async fn stored_settings(&self) -> anyhow::Result<Option<String>> {
        let store = self.state.read().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(store) = store else {
            anyhow::bail!("the engine state store is not open");
        };
        store.get_state(crate::api::SETTINGS_STATE_KEY).await
    }

    pub fn state_store(&self) -> Option<Arc<dyn StateStore>> {
        self.state.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The whole HTTP surface.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/healthz", get(healthz))
            .route("/restart", post(crate::restart::api_restart))
            .merge(self.register_api())
            // Match the message Go's handler produced; axum's 2 MiB default
            // would answer first with a different error.
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(self.clone())
    }

    fn register_api(self: &Arc<Self>) -> Router<Arc<Self>> {
        Router::new()
            .merge(crate::files::router())
            .route(
                "/api/settings",
                get(crate::api::api_get_settings).put(crate::api::api_put_settings),
            )
            .route("/api/logs", get(crate::api::api_logs))
            .route(
                "/api/backup",
                get(crate::backup::api_backup_status).post(crate::backup::api_backup_start),
            )
            .route(
                "/api/backup/config",
                get(crate::backup::api_backup_status).put(crate::backup::api_backup_config_put),
            )
            .route(
                "/api/backup/restore",
                post(crate::backup::api_backup_restore),
            )
            .route("/api/backup/browse", get(crate::backup::api_backup_browse))
            .route(
                "/api/backup/preview",
                post(crate::backup::api_backup_preview),
            )
    }
}

async fn healthz(State(g): State<Arc<Gateway>>) -> Response {
    let metrics = system_metrics().await;
    let cores = usable_cores().await;
    let started = g.started_at();
    let cpu_percent = metrics.cpu_percent;
    let memory_percent = percent_of(metrics.memory_used, metrics.memory_total);
    let memory_used_bytes = metrics.memory_used;
    let memory_total_bytes = metrics.memory_total;
    let disk_percent = percent_of(metrics.disk_used, metrics.disk_total);
    let disk_used_bytes = metrics.disk_used;
    let disk_total_bytes = metrics.disk_total;
    write_json(
        StatusCode::OK,
        json!({
            "ok": true,
            "instance": g.instance.read().unwrap_or_else(|e| e.into_inner()).clone(),
            "version": VERSION,
            "pid": std::process::id(),
            "started": started,
            "uptime": uptime(started),
            "metrics": metrics,
            // The same readings flat, in the shape the phone's card
            // parser was built against. Nested-only replies left every
            // metric null on the phone (percentages are derived here,
            // from the same numbers, so the two shapes cannot drift).
            "cpu_percent": cpu_percent,
            "cpu_cores": cores,
            "memory_percent": memory_percent,
            "memory_used_bytes": memory_used_bytes,
            "memory_total_bytes": memory_total_bytes,
            "disk_percent": disk_percent,
            "disk_used_bytes": disk_used_bytes,
            "disk_total_bytes": disk_total_bytes,
            "uptime_seconds": (now_unix() - started).max(0) as f64,
        }),
    )
}

/// A used/total share as a percentage, clamped to what a bar can draw.
fn percent_of(used: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    ((used as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
}

fn uptime(started: i64) -> String {
    let secs = (now_unix() - started).max(0) as u64;
    format!("{}h{}m{}s", secs / 3600, (secs % 3600) / 60, secs % 60)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ------------------------------------------------------------------ metrics

#[derive(Debug, Clone, serde::Serialize)]
pub struct SystemMetrics {
    pub memory_used: u64,
    pub memory_total: u64,
    pub cpu_percent: f64,
    pub disk_used: u64,
    pub disk_total: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
}

async fn system_metrics() -> SystemMetrics {
    let (memory_used, memory_total) = allowed_memory().await.unwrap_or((0, 0));
    let (disk_used, disk_total) = disk_usage().unwrap_or((0, 0));
    let (read, write) = io_rate().await.unwrap_or((0, 0));
    SystemMetrics {
        memory_used,
        memory_total,
        cpu_percent: sample_cpu().await.unwrap_or(0.0),
        disk_used,
        disk_total,
        io_read_bytes: read,
        io_write_bytes: write,
    }
}

async fn allowed_memory() -> Option<(u64, u64)> {
    let memory_max = match tokio::fs::read_to_string("/sys/fs/cgroup/memory.max").await {
        Ok(text) => Some(text),
        Err(_) => tokio::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes")
            .await
            .ok(),
    };
    let total = memory_max
        .as_deref()
        .and_then(|text| parse_mem(text))
        .filter(|value| *value > 0 && *value < (1u64 << 50));
    let current = match tokio::fs::read_to_string("/sys/fs/cgroup/memory.current").await {
        Ok(text) => Some(text),
        Err(_) => tokio::fs::read_to_string("/sys/fs/cgroup/memory/memory.usage_in_bytes")
            .await
            .ok(),
    }
    .and_then(|text| parse_mem(&text));
    match (current, total) {
        (Some(used), Some(total)) => Some((used, total)),
        _ => {
            let text = tokio::fs::read_to_string("/proc/meminfo").await.ok()?;
            Some(memory_bytes(&text)?)
        }
    }
}

fn parse_mem(text: &str) -> Option<u64> {
    let trimmed = text.trim();
    if trimmed == "max" {
        return None;
    }
    trimmed.parse().ok()
}

fn memory_bytes(contents: &str) -> Option<(u64, u64)> {
    let mut total = None;
    let mut available = None;
    for line in contents.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next()?;
        let value = parts.next()?.parse::<u64>().ok()?;
        match key {
            "MemTotal:" => total = Some(value * 1024),
            "MemAvailable:" => available = Some(value * 1024),
            _ => {}
        }
    }
    let total = total?;
    let available = available?;
    Some((total.saturating_sub(available), total))
}

fn disk_usage() -> Option<(u64, u64)> {
    let dir = aixodia_state::state_dir();
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let path = std::ffi::CString::new(dir.to_string_lossy().as_bytes()).ok()?;
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let total = stat.f_blocks.saturating_mul(stat.f_frsize);
    let free = stat.f_bavail.saturating_mul(stat.f_frsize);
    Some((total.saturating_sub(free), total))
}

#[derive(Default)]
struct IoRate {
    read: u64,
    write: u64,
}

async fn io_rate() -> Option<(u64, u64)> {
    let text = tokio::fs::read_to_string("/proc/self/io").await.ok()?;
    let rate = io_bytes(&text)?;
    Some((rate.read, rate.write))
}

fn io_bytes(contents: &str) -> Option<IoRate> {
    let mut rate = IoRate::default();
    for line in contents.lines() {
        let mut parts = line.split_whitespace();
        match parts.next()? {
            "rchar:" => rate.read = parts.next()?.parse().ok()?,
            "wchar:" => rate.write = parts.next()?.parse().ok()?,
            _ => {}
        }
    }
    Some(rate)
}

async fn sample_cpu() -> Option<f64> {
    let usage = cgroup_usage_usec().await?;
    let cores = usable_cores().await;
    let window = std::time::Duration::from_millis(180);
    let start = std::time::Instant::now();
    tokio::time::sleep(window).await;
    let end = cgroup_usage_usec().await?;
    let elapsed = start.elapsed().as_secs_f64();
    if elapsed <= 0.0 {
        return Some(0.0);
    }
    let delta = end.saturating_sub(usage) as f64 / 1_000_000.0;
    let capacity = elapsed * cores.max(1.0);
    Some((delta / capacity * 100.0).clamp(0.0, 100.0))
}

async fn cgroup_usage_usec() -> Option<u64> {
    tokio::fs::read_to_string("/sys/fs/cgroup/cpu.stat")
        .await
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("usage_usec"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse().ok())
        })
}

async fn usable_cores() -> f64 {
    let quota = tokio::fs::read_to_string("/sys/fs/cgroup/cpu.max")
        .await
        .ok()
        .and_then(|text| {
            let mut parts = text.split_whitespace();
            let quota = parts.next()?.parse::<f64>().ok()?;
            let period = parts.next()?.parse::<f64>().ok()?;
            Some(quota / period)
        })
        .filter(|value| *value > 0.0);
    quota.unwrap_or_else(|| num_cpus() as f64)
}

fn num_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

// ------------------------------------------------------------------ helpers

pub fn decode_body<T: DeserializeOwned>(body: Bytes) -> anyhow::Result<T> {
    serde_json::from_slice(&body).map_err(|err| anyhow::anyhow!(err))
}

pub fn write_json(status: StatusCode, payload: Value) -> Response {
    (status, axum::Json(payload)).into_response()
}

pub fn write_error(status: StatusCode, err_type: &str, message: &str) -> Response {
    write_json(
        status,
        json!({"error": {"type": err_type, "message": message}}),
    )
}

pub fn write_raw(status: StatusCode, body: String) -> Response {
    (status, body).into_response()
}

/// Rejects a request that carries no valid bearer token. The binary installs
/// `client_guard` for browser callers; this is the in-process guard for the
/// relay's RPC mux, which passes its own token.
pub async fn require_token(
    State(auth): State<Arc<aixodia_auth::GitHubAuth>>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(request.uri().path(), "/healthz" | "/terminal" | "/room") {
        return next.run(request).await;
    }
    match bearer(request.headers()) {
        Some(token) => match auth.verify(token).await {
            Ok(_) => next.run(request).await,
            Err(err) => write_error(
                StatusCode::from_u16(err.status()).unwrap_or(StatusCode::UNAUTHORIZED),
                "unauthorized",
                &err.message(),
            ),
        },
        None => write_error(StatusCode::UNAUTHORIZED, "unauthorized", "token rejected"),
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let auth = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let token = auth.trim_start_matches("Bearer ").trim();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cgroup_memory_values() {
        assert_eq!(parse_mem("1073741824\n"), Some(1073741824));
        assert_eq!(parse_mem("max\n"), None);
    }

    #[test]
    fn reads_memory_available_from_proc() {
        let text = "MemTotal:       1000000 kB\nMemAvailable:    400000 kB\n";
        assert_eq!(memory_bytes(text), Some((600_000 * 1024, 1_000_000 * 1024)));
    }

    #[test]
    fn counts_io_bytes() {
        let text = "rchar: 12\nwchar: 34\n";
        let rate = io_bytes(text).unwrap();
        assert_eq!(rate.read, 12);
        assert_eq!(rate.write, 34);
    }

    #[test]
    fn uptime_is_truncated_to_seconds() {
        let now = now_unix();
        assert_eq!(uptime(now - 3661), "1h1m1s");
    }

    #[test]
    fn percent_of_shares_and_clamps() {
        assert_eq!(percent_of(50, 200), 25.0);
        assert!((percent_of(1, 3) - 33.3333).abs() < 0.001);
        assert_eq!(percent_of(10, 0), 0.0);
        assert_eq!(percent_of(300, 200), 100.0);
    }
}
