//! The `autostart` command: profile.d login hook (and runit when present).

use super::*;

pub(crate) fn autostart_hook() -> PathBuf {
    let dir = env_or("AIXODIA_AUTOSTART_DIR", "/etc/profile.d");
    PathBuf::from(dir).join("aixodia-autostart.sh")
}

/// One shell word: single-quoted, with embedded single quotes escaped the
/// classic `'"'"'` way. Safe for any path string.
pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(crate) fn cmd_autostart(action: Option<&str>) -> i32 {
    let hook = autostart_hook();
    match action {
        None | Some("") => {
            if hook.exists() {
                println!("aixodia: autostart is on ({})", hook.display());
            } else {
                println!("aixodia: autostart is off");
            }
            if crate::auth::stored_session_token().is_some() {
                println!(
                    "aixodia: session token is recorded in {}",
                    state_dir().join(crate::auth::SESSION_TOKEN_FILE).display()
                );
            }
            if owner_file().exists() {
                println!("aixodia: owner is recorded in {}", owner_file().display());
            }
            return 0;
        }
        Some("off") => {
            if let Ok(sv_dir) = std::env::var("AIXODIA_SV_DIR") {
                let svc = PathBuf::from(&sv_dir).join("service/aixodia");
                if svc.exists() {
                    let _ = Command::new("sv").args(["down", "aixodia"]).status();
                    let _ = fs::remove_dir_all(&svc);
                    let _ = fs::remove_dir_all(PathBuf::from(&sv_dir).join("aixodia"));
                    println!("aixodia: runit service removed");
                }
            }
            if fs::remove_file(&hook).is_err() && hook.exists() {
                die(&format!("cannot remove {}", hook.display()));
            }
            println!("aixodia: autostart is off");
            println!("aixodia: the engine keeps running; 'aixodia stop' ends it");
            return 0;
        }
        Some("on") => {}
        Some(other) => die(&format!("usage: aixodia autostart on|off (got '{other}')")),
    }

    ensure_owner();
    if let Ok(sv_dir) = std::env::var("AIXODIA_SV_DIR") {
        if PathBuf::from(&sv_dir).is_dir() && find_in_path("sv").is_some() {
            install_runit_service(&sv_dir);
        }
    }
    if let Some(parent) = hook.parent() {
        if fs::create_dir_all(parent).is_err() {
            die(&format!("cannot create {}", parent.display()));
        }
    }
    let aixodia_path = find_in_path("aixodia")
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "/usr/local/bin/aixodia".to_string());
    // The path is single-quoted for the shell: it comes from PATH, and a
    // directory containing quotes or $() must not become login-shell code.
    let quoted = shell_quote(&aixodia_path);
    let body = format!(
        "# Written by 'aixodia autostart on'. Starts the engine if it is not already up.\n\
         # Silent on purpose: a login should never wait on a dead tunnel, and a shell\n\
         # that opens while the engine is still booting is not made to wait twice.\n\
         if [ -x {quoted} ]; then\n  \
           if ! {quoted} status >/dev/null 2>&1; then\n    \
             {quoted} start >/dev/null 2>&1 || true\n  \
           fi\n\
         fi\n"
    );
    if fs::write(&hook, body).is_err() {
        die(&format!("cannot install {}", hook.display()));
    }
    let _ = fs::set_permissions(&hook, fs::Permissions::from_mode(0o644));
    println!("aixodia: autostart is on ({})", hook.display());
    println!("aixodia: the next shell that opens starts the engine if it is not running");
    0
}

pub(crate) fn install_runit_service(sv_dir: &str) {
    let dir = PathBuf::from(sv_dir).join("aixodia");
    let link = PathBuf::from(sv_dir).join("service/aixodia");
    if fs::create_dir_all(&dir).is_err() {
        die(&format!("cannot create {}", dir.display()));
    }
    let aixodia = find_in_path("aixodia")
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "aixodia".into());
    let run = dir.join("run");
    if fs::write(
        &run,
        format!(
            "#!/bin/sh\nexec 2>&1\nexec {} serve\n",
            shell_quote(&aixodia)
        ),
    )
    .is_err()
    {
        die(&format!("cannot write {}", run.display()));
    }
    let _ = fs::set_permissions(&run, fs::Permissions::from_mode(0o755));
    if let Some(parent) = link.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(&link);
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        if symlink(&dir, &link).is_err() {
            die(&format!("cannot link {}", link.display()));
        }
    }
    let _ = Command::new("sv").args(["up", "aixodia"]).status();
    println!("aixodia: runit service installed at {}", dir.display());
}
