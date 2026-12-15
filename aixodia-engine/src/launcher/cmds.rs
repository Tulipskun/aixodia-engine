//! The `aixodia <command>` subcommands and the binary's dispatch.

use super::autostart::*;
use super::gateway_cmds::*;
use super::*;

// --- update check before a fresh start ---------------------------------------

pub(crate) fn maybe_update(c: &Cfg, engine: &Path) {
    if std::env::var("AIXODIA_SKIP_UPDATE").as_deref() == Ok("1") {
        return;
    }
    if live_pid(c).is_some() {
        return;
    }
    match Command::new(engine).arg("__update").status() {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!(
            "aixodia: update check skipped ({}); starting the installed build",
            s.code().unwrap_or(1)
        ),
        Err(e) => eprintln!("aixodia: update check skipped ({e}); starting the installed build"),
    }
}

pub(crate) fn cmd_start(c: &Cfg) -> i32 {
    if !claim_start_lock() {
        println!("aixodia: another start is already in progress");
        return 0;
    }
    let result = cmd_start_inner(c);
    release_start_lock();
    result
}

pub(crate) fn cmd_start_inner(c: &Cfg) -> i32 {
    let engine = require_prerequisites(c);
    maybe_update(c, &engine);
    ensure_owner();
    if !gateway_chosen() {
        let mode = choose_gateway_arrow();
        write_gateway_config(&mode, "", "");
        println!("aixodia: gateway mode {mode}");
    }
    if gateway_mode() != "lan" {
        match ensure_cloudflared() {
            Some(cf) => std::env::set_var("AIXODIA_CLOUDFLARED", &cf),
            None => die("cloudflared is not installed and could not be downloaded — install it manually (e.g. apt install cloudflared) and run 'aixodia start' again"),
        }
    }
    let file = pid_path(c);

    if let Some(pid) = live_pid(c) {
        if !running_is_this_build(pid) {
            // The binary on disk was replaced (the installer does exactly
            // this) while the previous build kept serving: report-and-exit
            // would strand the machine on the old build forever, so restart
            // into the installed one — the same stop/start `update` does.
            println!(
                "aixodia: engine pid {pid} is running the previous build; restarting into the installed one"
            );
            if cmd_stop(c) != 0 {
                return 1;
            }
            std::thread::sleep(Duration::from_millis(300));
        } else {
            let _ = fs::write(&file, format!("{pid}\n"));
            println!("aixodia: engine already running (pid {pid})");
            println!("aixodia: log {}", log_path(c).display());
            std::env::set_var("AIXODIA_STATE_DIR", state_dir());
            if crate::publish_once() != 0 {
                eprintln!("aixodia: could not publish the engine address");
            }
            return 0;
        }
    }

    let _ = fs::remove_file(gateway_url_file());
    if let Some(pid) = pidfile_pid(c) {
        println!("aixodia: pid {pid} is an engine but does not answer healthz; stopping it first");
        cmd_stop(c);
    } else {
        let _ = fs::remove_file(&file);
    }

    spawn_supervisor(c, &engine, &file);
    match wait_for_engine(c) {
        StartWait::Running | StartWait::StillBooting => 0,
        StartWait::Failed => {
            report_start_failure(c, &engine, &file);
            1
        }
    }
}

pub(crate) fn cmd_stop(c: &Cfg) -> i32 {
    let file = pid_path(c);
    let (pid, source) = match live_pid(c) {
        Some(p) => (Some(p), "healthz"),
        None => (pidfile_pid(c), "pidfile"),
    };
    let Some(pid) = pid else {
        die("engine is not running");
    };
    let _ = fs::write(state_dir().join("engine.stop"), "");
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        die(&format!("cannot send SIGTERM to pid {pid}"));
    }
    for _ in 0..100 {
        if !pid_alive(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if pid_alive(pid) {
        eprintln!("aixodia: pid {pid} (found via {source}) is still alive after SIGTERM");
        return 1;
    }
    let _ = fs::remove_file(&file);
    let _ = fs::remove_file(gateway_url_file());
    println!("aixodia: engine stopped (pid {pid}, found via {source})");
    0
}

pub(crate) fn cmd_status(c: &Cfg) -> i32 {
    if let Some(body) = healthz(c) {
        println!("{}", body.trim_end());
        return 0;
    }
    let file = pid_path(c);
    if file.exists() {
        eprintln!(
            "aixodia: engine is not running; {} names pid {}",
            file.display(),
            raw_pid(c)
                .map(|p| p.to_string())
                .unwrap_or_else(|| "none".into())
        );
    } else {
        eprintln!("aixodia: engine is not running");
    }
    1
}

pub(crate) fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let skip = lines.len().saturating_sub(n);
    lines[skip..].join("\n")
}

