//! The gateway itself: its state, the health endpoint and the routes that
//! are not chat — restart, logs, files and backup.
//!
//! The chat surface (sessions, turns, providers, models, attachments, the
//! OpenAI-shaped completions route) was removed with the chat feature: the
//! phone and the web console are terminal/screen/files clients now, and the
//! engine's remaining HTTP surface is the machine-shaped one below.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use crate::capacity;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

/// The release tag, baked in at build time. Bump on every release so a live
/// service can be identified via `GET /healthz`.
pub const VERSION: &str = "v1.178";

pub const REQUEST_MAX_BODY: usize = 8 << 20;

/// Reads recent engine log entries, newest first.
pub type LogReader = Arc<dyn Fn(i64, &str) -> Vec<Value> + Send + Sync>;

/// The engine's key/value state: D1's `system_state` in production. The
/// backup configuration is the remaining tenant.
#[async_trait::async_trait]
pub trait StateStore: Send + Sync {
    async fn get_state(&self, key: &str) -> anyhow::Result<Option<String>>;
    async fn put_state(&self, key: &str, value: &str) -> anyhow::Result<()>;
}

#[async_trait::async_trait]
impl StateStore for aixodia_db::State {
    async fn get_state(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.0.get_state(key).await?)
    }

    async fn put_state(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.0.put_state(key, value).await?;
        Ok(())
    }
}

pub struct Gateway {
    log_reader: RwLock<Option<LogReader>>,
    started_at: AtomicI64,
    /// The name this machine gave itself, so an operator reading `/healthz`
    /// sees which engine among several answered.
    instance: RwLock<String>,
    /// Where backup state lives: D1's `system_state` in production.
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

    /// Records when this engine process began, so `/healthz` can report how
    /// long the daemon has been up.
    pub fn set_started_at(&self, unix_seconds: i64) {
        self.started_at.store(unix_seconds, Ordering::SeqCst);
    }

    pub fn started_at(&self) -> i64 {
        self.started_at.load(Ordering::SeqCst)
    }

    /// Records the name this machine answers under, for `/healthz`.
    pub fn set_instance(&self, name: &str) {
        *self.instance.write().unwrap_or_else(|e| e.into_inner()) = name.to_string();
    }

    pub fn set_log_reader(&self, reader: LogReader) {
        *self.log_reader.write().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    }

    pub(crate) fn read_logs(&self, limit: i64, level: &str) -> Vec<Value> {
        match self
            .log_reader
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            Some(reader) => reader(limit, level),
            None => Vec::new(),
        }
    }

    pub fn set_state_store(&self, store: Arc<dyn StateStore>) {
        *self.state.write().unwrap_or_else(|e| e.into_inner()) = Some(store);
    }

    pub(crate) fn state_store(&self) -> Option<Arc<dyn StateStore>> {
        self.state.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The whole HTTP surface.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/healthz", get(healthz))
            .route("/restart", post(crate::restart::api_restart))
            .route("/api/logs", get(crate::api::api_logs))
            .merge(crate::files::router())
            .merge(crate::backup::router())
            // The gateway checks the request size itself, with the same
            // message Go's handler produces; axum's default 2 MiB limit would
            // answer first and with a different error.
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(self.clone())
    }
}

/// Reads and validates a JSON request body. `encoding/json` silently replaces
/// invalid bytes with U+FFFD, so a Thai message sent in the wrong encoding
/// would be saved as a row of replacement characters; this refuses it instead.
pub fn decode_body<T: DeserializeOwned>(body: Bytes) -> anyhow::Result<T> {
    if body.len() > REQUEST_MAX_BODY {
        anyhow::bail!("request body exceeds the {REQUEST_MAX_BODY}-byte limit");
    }
    let raw = std::str::from_utf8(&body).map_err(|_| {
        anyhow::anyhow!("request body is not valid UTF-8; send the message as UTF-8 text")
    })?;
    serde_json::from_str(raw).map_err(|err| anyhow::anyhow!("cannot decode JSON body: {err}"))
}

pub fn write_json(status: StatusCode, payload: Value) -> Response {
    (status, Json(payload)).into_response()
}

pub fn write_error(status: StatusCode, err_type: &str, message: &str) -> Response {
    write_json(
        status,
        json!({"error": {"message": message, "type": err_type}}),
    )
}

