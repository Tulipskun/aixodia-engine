//! Health probes and pid checks: is the engine up, and is a pid really it?

use super::*;

// --- health, pids ------------------------------------------------------------

pub(crate) fn http_get(url: &str, bearer: Option<&str>) -> Option<String> {
    use std::net::{TcpStream, ToSocketAddrs};
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let addr = hostport.to_socket_addrs().ok()?.next()?;
    let mut now = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).ok()?;
    now.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    now.set_write_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut req = format!("GET {path} HTTP/1.0\r\nHost: {hostport}\r\nConnection: close\r\n");
    if let Some(t) = bearer {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    now.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    // Bounded read: a hostile or broken local endpoint must not grow this
    // without limit, and only a literal 200 status line passes (the old
    // substring check passed any line merely mentioning 200 anywhere).
    std::io::Read::take(&mut now, 4 * 1024 * 1024)
        .read_to_string(&mut raw)
        .ok();
    let status = raw.lines().next().unwrap_or("");
    if status.split_whitespace().nth(1) != Some("200") {
        return None;
    }
    let body = raw
        .split("\r\n\r\n")
        .nth(1)
        .or_else(|| raw.split("\n\n").nth(1))?;
    Some(body.to_string())
}

pub(crate) fn healthz(c: &Cfg) -> Option<String> {
    let base = c.local_url.trim_end_matches('/');
    if let Some(path) = base.strip_prefix("file://") {
        return fs::read_to_string(path).ok();
    }
    http_get(&format!("{base}/healthz"), None)
}

pub(crate) fn parse_pid(body: &str) -> Option<i32> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    i32::try_from(v.get("pid")?.as_u64()?).ok()
}

/// Whether `pid` is running this very binary file, by device+inode.
///
/// The installer replaces the binary by rename, so a still-running previous
/// build keeps serving from an unlinked inode while its path already names
/// the new file: comparing paths (even via /proc/<pid>/exe) cannot tell the
/// two apart, the inode can. Anything unstat-able answers "same build" so an
/// exotic /proc layout never restarts an engine spuriously.
pub(crate) fn running_is_this_build(pid: i32) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let running = match std::fs::metadata(format!("/proc/{pid}/exe")) {
        Ok(meta) => meta,
        Err(_) => return true,
    };
    let mine = match std::fs::metadata(current_exe()) {
        Ok(meta) => meta,
        Err(_) => return true,
    };
    running.dev() == mine.dev() && running.ino() == mine.ino()
}

pub(crate) fn is_engine_pid(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let matches_name = |name: &str| {
        let stem = name.strip_suffix(" (deleted)").unwrap_or(name);
        stem.rsplit('/').next() == Some("aixodia-engine")
            || stem.rsplit('/').next() == Some("aixodia")
    };
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
        if matches_name(&exe.to_string_lossy()) {
            return true;
        }
    }
    // Only argv[0] counts: matching any argument meant `vim …/aixodia` or a
    // script mentioning the name was SIGTERMed by `aixodia stop` once its
    // pid landed in a stale pidfile. The exe link above is the primary
    // check; argv[0] covers the (deleted)-exe case.
    if let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) {
        if let Some(first) = cmdline.split(|b| *b == 0).next() {
            if matches_name(&String::from_utf8_lossy(first)) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn pid_alive(pid: i32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(close) = stat.rfind(')') else {
        return false;
    };
    // A torn read at process exit can end the stat right after ')': the
    // state field is simply absent then, which is not "alive" either way the
    // caller reads it, and indexing past the end used to panic in poll loops.
    let Some(rest) = stat.get(close + 2..) else {
        return false;
    };
    rest.split_whitespace().next() != Some("Z")
}

pub(crate) fn raw_pid(c: &Cfg) -> Option<i32> {
    let text = fs::read_to_string(pid_path(c)).ok()?;
    let first = text.lines().next()?.trim();
    let digits: String = first.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    digits.parse().ok()
}

pub(crate) fn pidfile_pid(c: &Cfg) -> Option<i32> {
    raw_pid(c).filter(|p| is_engine_pid(*p))
}

pub(crate) fn live_pid(c: &Cfg) -> Option<i32> {
    let body = healthz(c)?;
    parse_pid(&body).filter(|p| is_engine_pid(*p))
}

pub(crate) fn rotate_log(c: &Cfg) {
    let file = log_path(c);
    let Ok(meta) = fs::metadata(&file) else {
        return;
    };
    let limit = c.log_max_kb * 1024;
    if meta.len() <= limit {
        return;
    }
    let rotated = file.with_extension("log.1");
    if fs::rename(&file, &rotated).is_err() {
        die(&format!("cannot rotate {}", file.display()));
    }
    println!(
        "aixodia: rotated {} ({} bytes) to {}",
        file.display(),
        meta.len(),
        rotated.display()
    );
}