pub(crate) fn cmd_logs(c: &Cfg, arg: Option<&str>) -> i32 {
    let raw = arg.unwrap_or("40");
    if raw.is_empty() || !raw.chars().all(|ch| ch.is_ascii_digit()) {
        die("log limit must be an integer from 1 to 2000");
    }
    let limit: usize = raw.parse().unwrap_or(0);
    if !(1..=2000).contains(&limit) {
        die("log limit must be from 1 to 2000");
    }
    let path = log_path(c);
    let Ok(text) = fs::read_to_string(&path) else {
        die(&format!("{} is not readable", path.display()));
    };
    println!("aixodia: reading {}", path.display());
    println!("{}", tail_lines(&text, limit));
    0
}

/// Update to the latest published build, like `opencode upgrade`: stop,
/// replace the binary, start again. The pid is allowed to change — state
/// lives on disk (state dir, tmux holders survive), and clients reconnect
/// to the address the restarted engine re-announces. The same-pid exec
/// swap remains available to the engine's own update watcher; the command
/// does not need it. A failed update still restarts the previous build.
pub(crate) fn cmd_update(c: &Cfg) -> i32 {
    let was_running = live_pid(c).is_some();
    if was_running {
        println!("aixodia: updating the running engine (it will restart into the new build)");
        let rc = cmd_stop(c);
        if rc != 0 {
            return rc;
        }
        // Let the supervisor notice the stop marker and exit before the
        // replacement lands; the download itself takes longer than this.
        std::thread::sleep(Duration::from_millis(300));
    }
    let engine = engine_path();
    let updated = match Command::new(&engine).arg("__update").status() {
        Ok(s) if s.success() => true,
        Ok(s) => {
            eprintln!("aixodia: update failed ({})", s.code().unwrap_or(1));
            false
        }
        Err(e) => {
            eprintln!("aixodia: update failed ({e})");
            false
        }
    };
    if was_running {
        println!("aixodia: restarting into the updated build");
        std::env::set_var("AIXODIA_SKIP_UPDATE", "1");
        let rc = cmd_start(c);
        std::env::remove_var("AIXODIA_SKIP_UPDATE");
        return if updated { rc } else { 1 };
    }
    if updated {
        0
    } else {
        1
    }
}
const USAGE: &str = "usage: aixodia <command>\n\
\n\
  start          start the engine in the background (records the gh owner first)\n\
  status         print the running engine's health\n\
  logs [n]       print the latest n log-table entries (default 40), or the\n\
                 engine log file when the engine is not answering\n\
  stop           send SIGTERM to the running engine and clear the pid file\n\
  update         update to the latest build and restart into it when running\n\
  publish        update the GitHub discovery pointer if it has changed\n\
  gateway        choose how phones reach the engine: lan, quick, or named\n\
                 (no argument opens a picker; 'gateway status' reports the\n\
                 current mode and public address)\n\
  autostart on   start the engine whenever a shell opens\n\
  autostart off  forget it and remove that hook\n\
  autostart      report whether the hook is installed\n\
  serve          run the engine in this process, for a supervisor to own\n\
\n\
The owner is the GitHub account `gh` is signed in as; `aixodia start` records it.\n\
The engine publishes its address and name into `<owner>/aixodia-pair` so an app\n\
signed in with the same account finds it.\n\
Nothing here needs a Cloudflare account.\n\
'aixodia gateway quick' gives the engine a public trycloudflare.com address\n\
without an account; 'aixodia gateway named --hostname HOST --token-file FILE'\n\
uses a tunnel the operator created in Cloudflare.\n\
AIXODIA_BIND sets the address the engine listens on\n\
(default 0.0.0.0; set 127.0.0.1 for this machine only).\n\
State, pid file (aixodia.pid) and log (engine.log) live in AIXODIA_HOME, by default ~/.aixodia.\n";

pub(crate) fn print_usage() {
    print!("{USAGE}");
}

/// Entry point for launcher subcommands. Returns the process exit code.
pub(crate) fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let c = cfg();
    match std::env::args().nth(1).as_deref() {
        Some("start" | "run" | "up") => cmd_start(&c),
        Some("stop") => cmd_stop(&c),
        Some("status") => cmd_status(&c),
        Some("logs") => cmd_logs(&c, args.first().map(String::as_str)),
        Some("update") => cmd_update(&c),
        Some("gateway") => cmd_gateway(&c, &args),
        Some("autostart") => cmd_autostart(args.first().map(String::as_str)),
        Some("help" | "-h" | "--help") => {
            print_usage();
            0
        }
        Some(other) => {
            eprintln!("aixodia: unknown command '{other}'");
            eprint!("{USAGE}");
            2
        }
        None => {
            print_usage();
            0
        }
    }
}
