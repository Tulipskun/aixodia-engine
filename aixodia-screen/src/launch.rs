//! Selects and starts a browser on the pane's own Wayland display.

use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};

mod install_dialog;

struct BrowserSettings {
    executable: Option<String>,
    profiles: PathBuf,
}

static SETTINGS: OnceLock<BrowserSettings> = OnceLock::new();

/// Sets the local `screen.conf` choice and the directory for Screen's browser profiles.
pub fn configure_browser(executable: Option<String>, profiles: PathBuf) {
    let _ = SETTINGS.set(BrowserSettings {
        executable,
        profiles,
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowserKind {
    ChromiumDefaultProfile,
    ChromiumBased,
    FirefoxBased,
    Other,
}

// Keep Chromium first for installations already using it. A setting in
// screen.conf takes precedence over this list and can name any executable.
const BROWSERS: &[(&str, BrowserKind)] = &[
    ("chromium", BrowserKind::ChromiumDefaultProfile),
    ("chromium-browser", BrowserKind::ChromiumBased),
    ("google-chrome-stable", BrowserKind::ChromiumBased),
    ("google-chrome", BrowserKind::ChromiumBased),
    ("firefox", BrowserKind::FirefoxBased),
    ("firefox-esr", BrowserKind::FirefoxBased),
    ("brave-browser", BrowserKind::ChromiumBased),
    ("brave", BrowserKind::ChromiumBased),
    ("microsoft-edge-stable", BrowserKind::ChromiumBased),
    ("microsoft-edge", BrowserKind::ChromiumBased),
    ("vivaldi-stable", BrowserKind::ChromiumBased),
    ("vivaldi", BrowserKind::ChromiumBased),
    ("opera", BrowserKind::ChromiumBased),
    ("google-chrome-beta", BrowserKind::ChromiumBased),
    ("google-chrome-unstable", BrowserKind::ChromiumBased),
    ("microsoft-edge-beta", BrowserKind::ChromiumBased),
    ("microsoft-edge-dev", BrowserKind::ChromiumBased),
    ("librewolf", BrowserKind::FirefoxBased),
    ("waterfox", BrowserKind::FirefoxBased),
    ("floorp", BrowserKind::FirefoxBased),
    ("zen-browser", BrowserKind::FirefoxBased),
    ("epiphany", BrowserKind::Other),
    ("falkon", BrowserKind::Other),
    ("qutebrowser", BrowserKind::Other),
    ("chrome", BrowserKind::ChromiumBased),
];

fn select_browser(preferred: Option<&str>, installed: impl Fn(&str) -> bool) -> Option<&str> {
    preferred.or_else(|| {
        BROWSERS
            .iter()
            .map(|(name, _)| *name)
            .find(|name| installed(name))
    })
}

fn on_path(name: &str, path: &OsStr) -> bool {
    std::env::split_paths(path).any(|dir| {
        dir.join(name)
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

struct RunningBrowser {
    executable: String,
    child: Child,
}

static BROWSER: Mutex<Option<RunningBrowser>> = Mutex::new(None);

impl RunningBrowser {
    fn is_running(&mut self) -> bool {
        let executable = &self.executable;
        match self.child.try_wait() {
            Ok(None) => return true,
            Ok(Some(status)) if !status.success() => {
                tracing::warn!("browser ({executable}) exited with {status}");
            }
            Ok(Some(_)) => {}
            Err(err) => {
                tracing::warn!("browser ({executable}) could not be checked: {err}");
            }
        }
        false
    }
}

/// Whether the process that wrote a Chrome profile lock is gone.
///
/// Chrome's lock is a symlink whose target is `<hostname>-<pid>`. A lock left by
/// a machine that no longer exists, or by a pid that is not running, is stale:
/// nothing is holding the profile and Chrome would still refuse to start.
fn lock_is_stale(target: &str, host: &str, alive: impl Fn(u32) -> bool) -> bool {
    let Some((holder, pid)) = target.rsplit_once('-') else {
        // A lock that is not a host and a pid is not one this can judge.
        return false;
    };
    if holder != host {
        return true;
    }
    match pid.parse::<u32>() {
        Ok(pid) => !alive(pid),
        Err(_) => false,
    }
}

/// Whether any browser is running on this machine, ours or not.
///
/// The profile belongs to the machine, not to this process: a second chromium
/// sharing it is a corrupted profile — measured as a "Profile error occurred"
/// dialog and two windows arguing over one lock. So a lock is only cleared when
/// no browser at all is alive, and a launcher click is answered by the browser
/// that is already there.
fn a_browser_is_running() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        let comm = comm.trim();
        if comm == "chrome" || comm == "chromium" || comm == "chrome_crashpad" {
            return true;
        }
    }
    false
}

/// Removes the profile locks a dead Chrome left behind.
///
/// The three links Chrome writes are removed together: a leftover socket or
/// cookie with no lock makes Chrome fail in a different way.
fn clear_stale_lock() {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let profile = Path::new(&home).join(".config/google-chrome");
    let lock = profile.join("SingletonLock");
    let Ok(target) = std::fs::read_link(&lock) else {
        return;
    };
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_string())
        .unwrap_or_default();
    let stale = lock_is_stale(&target.to_string_lossy(), &host, |pid| {
        Path::new(&format!("/proc/{pid}")).exists()
    });
    if !stale {
        return;
    }
    // A lock whose pid is gone can still belong to a browser that is alive under
    // another pid: chromium's lock is written once and its pid moves on with its
    // zygote. Taking it away then hands the profile to a second browser.
    if a_browser_is_running() {
        tracing::debug!("browser: a lock looks stale but a browser is running; left alone");
        return;
    }
    for name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
        let _ = std::fs::remove_file(profile.join(name));
    }
    tracing::info!("browser: cleared a lock left by a Chrome that is gone ({target:?})");
}

/// A session bus for the programs this pane starts, once per engine.
///
/// chromium asks the session bus about the desktop portal, the secret service and
/// power management many times a second and, with no bus at all, it retries every
/// one of them: measured in the browser's own log, hundreds of
/// "Failed to connect to the bus" lines in a few seconds of idle. A private bus
/// costs one process and turns that noise into one answer — "nothing is there".
fn session_bus() -> Option<String> {
    static BUS: OnceLock<Option<String>> = OnceLock::new();
    BUS.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("aixodia-bus-{}", std::process::id()));
        // 0700 like the browser profiles: a predictable /tmp dir with default
        // perms let any local user pre-create the bus socket path.
        std::fs::DirBuilder::new().mode(0o700).create(&dir).ok();
        let _ = std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let socket = dir.join("bus");
        let _ = std::fs::remove_file(&socket);
        let address = format!("unix:path={}", socket.display());
        // Not `--fork`: a daemon that detaches leaves this engine unable to say
        // whether it is alive, and `--print-address` through a pipe from a
        // forked child was measured as an empty string with no socket behind it.
        Command::new("dbus-daemon")
            .args(["--session", "--address"])
            .arg(&address)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        // The socket is the proof: the address is worth nothing until it exists.
        for _ in 0..50 {
            if socket.exists() {
                return Some(address);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        tracing::warn!("the pane's session bus did not come up; programs will retry one");
        None
    })
    .clone()
}

fn browser_profile(profiles: &Path, name: &str) -> io::Result<PathBuf> {
    let profile = profiles.join(name.strip_suffix("-stable").unwrap_or(name));
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&profile)?;
    Ok(profile)
}

