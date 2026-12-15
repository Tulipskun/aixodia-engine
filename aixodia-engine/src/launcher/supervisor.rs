//! Spawning and supervising the detached engine process.

use super::*;

pub(crate) fn spawn_supervisor(c: &Cfg, engine: &Path, file: &Path) {
    let _ = fs::remove_file(state_dir().join("engine.stop"));
    rotate_log(c);
    println!(
        "aixodia: starting in the background; state {}",
        c.home.display()
    );
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(c));
    let Ok(log) = log else {
        die(&format!("cannot open {}", log_path(c).display()));
    };
    let err_log = log
        .try_clone()
        .unwrap_or_else(|_| fs::File::open("/dev/null").expect("devnull"));
    let mut sup = Command::new(engine);
    sup.arg("__supervise")
        .env("AIXODIA_PID_FILE", file)
        .env("AIXODIA_LAUNCH_ENGINE", engine)
        .env("AIXODIA_CHILD_STATE", state_dir())
        .env("AIXODIA_CHILD_BIND", &c.bind)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(err_log);
    unsafe {
        sup.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    if sup.spawn().is_err() {
        die("cannot start the engine supervisor");
    }
}

pub(crate) enum StartWait {
    Running,
    StillBooting,
    Failed,
}

pub(crate) fn wait_for_engine(c: &Cfg) -> StartWait {
    let mut gone = 0u32;
    for _ in 0..(c.start_wait_s * 5) {
        if live_pid(c).is_some() {
            let pid = pidfile_pid(c).or_else(|| raw_pid(c));
            println!(
                "aixodia: engine running (pid {}), log {}",
                pid.unwrap_or(0),
                log_path(c).display()
            );
            return StartWait::Running;
        }
        match raw_pid(c) {
            Some(raw) if !pid_alive(raw) => {
                gone += 1;
                if gone >= 3 {
                    break;
                }
            }
            _ => gone = 0,
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if let Some(pid) = pidfile_pid(c) {
        println!(
            "aixodia: engine is still booting after {}s (pid {pid}); watch {}",
            c.start_wait_s,
            log_path(c).display()
        );
        return StartWait::StillBooting;
    }
    StartWait::Failed
}

pub(crate) fn report_start_failure(c: &Cfg, engine: &Path, file: &Path) {
    eprintln!("aixodia: engine exited during startup; last log lines:");
    if let Ok(text) = fs::read_to_string(log_path(c)) {
        let lines: Vec<&str> = text.lines().collect();
        let mut tail = lines.iter().skip(lines.len().saturating_sub(20));
        for l in tail.clone() {
            eprintln!("{l}");
        }
        if tail.any(|l| l.contains("error while loading shared libraries") || l.contains("GLIBC_"))
        {
            eprintln!();
            eprintln!(
                "aixodia: the engine could not load a library it needs, so it could not start."
            );
            check_engine_loads(engine);
        }
    }
    let _ = fs::remove_file(file);
}

/// Atomic pid write (temp + rename) so a concurrent reader never sees a
/// half-truncated pidfile.
pub(crate) fn write_pid_atomic(path: &Path, pid: u32) {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".aixodia-pid.{}", std::process::id()));
    let written =
        std::fs::write(&tmp, format!("{pid}\n")).is_ok() && std::fs::rename(&tmp, path).is_ok();
    if !written {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Single-flight for `cmd_start`: two simultaneous starts both pass the
/// live check and spawn supervisors. The lock file names its owner; a lock
/// whose owner is dead is stale and taken over.
pub(crate) fn claim_start_lock() -> bool {
    let lock = state_dir().join("start.lock");
    let mine = format!("{}\n", std::process::id());
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
    {
        Ok(mut file) => {
            use std::io::Write as _;
            let _ = file.write_all(mine.as_bytes());
            true
        }
        Err(_) => {
            let owner: Option<i32> = std::fs::read_to_string(&lock)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            let alive = owner.is_some_and(|pid| pid != std::process::id() as i32 && pid_alive(pid));
            if alive {
                return false;
            }
            let _ = std::fs::remove_file(&lock);
            claim_start_lock()
        }
    }
}

pub(crate) fn release_start_lock() {
    let lock = state_dir().join("start.lock");
    let mine = std::process::id().to_string();
    if let Ok(text) = std::fs::read_to_string(&lock) {
        if text.trim() == mine {
            let _ = std::fs::remove_file(&lock);
        }
    }
}

pub(crate) fn supervise() -> i32 {
    let pid_file = PathBuf::from(env_or(
        "AIXODIA_PID_FILE",
        &pid_path(&cfg()).to_string_lossy(),
    ));
    let engine = PathBuf::from(env_or(
        "AIXODIA_LAUNCH_ENGINE",
        &current_exe().to_string_lossy(),
    ));
    let state = PathBuf::from(env_or(
        "AIXODIA_CHILD_STATE",
        &state_dir().to_string_lossy(),
    ));
    let bind = env_or("AIXODIA_CHILD_BIND", "0.0.0.0");
    let passthrough_cf = std::env::var("AIXODIA_CLOUDFLARED").ok();
    let passthrough_repo = std::env::var("AIXODIA_PAIR_REPO").ok();
    if std::env::set_current_dir(&state).is_err() {
        return 1;
    }
    const SECRET_ENV: &[&str] = &[
        "HF_TOKEN",
        "AUTH_WORKER_URL",
        "AUTH_SYNC_SECRET",
        "ACCESS_TEAM_DOMAIN",
        "ACCESS_APP_AUD",
        "ALLOWED_ORIGINS",
        "ALLOWED_GITHUB_USERS",
        "AIXODIA_MCP_UPSTREAM",
        "AIXODIA_DEVICE_TUNNELS",
        "AIXODIA_TMUX",
        "GITHUB_CLIENT_ID",
        "GITHUB_CLIENT_SECRET",
        "GITHUB_REDIRECT_URI",
        "CF_API_TOKEN",
        "CLOUDFLARE_API_TOKEN",
        "CLOUDFLARE_ACCOUNT_ID",
        "GITHUB_TOKEN",
        "GH_TOKEN",
    ];
    let stop_marker = state.join("engine.stop");
    loop {
        let mut cmd = Command::new(&engine);
        cmd.arg("serve").stdin(Stdio::null());
        // vars_os, not vars(): a non-Unicode variable in the inherited
        // environment panics the supervisor loop on every (re)spawn.
        for (k, v) in std::env::vars_os() {
            let Some(key) = k.to_str() else { continue };
            if key.starts_with("AIXODIA_") || SECRET_ENV.contains(&key) {
                continue;
            }
            cmd.env(&k, &v);
        }
        cmd.env("AIXODIA_STATE_DIR", &state);
        cmd.env("AIXODIA_BIND", &bind);
        if let Some(cf) = &passthrough_cf {
            cmd.env("AIXODIA_CLOUDFLARED", cf);
        }
        if let Some(pr) = &passthrough_repo {
            cmd.env("AIXODIA_PAIR_REPO", pr);
        }
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = match cmd.spawn() {
            Ok(ch) => ch,
            Err(_) => return 1,
        };
        write_pid_atomic(&pid_file, child.id());
        let status = child.wait();
        let code = match status {
            Ok(s) => s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(1)),
            Err(_) => 1,
        };
        println!("aixodia: engine exited with status {code}");
        if stop_marker.exists() {
            let _ = fs::remove_file(&stop_marker);
            break;
        }
        if code != 75 {
            break;
        }
        println!("aixodia: starting the installed build");
    }
    0
}

/// `serve` preparation, mirroring the shell launcher's cmd_serve: record
/// the owner, enter the home dir, hand the engine its state dir and bind,
/// and write our own pid where `stop`/`status` will look for it.
pub(crate) fn prepare_serve() {
    let c = cfg();
    if fs::create_dir_all(&c.home).is_err() {
        die(&format!("cannot create {}", c.home.display()));
    }
    ensure_owner();
    if std::env::set_current_dir(&c.home).is_err() {
        die(&format!("cannot enter {}", c.home.display()));
    }
    std::env::set_var("AIXODIA_STATE_DIR", state_dir());
    std::env::set_var("AIXODIA_BIND", &c.bind);
    let _ = fs::write(pid_path(&c), format!("{}\n", std::process::id()));
}
