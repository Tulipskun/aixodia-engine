//! The operator's gateway choice as `gateway.json` holds it: mode parsing,
//! the public-address flag the auth guard reads, and the published-URL file.
//! Split out of the tunnel keeper so configuration and process lifecycle
//! are separate files.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether a tunnel is up right now.
///
/// The guard uses this to tell an operator on the machine's own network from a
/// stranger on the internet: a bare GitHub login is a fine name to type on a
/// LAN, but a public login proves nothing once the engine is reachable from
/// anywhere. A signed session or a real GitHub token is required then.
static PUBLIC: AtomicBool = AtomicBool::new(false);

pub fn is_public() -> bool {
    PUBLIC.load(Ordering::Relaxed)
}

pub(crate) fn set_public(up: bool) {
    PUBLIC.store(up, Ordering::SeqCst);
}

/// The file `aixodia gateway` writes the operator's choice into.
pub const CONFIG_FILE: &str = "gateway.json";

/// The public address this engine last learned from cloudflared. Written here
/// so `aixodia start` and `aixodia publish` can announce the same address the
/// running keeper is using without talking to it.
pub const URL_FILE: &str = "gateway.url";

/// The cloudflared pid, recorded so the next process image can end a tunnel
/// that an `execve` update left running.
pub const PID_FILE: &str = "cloudflared.pid";

/// Which kind of address the engine publishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// The LAN address only; cloudflared does not run.
    Lan,
    /// An account-less tunnel with a fresh `trycloudflare.com` hostname.
    Quick,
    /// A tunnel the operator created in Cloudflare, under their own hostname.
    Named { token: String, hostname: String },
}

impl Mode {
    /// A short name for logs and the launcher's report.
    pub fn label(&self) -> &'static str {
        match self {
            Mode::Lan => "lan",
            Mode::Quick => "quick",
            Mode::Named { .. } => "named",
        }
    }

    pub(crate) fn is_tunnel(&self) -> bool {
        !matches!(self, Mode::Lan)
    }
}

/// The operator's choice, as `gateway.json` holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub mode: Mode,
}

impl Config {
    /// The configured mode, or LAN when there is no file or no answer in it.
    ///
    /// A missing file is a LAN install, which is what every install was before
    /// the command existed. A file that cannot be understood is also a LAN
    /// install, with a warning: an engine that refuses to boot because a
    /// gateway choice is malformed would be harder to fix than one that still
    /// answers on the network it is on.
    pub fn load() -> Config {
        let path = config_path();
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Config::lan(),
            Err(err) => {
                tracing::warn!("gateway: cannot read {}: {err}", path.display());
                return Config::lan();
            }
        };
        match Config::from_json(&raw) {
            Ok(config) => config,
            Err(err) => {
                // An operator who configured a tunnel and gets a silently
                // LAN engine has been downgraded without a say; keep the LAN
                // fallback (the engine must still answer) but at error level.
                tracing::error!("gateway: ignoring {}: {err}", path.display());
                Config::lan()
            }
        }
    }

    pub fn lan() -> Config {
        Config { mode: Mode::Lan }
    }

    /// Parses the one object the launcher writes.
    pub fn from_json(raw: &str) -> Result<Config, String> {
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|err| format!("not JSON: {err}"))?;
        let mode = value
            .get("mode")
            .and_then(|mode| mode.as_str())
            .unwrap_or_default();
        let mode = match mode {
            "" | "lan" => Mode::Lan,
            "quick" => Mode::Quick,
            "named" => {
                let token = value
                    .get("token")
                    .and_then(|token| token.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if token.is_empty() {
                    return Err("a named tunnel needs a token".into());
                }
                let hostname = value
                    .get("hostname")
                    .and_then(|host| host.as_str())
                    .unwrap_or_default();
                let hostname = normalize_hostname(hostname)?;
                Mode::Named { token, hostname }
            }
            other => return Err(format!("unknown mode '{other}'")),
        };
        Ok(Config { mode })
    }
}

/// A hostname a tunnel could actually serve, without a scheme or a path.
pub(crate) fn normalize_hostname(raw: &str) -> Result<String, String> {
    let host = raw.trim().trim_end_matches('/');
    let host = host
        .strip_prefix("https://")
        .or_else(|| host.strip_prefix("http://"))
        .unwrap_or(host)
        .trim_end_matches('/');
    if host.is_empty() {
        return Err("a named tunnel needs a hostname".into());
    }
    if host.contains('/') || host.contains(':') || host.contains(char::is_whitespace) {
        return Err(format!("'{host}' is not a hostname"));
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return Err(format!("'{host}' is not a hostname"));
    }
    Ok(host.to_ascii_lowercase())
}

pub fn config_path() -> PathBuf {
    aixodia_state::path(CONFIG_FILE)
}

pub fn url_path() -> PathBuf {
    aixodia_state::path(URL_FILE)
}

pub(crate) fn pid_path() -> PathBuf {
    aixodia_state::path(PID_FILE)
}

/// The address last learned from a tunnel, if there is one on disk.
///
/// This is what a second `aixodia start` and `aixodia publish` announce. An
/// engine that has never run a tunnel leaves no file, and the caller falls back
/// to the LAN address.
pub fn published_base() -> Option<String> {
    let raw = std::fs::read_to_string(url_path()).ok()?;
    let base = raw.lines().next()?.trim().trim_end_matches('/').to_string();
    let usable = base.starts_with("https://") || base.starts_with("http://");
    usable.then_some(base)
}

pub(crate) fn write_url(base: &str) {
    // File first, flag second: PUBLIC is the guard's signal that bare logins
    // stop working, and it must not flip before the address is durable.
    match std::fs::write(url_path(), format!("{base}\n")) {
        Ok(()) => set_public(true),
        Err(err) => tracing::warn!("gateway: cannot write {}: {err}", url_path().display()),
    }
}

pub(crate) fn clear_url() {
    // Remove first, flag second, for the mirror-image reason: while the old
    // URL is still published the engine must still read as public.
    let path = url_path();
    if path.exists() {
        if let Err(err) = std::fs::remove_file(&path) {
            tracing::warn!("gateway: cannot remove {}: {err}", path.display());
            return;
        }
    }
    set_public(false);
}