fn browser_command(
    executable: &str,
    runtime_dir: &Path,
    socket: &str,
    profiles: &Path,
) -> io::Result<Command> {
    let name = Path::new(executable)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(executable);
    let kind = BROWSERS
        .iter()
        .find_map(|&(binary, kind)| (binary == name).then_some(kind))
        .unwrap_or(BrowserKind::Other);
    let mut command = Command::new(executable);
    command
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("WAYLAND_DISPLAY", socket)
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_SOCKET");
    match kind {
        BrowserKind::ChromiumDefaultProfile | BrowserKind::ChromiumBased => {
            command.args([
                "--ozone-platform=wayland",
                // The compositor consumes shared memory, without a GPU.
                "--disable-gpu",
                "--no-first-run",
                "--hide-crash-restore-bubble",
                // Permission popups have crashed Chromium on this compositor.
                "--deny-permission-prompts",
            ]);
            let default_profile = kind == BrowserKind::ChromiumDefaultProfile;
            // Keep the flags used by existing Chromium installations. Other
            // Chromium-based browsers refuse to start as root with the sandbox.
            if default_profile || runtime_dir.metadata()?.uid() == 0 {
                command.args(["--no-sandbox", "--test-type"]);
            }
            if default_profile {
                clear_stale_lock();
            } else {
                // Keep a separate profile so a browser on a different display
                // cannot take over this window.
                let mut arg = OsString::from("--user-data-dir=");
                arg.push(browser_profile(profiles, name)?);
                command.arg(arg);
            }
            command.arg("about:blank");
        }
        BrowserKind::FirefoxBased => {
            command
                .env("MOZ_ENABLE_WAYLAND", "1")
                .args(["--new-instance", "--profile"])
                .arg(browser_profile(profiles, name)?)
                .arg("about:blank");
        }
        BrowserKind::Other => {
            command
                .env("GDK_BACKEND", "wayland")
                .env("QT_QPA_PLATFORM", "wayland");
        }
    }
    Ok(command)
}