async fn healthz(State(g): State<Arc<Gateway>>) -> Response {
    // The endpoint is open for tunnel health checks and is polled by the
    // gateway, the app and this tunnel: the answer has to be immediate. CPU is
    // therefore reported from a sample taken in the background — a fresh one
    // would mean sleeping 180ms in the request, which is the whole latency of
    // every health check anybody makes. Memory and uptime are file reads.
    let metrics = system_metrics().await;
    let idle = true; // No chats remain to be busy.
    write_json(
        StatusCode::OK,
        json!({
            "ok": true,
            "instance": g.instance.read().unwrap_or_else(|e| e.into_inner()).clone(),
            "version": VERSION,
            "started": g.started_at(),
            "pid": std::process::id(),
            "update": "signal:USR1",
            "idle": idle,
            "cpu_percent": metrics.cpu_percent,
            "cpu_cores": metrics.cpu_cores,
            "memory_used_bytes": metrics.memory_used_bytes,
            "memory_total_bytes": metrics.memory_total_bytes,
            "memory_percent": metrics.memory_percent,
            "disk_used_bytes": metrics.disk_used_bytes,
            "disk_total_bytes": metrics.disk_total_bytes,
            "disk_percent": metrics.disk_percent,
            "io_read_bps": metrics.io_read_bps,
            "io_write_bps": metrics.io_write_bps,
            "uptime_seconds": metrics.uptime_seconds,
        }),
    )
}

#[derive(Debug, Default)]
struct SystemMetrics {
    cpu_percent: Option<f64>,
    /// The cores the percentage is a share of: the cgroup quota when there is
    /// one, else the machine's own. A card that says "12 %" without saying of
    /// what is a number nobody can act on.
    cpu_cores: Option<f64>,
    memory_used_bytes: Option<u64>,
    memory_total_bytes: Option<u64>,
    memory_percent: Option<f64>,
    disk_used_bytes: Option<u64>,
    disk_total_bytes: Option<u64>,
    disk_percent: Option<f64>,
    /// This process's own read and write throughput, in bytes per second.
    io_read_bps: Option<f64>,
    io_write_bps: Option<f64>,
    uptime_seconds: Option<f64>,
}

/// The memory this process may allocate, and how much of it is in use.
///
/// The cgroup's ceiling is the machine this engine actually lives in; `/proc`
/// describes the host, and a container with eight gigabytes reads a hundred and
/// twenty-six. When nothing limits this process the host *is* the answer.
async fn allowed_memory() -> Option<(u64, u64)> {
    let ceiling = tokio::fs::read_to_string("/sys/fs/cgroup/memory.max").await;
    let charge = tokio::fs::read_to_string("/sys/fs/cgroup/memory.current").await;
    if let (Ok(ceiling), Ok(charge)) = (ceiling, charge) {
        if let Some(allowed) = capacity::memory_used_total(&ceiling, &charge) {
            return Some(allowed);
        }
    }
    let memory = tokio::fs::read_to_string("/proc/meminfo").await.ok()?;
    memory_bytes(&memory)
}

/// The used and total size of the filesystem the engine writes to, from
/// `statvfs`.
///
/// The engine's own files are what the disk is for — sessions, uploads, backups —
/// so this is the number worth showing next to CPU and memory, not the size of
/// every mount on the machine. When a container's storage is quota'd, statvfs
/// reports the quota: the usable size, not the volume's.
fn disk_usage() -> Option<(u64, u64)> {
    // The state directory may not exist yet on a first start; the filesystem it
    // will live on is still the right answer, so the walk goes up until statvfs
    // recognises a directory.
    let mut dir = aixodia_state::state_dir();
    loop {
        if let Some(usage) = statvfs(&dir) {
            return Some(usage);
        }
        if !dir.pop() {
            return None;
        }
    }
}

fn statvfs(dir: &std::path::Path) -> Option<(u64, u64)> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: `stat` is owned here and only written by statvfs, and the path is a
    // valid C string that outlives the call.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above; statvfs does not retain the path or the struct.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let block = stat.f_frsize as u64;
    let total = (stat.f_blocks as u64).saturating_mul(block);
    let available = (stat.f_bavail as u64).saturating_mul(block).min(total);
    Some((total.saturating_sub(available), total))
}

/// The bytes this process has read and written, from `/proc/self/io`.
fn io_bytes(contents: &str) -> Option<(u64, u64)> {
    let mut read = None;
    let mut write = None;
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        match fields.next()? {
            "read_bytes:" => read = fields.next()?.parse::<u64>().ok(),
            "write_bytes:" => write = fields.next()?.parse::<u64>().ok(),
            _ => continue,
        }
    }
    Some((read?, write?))
}

/// Read and write throughput of this process, in bytes per second.
type IoRate = (Option<f64>, Option<f64>);

