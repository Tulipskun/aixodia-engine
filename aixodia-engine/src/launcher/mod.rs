//! The launcher, in the binary: `start`, `stop`, `status`, `logs`,
//! `gateway`, `autostart`, `update` and `publish` as subcommands of the one
//! executable, so an install is a single file. `serve` (and no argument)
//! runs the engine in this process for a supervisor to own; `__supervise`
//! is the hidden supervisor `start` spawns to own the detached engine and
//! restart it into an installed update that could not swap in place.
//!
//! This is a faithful port of the former shell launcher: same state files,
//! same messages, same env stripping before the engine is spawned. The
//! owner is still the GitHub account `gh` is signed in as, recorded by
//! `start` into `owner.json`.

use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::picker::choose_gateway_arrow;
#[cfg(test)]
use crate::picker::wrapped_rows;

// --- configuration (the former launcher's environment) ---------------------

struct Cfg {
    home: PathBuf,
    pid_file_name: String,
    log_file_name: String,
    log_max_kb: u64,
    start_wait_s: u64,
    bind: String,
    local_url: String,
}

fn env_or(name: &str, fallback: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v,
        _ => fallback.to_string(),
    }
}

fn home_dir() -> PathBuf {
    if let Ok(h) = std::env::var("AIXODIA_HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => PathBuf::from(h).join(".aixodia"),
        _ => PathBuf::from(".aixodia"),
    }
}

fn state_dir() -> PathBuf {
    match std::env::var("AIXODIA_STATE_DIR") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => home_dir(),
    }
}

fn cfg() -> Cfg {
    Cfg {
        home: home_dir(),
        pid_file_name: env_or("AIXODIA_PID_FILE", "aixodia.pid"),
        log_file_name: env_or("AIXODIA_LOG_FILE", "engine.log"),
        log_max_kb: env_or("AIXODIA_LOG_MAX_KB", "8192").parse().unwrap_or(8192),
        start_wait_s: env_or("AIXODIA_START_WAIT", "30").parse().unwrap_or(30),
        bind: env_or("AIXODIA_BIND", "0.0.0.0"),
        local_url: env_or("AIXODIA_LOCAL_URL", "http://127.0.0.1:8787"),
    }
}

fn pid_path(c: &Cfg) -> PathBuf {
    c.home.join(&c.pid_file_name)
}

fn log_path(c: &Cfg) -> PathBuf {
    c.home.join(&c.log_file_name)
}

pub(crate) fn die(msg: &str) -> ! {
    eprintln!("aixodia: {msg}");
    std::process::exit(1);
}

pub(crate) fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn write_atomic_600(path: &Path, content: &str) {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = dir.join(format!(".{file_name}.{}", std::process::id()));
    let made = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(content.as_bytes())?;
        fs::rename(&tmp, path)
    })();
    if made.is_err() {
        let _ = fs::remove_file(&tmp);
        die(&format!("cannot write {}", path.display()));
    }
}

// --- locating the engine (this binary) --------------------------------------

fn current_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("aixodia-engine"))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// The engine binary this launcher runs. In the merged binary that is this
/// executable itself, unless AIXODIA_ENGINE_BIN says otherwise (tests).
fn engine_path() -> PathBuf {
    if let Ok(want) = std::env::var("AIXODIA_ENGINE_BIN") {
        if !want.is_empty() {
            if let Some(p) = find_in_path(&want) {
                return p;
            }
            let here = current_exe();
            if let Some(dir) = here.parent() {
                let sibling = dir.join(&want);
                if is_executable(&sibling) {
                    return sibling;
                }
            }
            die(&format!(
                "engine binary '{want}' not found — reinstall with the install script"
            ));
        }
    }
    current_exe()
}

mod autostart;
mod cloudflared;
mod cmds;
mod gateway_cmds;
mod health;
mod owner;
mod supervisor;

pub(crate) use cmds::main;
pub(crate) use supervisor::{prepare_serve, supervise};

use cloudflared::*;
#[cfg(test)]
use cmds::*;
#[cfg(test)]
use gateway_cmds::*;
use health::*;
use owner::*;
use supervisor::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_process_running_as_the_engine_counts() {
        // A sleeper whose argv[0] is sleep is not the engine, however its pid
        // arrived in a stale pidfile.
        let mut plain = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .expect("sleep");
        let plain_pid = plain.id() as i32;
        assert!(
            !is_engine_pid(plain_pid),
            "an unrelated process is not stopped"
        );
        plain.kill().ok();
        let _ = plain.wait();

        // argv[0] spoofed to the engine name (exe still sleep) counts via the
        // argv[0] fallback — the one path a (deleted)-exe engine takes.
        let mut spoofed = std::process::Command::new("bash")
            .args(["-c", "exec -a aixodia-engine sleep 10"])
            .spawn()
            .expect("sh");
        let spoofed_pid = spoofed.id() as i32;
        // Poll briefly: bash may not have exec'd sleep yet at spawn return.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !is_engine_pid(spoofed_pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            is_engine_pid(spoofed_pid),
            "argv[0] naming the engine counts"
        );
        let _ = unsafe { libc::kill(spoofed_pid, libc::SIGTERM) };
        let _ = spoofed.wait();
    }

    #[test]
    fn only_this_very_file_counts_as_this_build() {
        assert!(super::running_is_this_build(std::process::id() as i32));
        let mut sleeper = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .expect("sleep");
        assert!(
            !super::running_is_this_build(sleeper.id() as i32),
            "a different binary on disk is a different build"
        );
        sleeper.kill().ok();
        let _ = sleeper.wait();
    }

    #[test]
    fn pid_parses_from_health_json() {
        assert_eq!(parse_pid(r#"{"ok":true,"pid":4242}"#), Some(4242));
        assert_eq!(parse_pid("not json"), None);
        assert_eq!(parse_pid(r#"{"ok":true}"#), None);
    }

    #[test]
    fn glibc_versions_scan_and_compare() {
        let text = "foo GLIBC_2.17 bar GLIBC_2.34 baz GLIBC_2.34";
        assert_eq!(glibc_versions(text).into_iter().max(), Some((2, 34)));
        assert!(glibc_versions("no versions here").is_empty());
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail_lines("a\nb\nc\nd\n", 2), "c\nd");
        assert_eq!(tail_lines("a\nb\n", 5), "a\nb");
        assert_eq!(tail_lines("", 3), "");
    }

    #[test]
    fn wrapped_rows_counts_physical_rows() {
        assert_eq!(wrapped_rows(0, 80), 1);
        assert_eq!(wrapped_rows(80, 80), 1);
        assert_eq!(wrapped_rows(81, 80), 2);
        assert_eq!(wrapped_rows(160, 80), 2);
        assert_eq!(wrapped_rows(161, 80), 3);
        assert_eq!(wrapped_rows(10, 0), 1);
    }

    #[test]
    fn gateway_mode_reads_the_written_choice() {
        let _env = crate::env_guard();
        let dir =
            std::env::temp_dir().join(format!("aixodia-launcher-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        std::env::set_var("AIXODIA_STATE_DIR", &dir);
        let _ = fs::remove_file(gateway_file());
        assert!(!gateway_chosen());
        write_gateway_config("quick", "", "");
        assert!(gateway_chosen());
        assert_eq!(gateway_mode(), "quick");
        write_gateway_config("named", "tok", "engine.example.com");
        assert_eq!(gateway_mode(), "named");
        let text = fs::read_to_string(gateway_file()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["token"], "tok");
        assert_eq!(v["hostname"], "engine.example.com");
        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var("AIXODIA_STATE_DIR");
    }
}