pub(crate) fn launch_browser(runtime_dir: &Path, socket: &str) {
    let mut held = BROWSER.lock().unwrap_or_else(|err| err.into_inner());
    if held.as_mut().is_some_and(RunningBrowser::is_running) {
        tracing::debug!("desktop: the browser is already open");
        return;
    }
    *held = None;

    let settings = SETTINGS.get();
    let preferred = settings.and_then(|settings| settings.executable.as_deref());
    let path = std::env::var_os("PATH");
    let Some(executable) = select_browser(preferred, |name| {
        path.as_deref().is_some_and(|path| on_path(name, path))
    }) else {
        tracing::warn!("desktop: no browser found on PATH; set browser= in screen.conf to select an executable");
        // Nothing to show a browser window with, so ask on the desktop
        // itself: a small self-drawn dialog offering to install Chromium
        // (see install_dialog). Spawned so the pane that asked for a
        // browser is not held up while a person decides.
        let runtime_dir = runtime_dir.to_path_buf();
        let socket = socket.to_owned();
        drop(held);
        std::thread::spawn(move || {
            if install_dialog::prompt_and_install(&runtime_dir, &socket) {
                launch_browser(&runtime_dir, &socket);
            }
        });
        return;
    };
    let profiles = settings.map_or_else(
        || runtime_dir.join("browser-profiles"),
        |settings| settings.profiles.clone(),
    );
    let mut command = match browser_command(executable, runtime_dir, socket, &profiles) {
        Ok(command) => command,
        Err(err) => {
            tracing::warn!("could not prepare browser ({executable}): {err}");
            return;
        }
    };
    if let Some(bus) = session_bus() {
        command.env("DBUS_SESSION_BUS_ADDRESS", bus);
    }
    let log_path = runtime_dir.join("browser.log");
    match File::create(&log_path).and_then(|log| Ok((log.try_clone()?, log))) {
        Ok((out, err)) => {
            command.stdout(out).stderr(err);
        }
        Err(err) => {
            tracing::warn!("cannot open browser log {}: {err}", log_path.display());
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    match command.stdin(Stdio::null()).spawn() {
        Ok(child) => {
            tracing::info!(
                "desktop: started browser ({executable}); log {}",
                log_path.display()
            );
            *held = Some(RunningBrowser {
                executable: executable.to_owned(),
                child,
            });
        }
        Err(err) => {
            tracing::warn!("could not start browser ({executable}) in the compositor: {err}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_an_installed_browser_without_chromium() {
        for executable in ["google-chrome", "firefox-esr", "brave-browser", "epiphany"] {
            assert_eq!(
                select_browser(None, |name| name == executable),
                Some(executable)
            );
        }
        assert_eq!(select_browser(None, |_| false), None);
        assert_eq!(select_browser(None, |_| true), Some("chromium"));
    }

    #[test]
    fn a_custom_executable_uses_the_pane_without_browser_specific_arguments() {
        let executable = "/opt/custom browser/start";
        assert_eq!(select_browser(Some(executable), |_| true), Some(executable));

        let runtime = Path::new("/run/aixodia-test");
        let command = browser_command(executable, runtime, "wayland-test", runtime).unwrap();
        assert_eq!(command.get_program(), executable);
        assert_eq!(command.get_args().len(), 0);
        let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(
            env[OsStr::new("WAYLAND_DISPLAY")],
            Some(OsStr::new("wayland-test"))
        );
        assert_eq!(
            env[OsStr::new("XDG_RUNTIME_DIR")],
            Some(runtime.as_os_str())
        );
        assert_eq!(env[OsStr::new("DISPLAY")], None);
        assert_eq!(env[OsStr::new("WAYLAND_SOCKET")], None);
    }

    #[test]
    fn a_lock_from_a_machine_that_is_gone_is_stale() {
        // Measured after a container was recreated: the old hostname, a pid that
        // cannot exist here, and Chrome refusing to start.
        assert!(lock_is_stale("7d167a919da1-361937", "0f5fe2a9b582", |_| {
            true
        }));
    }

    #[test]
    fn a_lock_from_a_dead_pid_on_this_machine_is_stale() {
        assert!(lock_is_stale("box-4242", "box", |pid| pid != 4242));
    }

    #[test]
    fn a_live_chrome_keeps_its_lock() {
        // Taking the lock from a running Chrome would let two of them corrupt the
        // profile, which is worse than not starting.
        assert!(!lock_is_stale("box-4242", "box", |pid| pid == 4242));
    }

    #[test]
    fn a_lock_that_is_not_a_host_and_a_pid_is_left_alone() {
        assert!(!lock_is_stale("nonsense", "box", |_| false));
    }
}

/// Launch a browser on an X11 display (e.g. `:90` served by Xvnc).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppEntry {
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub bin: &'static str,
}
const APP_ALLOWLIST: &[AppEntry] = &[
    AppEntry {
        id: "chromium",
        name: "Chromium",
        category: "browser",
        bin: "chromium",
    },
    AppEntry {
        id: "chromium-browser",
        name: "Chromium Browser",
        category: "browser",
        bin: "chromium-browser",
    },
    AppEntry {
        id: "google-chrome",
        name: "Google Chrome",
        category: "browser",
        bin: "google-chrome",
    },
    AppEntry {
        id: "firefox",
        name: "Firefox",
        category: "browser",
        bin: "firefox",
    },
    AppEntry {
        id: "firefox-esr",
        name: "Firefox ESR",
        category: "browser",
        bin: "firefox-esr",
    },
    AppEntry {
        id: "brave-browser",
        name: "Brave Browser",
        category: "browser",
        bin: "brave-browser",
    },
    AppEntry {
        id: "foot",
        name: "Foot",
        category: "terminal",
        bin: "foot",
    },
    AppEntry {
        id: "alacritty",
        name: "Alacritty",
        category: "terminal",
        bin: "alacritty",
    },
    AppEntry {
        id: "kitty",
        name: "Kitty",
        category: "terminal",
        bin: "kitty",
    },
    AppEntry {
        id: "xterm",
        name: "XTerm",
        category: "terminal",
        bin: "xterm",
    },
    AppEntry {
        id: "xfce4-terminal",
        name: "XFCE Terminal",
        category: "terminal",
        bin: "xfce4-terminal",
    },
    AppEntry {
        id: "gnome-terminal",
        name: "GNOME Terminal",
        category: "terminal",
        bin: "gnome-terminal",
    },
    AppEntry {
        id: "thunar",
        name: "Thunar",
        category: "files",
        bin: "thunar",
    },
    AppEntry {
        id: "pcmanfm",
        name: "PCManFM",
        category: "files",
        bin: "pcmanfm",
    },
    AppEntry {
        id: "nautilus",
        name: "Nautilus",
        category: "files",
        bin: "nautilus",
    },
    AppEntry {
        id: "dolphin",
        name: "Dolphin",
        category: "files",
        bin: "dolphin",
    },
    AppEntry {
        id: "mousepad",
        name: "Mousepad",
        category: "editor",
        bin: "mousepad",
    },
    AppEntry {
        id: "gedit",
        name: "gedit",
        category: "editor",
        bin: "gedit",
    },
    AppEntry {
        id: "kate",
        name: "Kate",
        category: "editor",
        bin: "kate",
    },
    AppEntry {
        id: "code",
        name: "VS Code",
        category: "editor",
        bin: "code",
    },
    AppEntry {
        id: "gimp",
        name: "GIMP",
        category: "editor",
        bin: "gimp",
    },
];
fn bin_in_path(bin: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let c = dir.join(bin);
        if c.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(m) = c.metadata() {
                    if m.permissions().mode() & 0o111 != 0 {
                        return Some(c);
                    }
                }
            }
            #[cfg(not(unix))]
            return Some(c);
        }
    }
    None
}
pub fn installed_apps() -> Vec<AppEntry> {
    APP_ALLOWLIST
        .iter()
        .copied()
        .filter(|e| bin_in_path(e.bin).is_some())
        .collect()
}
pub fn launch_app(id: &str, runtime_dir: &Path, socket: &str) -> Result<(), String> {
    let entry = installed_apps()
        .into_iter()
        .find(|e| e.id == id)
        .ok_or_else(|| "app not found".to_string())?;
    let bin = bin_in_path(entry.bin).ok_or_else(|| "app not found".to_string())?;
    let log_path = runtime_dir.join(format!("app-{}.log", entry.id));
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("cannot open app log {}: {e}", log_path.display()))?;
    let log_err = log
        .try_clone()
        .map_err(|e| format!("cannot clone app log handle: {e}"))?;
    let mut cmd = Command::new(bin);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir)
        .env("WAYLAND_DISPLAY", socket)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("GDK_BACKEND", "wayland")
        .env("QT_QPA_PLATFORM", "wayland")
        .env("MOZ_ENABLE_WAYLAND", "1")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    match entry.id {
        "chromium" | "chromium-browser" | "google-chrome" | "brave-browser" => {
            cmd.args([
                "--no-sandbox",
                "--disable-dev-shm-usage",
                "--ozone-platform=wayland",
                "--enable-features=UseOzonePlatform",
            ]);
        }
        "firefox" | "firefox-esr" => {
            cmd.arg("--no-remote");
        }
        "code" => {
            cmd.arg("--ozone-platform=wayland");
        }
        _ => {}
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch {}: {e}", entry.id))
}
#[cfg(test)]
mod app_launcher_tests {
    use super::*;
    #[test]
    fn installed_apps_only_returns_allowlisted_entries() {
        for app in installed_apps() {
            assert!(APP_ALLOWLIST
                .iter()
                .any(|a| a.id == app.id && a.bin == app.bin));
        }
    }
    #[test]
    fn launch_app_rejects_unknown_id() {
        let err = launch_app(
            "not-an-allowlisted-app;id",
            &std::env::temp_dir(),
            "wayland-0",
        )
        .unwrap_err();
        assert_eq!(err, "app not found");
    }
}