/// The I/O throughput of the last background sample, kept warm once per second.
///
/// `/proc/self/io` is cumulative, so a rate needs two reads a second apart. That
/// wait belongs in a task of its own for the same reason the CPU sample does: a
/// health check must not sleep.
fn io_rate() -> IoRate {
    static SHARED: OnceLock<Arc<std::sync::RwLock<IoRate>>> = OnceLock::new();
    let shared = SHARED.get_or_init(|| {
        let shared = Arc::new(std::sync::RwLock::new((None, None)));
        let writer = shared.clone();
        tokio::spawn(async move {
            loop {
                if let Some(rate) = sample_io().await {
                    *writer.write().unwrap_or_else(|e| e.into_inner()) = rate;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        shared
    });
    *shared.read().unwrap_or_else(|e| e.into_inner())
}

async fn sample_io() -> Option<IoRate> {
    let before = io_bytes(&tokio::fs::read_to_string("/proc/self/io").await.ok()?)?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let after = io_bytes(&tokio::fs::read_to_string("/proc/self/io").await.ok()?)?;
    let seconds = 0.5_f64;
    let read = after.0.saturating_sub(before.0) as f64 / seconds;
    let write = after.1.saturating_sub(before.1) as f64 / seconds;
    Some((Some(read), Some(write)))
}

fn cpu_ticks(contents: &str) -> Option<(u64, u64)> {
    let line = contents.lines().next()?;
    let mut fields = line.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let values: Vec<u64> = fields.map(str::parse).collect::<Result<_, _>>().ok()?;
    if values.len() < 4 {
        return None;
    }
    let total = values.iter().copied().sum();
    let idle = values
        .get(3)
        .copied()
        .unwrap_or(0)
        .saturating_add(values.get(4).copied().unwrap_or(0));
    Some((total, idle))
}

fn memory_bytes(contents: &str) -> Option<(u64, u64)> {
    let mut total_kib = None;
    let mut available_kib = None;
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        match fields.next()? {
            "MemTotal:" => total_kib = fields.next()?.parse::<u64>().ok(),
            "MemAvailable:" => available_kib = fields.next()?.parse::<u64>().ok(),
            _ => continue,
        }
    }
    let total = total_kib?.checked_mul(1024)?;
    let available = available_kib?.checked_mul(1024)?.min(total);
    Some((total.saturating_sub(available), total))
}

/// The CPU percentage of the last background sample, kept warm once per second.
///
/// The sample costs a 180ms wait (two reads), which belongs in a task of its own,
/// not in the request that asks for it. `None` until the first sample lands.
fn cpu_percent() -> Option<f64> {
    static SHARED: OnceLock<Arc<std::sync::RwLock<Option<f64>>>> = OnceLock::new();
    let shared = SHARED.get_or_init(|| {
        let shared = Arc::new(std::sync::RwLock::new(None));
        let writer = shared.clone();
        tokio::spawn(async move {
            loop {
                if let Some(percent) = sample_cpu().await {
                    *writer.write().unwrap_or_else(|e| e.into_inner()) = Some(percent);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        shared
    });
    *shared.read().unwrap_or_else(|e| e.into_inner())
}

/// The cores this process may keep busy: its cgroup quota, else the machine's.
async fn usable_cores() -> f64 {
    let quota = tokio::fs::read_to_string("/sys/fs/cgroup/cpu.max")
        .await
        .ok()
        .and_then(|text| capacity::cores_from_cpu_max(&text));
    quota.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|count| count.get() as f64)
            .unwrap_or(1.0)
    })
}

/// The percentage of the cores this process may use, measured rather than
/// guessed: the cgroup's own CPU time twice, 180ms apart.
///
/// The cgroup's usage is the honest numerator — `/proc/stat` counts every other
/// container on the host — and its quota is the honest denominator, so a
/// container with four cores of a thirty-two-core machine reads 100 % when it is
/// using all four rather than 12 %.
async fn sample_cpu() -> Option<f64> {
    let cores = usable_cores().await;
    let before = cgroup_usage_usec().await;
    tokio::time::sleep(Duration::from_millis(180)).await;
    let after = cgroup_usage_usec().await;
    match (before, after) {
        (Some(before), Some(after)) => capacity::percent_of_allowance(
            after.saturating_sub(before),
            Duration::from_millis(180),
            cores,
        ),
        _ => sample_cpu_from_proc(cores).await,
    }
}

/// The CPU time this cgroup has spent, in microseconds.
async fn cgroup_usage_usec() -> Option<u64> {
    tokio::fs::read_to_string("/sys/fs/cgroup/cpu.stat")
        .await
        .ok()
        .and_then(|text| capacity::usage_usec(&text))
}

/// The machine's own busy fraction, for a host that has no cgroup to ask.
///
/// The whole machine's CPU time is the only numerator available there, and the
/// whole machine's cores the only denominator, so the answer is the same shape
/// as the cgroup's: how much of the computer the engine can reach is busy.
async fn sample_cpu_from_proc(cores: f64) -> Option<f64> {
    let before = cpu_ticks(&tokio::fs::read_to_string("/proc/stat").await.ok()?)?;
    tokio::time::sleep(Duration::from_millis(180)).await;
    let after = cpu_ticks(&tokio::fs::read_to_string("/proc/stat").await.ok()?)?;
    let total = after.0.saturating_sub(before.0);
    let idle = after.1.saturating_sub(before.1).min(total);
    if total == 0 {
        return None;
    }
    // The ticks are whole-machine jiffies; dividing by the core count turns them
    // into the same "cores busy" the cgroup reports.
    let busy_cores = (total - idle) as f64;
    capacity::percent_of_allowance(
        (busy_cores * 1_000_000.0 / cores.max(1.0)) as u64,
        Duration::from_millis(180),
        cores,
    )
}

async fn system_metrics() -> SystemMetrics {
    let cores = usable_cores().await;
    let mut metrics = SystemMetrics {
        cpu_percent: cpu_percent(),
        cpu_cores: Some(cores),
        ..SystemMetrics::default()
    };

    if let Some((used, total)) = allowed_memory().await {
        metrics.memory_used_bytes = Some(used);
        metrics.memory_total_bytes = Some(total);
        if total > 0 {
            metrics.memory_percent = Some(used as f64 / total as f64 * 100.0);
        }
    }

    if let Some((used, total)) = disk_usage() {
        metrics.disk_used_bytes = Some(used);
        metrics.disk_total_bytes = Some(total);
        if total > 0 {
            metrics.disk_percent = Some(used as f64 / total as f64 * 100.0);
        }
    }

    let (read, write) = io_rate();
    metrics.io_read_bps = read;
    metrics.io_write_bps = write;

    if let Ok(uptime) = tokio::fs::read_to_string("/proc/uptime").await {
        metrics.uptime_seconds = uptime
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<f64>().ok());
    }

    metrics
}

#[cfg(test)]
mod system_metrics_tests {
    use super::{cpu_ticks, io_bytes, memory_bytes};

    #[test]
    fn parses_aggregate_cpu_ticks_and_counts_iowait_as_idle() {
        let (total, idle) = cpu_ticks("cpu  10 2 3 40 5 1 1 0 0 0\ncpu0 1 0 0 4 0 0 0 0 0 0")
            .expect("aggregate CPU line");
        assert_eq!(total, 62);
        assert_eq!(idle, 45);
    }

    #[test]
    fn calculates_used_memory_from_mem_available() {
        let (used, total) = memory_bytes(
            "MemTotal:         100 kB\nMemFree:           10 kB\nMemAvailable:      25 kB\n",
        )
        .expect("memory values");
        assert_eq!(total, 102_400);
        assert_eq!(used, 76_800);
    }

    #[test]
    fn reads_this_processes_io_counters() {
        let (read, write) = io_bytes(
            "rchar: 1234\nwchar: 5678\nsyscr: 9\nsyscw: 10\nread_bytes: 4096\nwrite_bytes: 8192\n",
        )
        .expect("io counters");
        assert_eq!((read, write), (4096, 8192));
    }

    #[test]
    fn missing_proc_fields_do_not_create_metrics() {
        assert_eq!(cpu_ticks("btime 123"), None);
        assert_eq!(memory_bytes("MemFree: 100 kB"), None);
        assert_eq!(io_bytes("rchar: 1"), None);
    }

    #[test]
    fn the_disk_is_the_filesystem_the_engine_writes_to() {
        let (used, total) = super::disk_usage().expect("statvfs on the state directory");
        assert!(total > 0, "a filesystem has size");
        assert!(used <= total, "used {used} cannot exceed total {total}");
    }

    #[test]
    fn a_state_directory_that_does_not_exist_yet_still_has_a_filesystem() {
        // A first start: the walk finds the nearest directory that does exist,
        // because that is the filesystem the state directory will be created on.
        let missing = std::path::Path::new("/tmp/aixodia-not-created-yet/deeper");
        assert_eq!(super::statvfs(missing), None);
        assert!(
            super::statvfs(std::path::Path::new("/tmp")).is_some(),
            "the parent of a missing directory is the answer"
        );
    }
}
