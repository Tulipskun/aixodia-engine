//! System metrics for `/healthz`: cgroup/proc/statvfs scraping, split out of
//! the gateway router so the HTTP surface and the monitoring agent are
//! separate files with separate jobs.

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

pub(crate) async fn system_metrics() -> SystemMetrics {
    // Cached briefly: /healthz is unauthenticated, and sampling cpu sleeps
    // 180ms per call — uncached, a probe flood pinned a task per request.
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, SystemMetrics)>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(slot) = cache.lock() {
        if let Some((at, metrics)) = slot.as_ref() {
            if at.elapsed() < std::time::Duration::from_secs(2) {
                return metrics.clone();
            }
        }
    }
    let fresh = system_metrics_fresh().await;
    if let Ok(mut slot) = cache.lock() {
        *slot = Some((std::time::Instant::now(), fresh.clone()));
    }
    fresh
}

async fn system_metrics_fresh() -> SystemMetrics {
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

pub(crate) fn parse_mem(text: &str) -> Option<u64> {
    let trimmed = text.trim();
    if trimmed == "max" {
        return None;
    }
    trimmed.parse().ok()
}

pub(crate) fn memory_bytes(contents: &str) -> Option<(u64, u64)> {
    let mut total = None;
    let mut available = None;
    for line in contents.lines() {
        // Skip a malformed/blank line instead of abandoning the whole parse.
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Ok(value) = parts.next().unwrap_or("").parse::<u64>() else {
            continue;
        };
        match key {
            "MemTotal:" => total = Some(value.saturating_mul(1024)),
            "MemAvailable:" => available = Some(value.saturating_mul(1024)),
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
pub(crate) struct IoRate {
    pub(crate) read: u64,
    pub(crate) write: u64,
}

async fn io_rate() -> Option<(u64, u64)> {
    let text = tokio::fs::read_to_string("/proc/self/io").await.ok()?;
    let rate = io_bytes(&text)?;
    Some((rate.read, rate.write))
}

pub(crate) fn io_bytes(contents: &str) -> Option<IoRate> {
    let mut rate = IoRate::default();
    for line in contents.lines() {
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("rchar:") => {
                if let Some(value) = parts.next().and_then(|v| v.parse().ok()) {
                    rate.read = value;
                }
            }
            Some("wchar:") => {
                if let Some(value) = parts.next().and_then(|v| v.parse().ok()) {
                    rate.write = value;
                }
            }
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

pub(crate) async fn usable_cores() -> f64 {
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
