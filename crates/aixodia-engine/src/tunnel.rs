//! The engine's clocks.
//!
//! This module used to own the Cloudflare Named Tunnel: it started
//! `cloudflared`, waited for it to register, and restarted it whenever it
//! exited. The engine runs without Cloudflare now, so the tunnel is gone and
//! what remains is the part everything else reads: when this process started,
//! when the machine booted, and the version string that carries both. The
//! phone shows uptime from these, and an update that replaces the process in
//! place must not reset them.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Release tag baked in at build time; the daemon writes it with the start
/// second so a live service can be identified.
pub const VERSION_TAG: &str = "aixodia-engine/1.1";

/// When this process started, in unix seconds. A later start is a newer engine.
/// Zero means "not recorded", so [`started_at`] falls back to now.
static STARTED_AT: AtomicI64 = AtomicI64::new(0);

/// The unix second this process started.
pub fn started_at() -> i64 {
    let started = STARTED_AT.load(Ordering::Relaxed);
    if started != 0 {
        started
    } else {
        now_unix()
    }
}

/// Records the unix second this process started.
pub fn set_started_at(started: i64) {
    STARTED_AT.store(started, Ordering::Relaxed);
}

/// When this machine started, in unix seconds, read off its own uptime clock.
///
/// The phone shows uptime from this, because the count a reader wants is the
/// box's: a machine that has been up for nine days should say nine days after
/// an engine update restarted the process an hour ago. Where there is no
/// `/proc/uptime` the process start is the best answer left.
pub fn boot_time() -> i64 {
    let uptime = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|raw| {
            raw.split_whitespace()
                .next()
                .and_then(|head| head.parse::<f64>().ok())
        })
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map(|seconds| seconds as i64);
    match uptime {
        Some(seconds) => now_unix() - seconds,
        None => started_at(),
    }
}

/// The version column the daemon writes: the tag, the unix second this process
/// started, and the unix second the machine booted. The phone reads the uptime
/// it shows off the boot time and keeps the process start for telling one
/// engine from the next.
pub fn version_string() -> String {
    format!(
        "{VERSION_TAG} started={} boot={}",
        started_at(),
        boot_time()
    )
}

/// The current unix second.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The clock the phone counts on is the machine's, not the process's: an
    /// engine update restarts the process and must not restart the answer.
    #[test]
    fn the_boot_time_is_the_machines_not_the_engines() {
        let Ok(raw) = std::fs::read_to_string("/proc/uptime") else {
            assert_eq!(
                boot_time(),
                started_at(),
                "without a kernel clock the process start is the best answer"
            );
            return;
        };
        let uptime = raw
            .split_whitespace()
            .next()
            .and_then(|head| head.parse::<f64>().ok())
            .expect("kernel uptime") as i64;
        let measured = now_unix() - boot_time();
        assert!(
            (measured - uptime).abs() <= 1,
            "engine read {measured}, the kernel says {uptime}"
        );
    }

    #[test]
    fn the_version_column_carries_both_clocks() {
        let version = version_string();
        assert!(version.contains("started="), "{version}");
        let boot = version
            .split("boot=")
            .nth(1)
            .unwrap_or_default()
            .parse::<i64>()
            .expect("a boot time the phone can read");
        assert!(boot > 0 && boot <= now_unix(), "{version}");
        assert!(
            version.find("started=").unwrap() < version.find("boot=").unwrap(),
            "the reader that stops at the first number must still find the process start"
        );
    }
}
