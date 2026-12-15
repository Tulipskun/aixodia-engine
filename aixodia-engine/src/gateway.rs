//! How this engine is reached from outside the LAN.
//!
//! A phone on the same Wi-Fi dials the machine's LAN address, and nothing here
//! runs. A phone on another network needs a public address, and Cloudflare's
//! tunnel is how this engine gets one without owning a server: either a `quick`
//! tunnel, which needs no account and gets a fresh `trycloudflare.com` name on
//! every start, or a `named` tunnel, which is the operator's own hostname and a
//! token from their Cloudflare dashboard.
//!
//! The choice lives in `gateway.json` in the state directory, written by
//! `aixodia gateway`. This module is the only thing that starts cloudflared:
//! the launcher writes the choice and signals the running engine, and the
//! keeper here (re)starts the process and republishes the address it printed.
//! That keeps one source of truth for the address — the tunnel itself — instead
//! of a launcher and an engine each believing their own copy.
//!
//! A tunnel is watched past its start: the keeper restarts cloudflared when the
//! process exits, and also when the process lives on with no working edge
//! connection. The second case is the one that strands a phone: the hostname
//! stops answering while cloudflared is still running, so a new address is
//! never published. cloudflared's own `/ready` endpoint tells the difference.
//!
//! Nothing about the engine's own guard changes: a tunnel carries the same
//! bytes to the same listener, and a caller still has to hold the owner's
//! session. A tunnel is an address, not a second way in.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use tokio::io::{AsyncBufReadExt, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::host;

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

fn set_public(up: bool) {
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

/// What cloudflared prints once it has joined an edge.
const REGISTERED_LINE: &str = "Registered tunnel connection";

/// How long cloudflared gets to print an address and register before the
/// attempt is abandoned and retried.
const READY_TIMEOUT: Duration = Duration::from_secs(45);

/// Delay before restarting a tunnel that exited on its own.
const RESTART_DELAY: Duration = Duration::from_secs(5);

/// How long a tunnel left by a previous process image gets to leave after
/// SIGTERM before it is killed outright.
const STALE_REAP_WAIT: Duration = Duration::from_millis(1500);

/// How often the keeper asks a live tunnel whether it still has an edge.
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(5);

/// How long a tunnel that was once connected may stay unready before the keeper
/// replaces it. cloudflared retries an edge on its own, so a brief drop is not
/// worth a new hostname.
const WATCHDOG_GRACE: Duration = Duration::from_secs(60);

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

    fn is_tunnel(&self) -> bool {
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
fn normalize_hostname(raw: &str) -> Result<String, String> {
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

fn pid_path() -> PathBuf {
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

fn write_url(base: &str) {
    // File first, flag second: PUBLIC is the guard's signal that bare logins
    // stop working, and it must not flip before the address is durable.
    match std::fs::write(url_path(), format!("{base}\n")) {
        Ok(()) => set_public(true),
        Err(err) => tracing::warn!("gateway: cannot write {}: {err}", url_path().display()),
    }
}

fn clear_url() {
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

/// The address the gateway has selected for discovery.
#[derive(PartialEq, Eq)]
pub enum Address {
    Starting,
    Lan,
    Tunnel(String),
}

impl Address {
    fn use_lan(&mut self) -> bool {
        std::mem::replace(self, Self::Lan) != Self::Lan
    }
}

/// Starts the keeper that owns cloudflared and reports its address events.
pub fn start(cancel: CancellationToken) -> watch::Receiver<Address> {
    clear_url();
    let (tx, rx) = watch::channel(Address::Starting);
    tokio::spawn(keep(tx, cancel));
    rx
}

/// Waits for the keeper to choose LAN or bring the first tunnel up.
pub async fn await_first(base: &mut watch::Receiver<Address>) -> bool {
    tokio::time::timeout(READY_TIMEOUT, base.changed())
        .await
        .is_ok_and(|result| result.is_ok())
}

/// Owns the tunnel for the life of the engine.
///
/// Each pass reads the config again, so an `aixodia gateway` change followed by
/// SIGHUP picks the new mode without restarting the engine. A mode of LAN sends
/// the LAN address and waits; a tunnel mode starts cloudflared, announces what it
/// printed, and restarts it when it exits.
async fn keep(base: watch::Sender<Address>, cancel: CancellationToken) {
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
    // The reap sleeps while it waits for the old tunnel to die; keep that off
    // the async worker.
    let pidfile = pid_path();
    if let Ok(Some(pid)) = tokio::task::spawn_blocking(move || reap_stale_tunnel(&pidfile)).await {
        tracing::info!("gateway: ended cloudflared {pid} left by the previous image");
    }

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let config = Config::load();
        if !config.mode.is_tunnel() {
            clear_url();
            base.send_if_modified(Address::use_lan);
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = wait_hup(&mut hup) => continue,
            }
        }

        // A configured tunnel makes this engine public even before cloudflared
        // prints an address: from here on a bare login is no longer accepted.
        set_public(true);
        match start_tunnel(&cloudflared_path(), &config.mode, cancel.clone()).await {
            Ok(tunnel) => {
                let url = tunnel.url().to_string();
                record_pid(tunnel.pid);
                write_url(&url);
                tracing::info!("gateway: {} tunnel reachable at {url}", config.mode.label());
                let _ = base.send(Address::Tunnel(url));
                let reloaded = tokio::select! {
                    _ = cancel.cancelled() => false,
                    _ = wait_hup(&mut hup) => true,
                    _ = tunnel.done() => {
                        tracing::warn!("gateway: cloudflared exited; restarting");
                        false
                    }
                    unhealthy = stale_edge(&tunnel) => {
                        tracing::warn!("gateway: cloudflared lost its edge connection ({unhealthy}); restarting");
                        false
                    }
                };
                shutdown(&tunnel).await;
                clear_url();
                if cancel.is_cancelled() {
                    break;
                }
                if reloaded {
                    continue;
                }
            }
            Err(err) => {
                tracing::warn!("gateway: {err}");
                // Repeated tunnel failures while on LAN do not change the
                // address, so they must not repeatedly wake the publisher.
                base.send_if_modified(Address::use_lan);
                if !retry_after(&cancel, &mut hup).await {
                    break;
                }
            }
        }
    }

    clear_url();
}

/// The cloudflared binary, from the environment when a test or an unusual
/// install names one, otherwise the one on PATH.
fn cloudflared_path() -> PathBuf {
    std::env::var_os("AIXODIA_CLOUDFLARED")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cloudflared"))
}

async fn wait_hup(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            // A closed signal stream never means "reload now"; staying pending
            // keeps the caller from spinning on it.
            if signal.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

/// Waits before another tunnel attempt, ending instead when the engine is
/// stopping. A reload wakes it early so a corrected config is tried at once.
async fn retry_after(
    cancel: &CancellationToken,
    hup: &mut Option<tokio::signal::unix::Signal>,
) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(RESTART_DELAY) => true,
        _ = wait_hup(hup) => true,
    }
}

/// One running cloudflared.
struct Tunnel {
    url: String,
    /// The cloudflared process. Recorded so the next process image can end a
    /// tunnel that an `execve` update left running.
    pid: Option<u32>,
    /// The loopback port cloudflared serves its `/ready` status on. Learned
    /// from the process output, which can arrive after the tunnel registers.
    metrics: watch::Receiver<Option<u16>>,
    done: watch::Receiver<bool>,
    kill: watch::Sender<bool>,
}

impl Tunnel {
    fn url(&self) -> &str {
        &self.url
    }

    #[cfg(test)]
    fn alive(&self) -> bool {
        !*self.done.borrow()
    }

    /// Resolves once cloudflared has exited.
    async fn done(&self) {
        let mut done = self.done.clone();
        let _ = done.changed().await;
    }

    fn kill(&self) {
        let _ = self.kill.send(true);
    }
}

/// Ends the child and waits a moment for it to leave, so a reload does not
/// stack a second cloudflared on the first.
async fn shutdown(tunnel: &Tunnel) {
    tunnel.kill();
    let mut done = tunnel.done.clone();
    let _ = tokio::time::timeout(Duration::from_secs(3), done.changed()).await;
}

/// Starts one cloudflared and waits until it has both an address and a live
/// edge connection.
async fn start_tunnel(
    path: &Path,
    mode: &Mode,
    cancel: CancellationToken,
) -> anyhow::Result<Tunnel> {
    let (mut command, expected) = tunnel_command(path, mode)?;
    let mut child = command
        .spawn()
        .map_err(|err| anyhow!("cannot run {}: {err}", path.display()))?;
    let pid = child.id();
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("cloudflared: no stderr pipe"))?;

    let (ready_tx, ready_rx) = oneshot::channel::<String>();
    let (metrics_tx, metrics_rx) = watch::channel::<Option<u16>>(None);
    tokio::spawn(read_stderr(stderr, expected, ready_tx, metrics_tx));

    let (done_tx, done_rx) = watch::channel(false);
    let (kill_tx, kill_rx) = watch::channel(false);
    tokio::spawn(await_exit(child, kill_rx, done_tx));

    let mut done_wait = done_rx.clone();
    let url = tokio::select! {
        biased;
        ready = ready_rx => ready.ok(),
        _ = done_wait.changed() => None,
        _ = tokio::time::sleep(READY_TIMEOUT) => {
            let _ = kill_tx.send(true);
            return Err(anyhow!("timed out waiting for the tunnel to register"));
        }
        _ = cancel.cancelled() => {
            let _ = kill_tx.send(true);
            return Err(anyhow!("cloudflared was cancelled"));
        }
    };
    let Some(url) = url else {
        let _ = kill_tx.send(true);
        return Err(anyhow!(
            "cloudflared exited before the tunnel registered; is cloudflared installed?"
        ));
    };

    Ok(Tunnel {
        url,
        pid,
        metrics: metrics_rx,
        done: done_rx,
        kill: kill_tx,
    })
}

/// The cloudflared invocation for a mode, and the address it should be trusted
/// for: a named tunnel's hostname is configured, a quick one's is generated and
/// has to be read back off stderr.
fn tunnel_command(
    path: &Path,
    mode: &Mode,
) -> anyhow::Result<(tokio::process::Command, Option<String>)> {
    let mut command = tokio::process::Command::new(path);
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let expected = match mode {
        Mode::Lan => return Err(anyhow!("the LAN mode has no tunnel")),
        Mode::Quick => {
            let target = format!("http://127.0.0.1:{}", host::PORT);
            command.args([
                "tunnel",
                "--no-autoupdate",
                "--metrics",
                "127.0.0.1:0",
                "--url",
                &target,
            ]);
            None
        }
        Mode::Named { token, hostname } => {
            if token.trim().is_empty() {
                return Err(anyhow!("a named tunnel needs a token"));
            }
            command
                .args([
                    "tunnel",
                    "--no-autoupdate",
                    "--metrics",
                    "127.0.0.1:0",
                    "run",
                ])
                .env("TUNNEL_TOKEN", token);
            Some(format!("https://{hostname}"))
        }
    };
    Ok((command, expected))
}

/// Watches cloudflared's stderr for as long as it runs: the address it
/// generated, the metrics port, and the line that says the edge is registered.
async fn read_stderr(
    stderr: tokio::process::ChildStderr,
    expected: Option<String>,
    ready: oneshot::Sender<String>,
    metrics: watch::Sender<Option<u16>>,
) {
    let mut lines = BufReader::with_capacity(64 * 1024, stderr).lines();
    let mut printed: Option<String> = None;
    let mut ready = Some(ready);
    while let Ok(Some(line)) = lines.next_line().await {
        if printed.is_none() {
            printed = quick_url(&line);
        }
        if let Some(port) = metrics_port(&line) {
            let _ = metrics.send(Some(port));
        }
        if !line.contains(REGISTERED_LINE) {
            continue;
        }
        let url = match &printed {
            // A named tunnel's address is configured, not printed; a quick
            // tunnel's address is the one cloudflared just generated.
            Some(_) if expected.is_none() => printed.clone(),
            _ => expected.clone(),
        };
        if let (Some(url), Some(tx)) = (url, ready.take()) {
            let _ = tx.send(url);
        }
    }
}

/// Waits for cloudflared to exit, either on its own or because `kill` was set,
/// and says so once it has, so the caller can tell "gone" from "never started".
async fn await_exit(
    mut child: tokio::process::Child,
    mut kill: watch::Receiver<bool>,
    done: watch::Sender<bool>,
) {
    tokio::select! {
        _ = child.wait() => {}
        _ = kill.changed() => {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
    let _ = done.send(true);
}

/// Resolves when the tunnel process is alive but has had no working edge for
/// longer than `WATCHDOG_GRACE`.
///
/// cloudflared itself keeps retrying an edge, so a short outage heals without a
/// new hostname. Only a sustained loss justifies a restart: the address cannot
/// recover, and the phone needs a new one published.
async fn stale_edge(tunnel: &Tunnel) -> &'static str {
    stale_edge_within(tunnel, WATCHDOG_GRACE, WATCHDOG_INTERVAL).await
}

/// [`stale_edge`] with an explicit grace and poll interval, so a test can watch
/// the whole decision in milliseconds instead of a minute.
async fn stale_edge_within(tunnel: &Tunnel, grace: Duration, interval: Duration) -> &'static str {
    let mut metrics = tunnel.metrics.clone();
    // The metrics line can print before or after registration, so wait for it
    // instead of giving up on a port that has not been announced yet.
    let port = loop {
        if let Some(port) = *metrics.borrow_and_update() {
            break port;
        }
        if metrics.changed().await.is_err() {
            // The reporter stopped without naming a port (the process is gone);
            // the `done` arm handles that, so park here rather than restart on
            // a port nobody can probe.
            return std::future::pending().await;
        }
    };
    let mut unhealthy_since: Option<Instant> = None;
    loop {
        if tunnel_ready(port).await {
            unhealthy_since = None;
        } else {
            let since = *unhealthy_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= grace {
                return "no edge for over a minute";
            }
        }
        tokio::time::sleep(interval).await;
    }
}

/// A minimal HTTP/1.1 GET against cloudflared's loopback `/ready` endpoint.
///
/// A 200 means an edge connection is live. Anything else — a 503 body, a
/// refused connect, a timeout — means the tunnel is not carrying this engine.
async fn tunnel_ready(port: u16) -> bool {
    let connect = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port));
    let Ok(Ok(mut stream)) = tokio::time::timeout(Duration::from_secs(2), connect).await else {
        return false;
    };
    let request = b"GET /ready HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    if tokio::time::timeout(Duration::from_secs(2), stream.write_all(request))
        .await
        .is_err()
    {
        return false;
    }
    let mut response = Vec::new();
    let mut limited = tokio::io::AsyncReadExt::take(stream, 64 * 1024);
    let read = tokio::time::timeout(Duration::from_secs(2), limited.read_to_end(&mut response));
    if read.await.is_err() {
        return false;
    }
    let status = String::from_utf8_lossy(&response);
    status
        .lines()
        .next()
        .is_some_and(|line| line.split_whitespace().nth(1) == Some("200"))
}

/// The loopback port cloudflared says it serves `/ready` on, if this line says.
///
/// cloudflared prints `Starting metrics server on 127.0.0.1:32889/metrics`. The
/// keeper asks that port whether the tunnel still has an edge connection, which
/// catches a process that lives on after its connection is gone.
fn metrics_port(line: &str) -> Option<u16> {
    let rest = line.split_once("Starting metrics server on")?.1.trim();
    let address = rest.split(&['/', ' '][..]).next()?.trim();
    let (_, port) = address.rsplit_once(':')?;
    port.parse().ok()
}

/// The `trycloudflare.com` address in one line of cloudflared output.
///
/// The line is drawn inside a box (`|  https://…  |`), so the token is taken
/// whole and stripped of the punctuation cloudflared adds around it.
fn quick_url(line: &str) -> Option<String> {
    line.split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| {
                !c.is_ascii_alphanumeric() && c != ':' && c != '/' && c != '.' && c != '-'
            })
        })
        .find(|word| word.starts_with("https://") && word.ends_with(".trycloudflare.com"))
        .map(str::to_string)
}

/// Whether `pid` is a cloudflared tunnel this engine started. A zombie has an
/// empty command line and a recycled pid names whatever took its place, so both
/// read false. Every argument is matched rather than only the first so that a
/// `#!/bin/sh` stand-in in a test reads as the binary it is named for.
fn is_stale_tunnel(pid: u32) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let argv: Vec<String> = raw
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    let base = |arg: &str| {
        Path::new(arg)
            .file_name()
            .map(|name| name == "cloudflared")
            .unwrap_or(false)
    };
    // argv[0] is the binary (or, for a shell stand-in, argv[1] is), and the
    // tunnel verb plus a run mode must be present: an unrelated process that
    // merely mentions both words is not ours to kill.
    let is_cloudflared = argv.first().is_some_and(|arg| base(arg))
        || (argv.len() > 1
            && matches!(
                Path::new(&argv[0]).file_name().and_then(|n| n.to_str()),
                Some("sh" | "bash" | "dash")
            )
            && base(&argv[1]));
    is_cloudflared
        && argv.iter().any(|arg| arg == "tunnel")
        && argv.iter().any(|arg| arg == "run" || arg == "--url")
}

fn recorded_pid(pidfile: &Path) -> Option<u32> {
    std::fs::read_to_string(pidfile).ok()?.trim().parse().ok()
}

fn signal(pid: u32, sig: i32) {
    unsafe {
        libc::kill(pid as libc::pid_t, sig);
    }
}

/// Ends the cloudflared a previous process image left behind, so neither an
/// `execve` handover nor a crash can keep a tunnel whose address nobody
/// publishes any more.
fn reap_stale_tunnel(pidfile: &Path) -> Option<u32> {
    let pid = recorded_pid(pidfile)?;
    if pid <= 1 || pid == std::process::id() || !is_stale_tunnel(pid) {
        return None;
    }
    signal(pid, libc::SIGTERM);
    let deadline = Instant::now() + STALE_REAP_WAIT;
    while is_stale_tunnel(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if is_stale_tunnel(pid) {
        signal(pid, libc::SIGKILL);
    }
    // Take the exit so the dead tunnel does not sit as a zombie: after a
    // handover it is a child of this same pid.
    unsafe {
        libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG);
    }
    let _ = std::fs::remove_file(pidfile);
    Some(pid)
}

fn record_pid(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    if let Some(dir) = pid_path().parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(err) = std::fs::write(pid_path(), format!("{pid}\n")) {
        tracing::warn!("gateway: cannot record cloudflared pid: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_cloudflared(script: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cloudflared");
        std::fs::write(&path, format!("#!/bin/sh\n{script}")).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        (dir, path)
    }

    #[test]
    fn the_three_modes_are_read_from_the_file_the_launcher_writes() {
        assert_eq!(
            Config::from_json(r#"{"mode":"lan"}"#).unwrap().mode,
            Mode::Lan
        );
        assert_eq!(
            Config::from_json(r#"{"mode":"quick"}"#).unwrap().mode,
            Mode::Quick
        );
        assert_eq!(
            Config::from_json(r#"{"mode":"named","token":"tok","hostname":"engine.example.com"}"#)
                .unwrap()
                .mode,
            Mode::Named {
                token: "tok".into(),
                hostname: "engine.example.com".into()
            }
        );
        assert_eq!(
            Config::from_json("{}").unwrap().mode,
            Mode::Lan,
            "an empty object is the LAN install it has always been"
        );
    }

    #[test]
    fn a_named_tunnel_refuses_a_configuration_it_could_not_dial() {
        assert!(Config::from_json(r#"{"mode":"named","hostname":"x"}"#).is_err());
        assert!(Config::from_json(r#"{"mode":"named","token":"tok"}"#).is_err());
        assert!(
            Config::from_json(r#"{"mode":"named","token":"t","hostname":"bad/path"}"#).is_err()
        );
        assert!(Config::from_json(r#"{"mode":"unknown"}"#).is_err());
    }

    #[test]
    fn a_hostname_may_arrive_as_a_url_and_is_stored_bare() {
        assert_eq!(
            normalize_hostname("https://Engine.Example.com/").unwrap(),
            "engine.example.com"
        );
        assert_eq!(
            normalize_hostname(" engine.example.com ").unwrap(),
            "engine.example.com"
        );
    }

    #[test]
    fn the_quick_tunnel_address_is_read_from_the_box_cloudflared_draws() {
        let line = "2026-12-09T09:05:59Z INF |  https://replacement-sociology-muscles-cash.trycloudflare.com                              |";
        assert_eq!(
            quick_url(line).as_deref(),
            Some("https://replacement-sociology-muscles-cash.trycloudflare.com")
        );
        assert_eq!(
            quick_url("INF Registered tunnel connection connIndex=0"),
            None
        );
        assert_eq!(
            quick_url("INF https://example.com is not a quick tunnel"),
            None
        );
    }

    #[tokio::test]
    async fn a_quick_tunnel_announces_the_address_cloudflared_printed() {
        let (_dir, path) = fake_cloudflared(
            "echo 'INF |  https://unit-test-words.trycloudflare.com  |' >&2\n\
             echo 'INF Registered tunnel connection connIndex=0' >&2\n\
             sleep 30\n",
        );
        let cancel = CancellationToken::new();
        let tunnel = start_tunnel(&path, &Mode::Quick, cancel)
            .await
            .expect("a quick tunnel");
        assert_eq!(tunnel.url(), "https://unit-test-words.trycloudflare.com");
        assert!(tunnel.alive());
        tunnel.kill();
    }

    #[tokio::test]
    async fn a_named_tunnel_waits_for_registration_and_uses_its_hostname() {
        let (_dir, path) = fake_cloudflared(
            "[ \"$TUNNEL_TOKEN\" = tok ] || exit 3\n\
             echo 'INF |  https://ignored.trycloudflare.com  |' >&2\n\
             sleep 0.2\n\
             echo 'INF Registered tunnel connection connIndex=0' >&2\n\
             sleep 30\n",
        );
        let cancel = CancellationToken::new();
        let mode = Mode::Named {
            token: "tok".into(),
            hostname: "engine.example.com".into(),
        };
        let tunnel = start_tunnel(&path, &mode, cancel)
            .await
            .expect("a named tunnel");
        assert_eq!(
            tunnel.url(),
            "https://engine.example.com",
            "the configured hostname wins over anything printed"
        );
        assert!(tunnel.alive());
        tunnel.kill();
    }

    #[tokio::test]
    async fn a_tunnel_that_exits_before_registering_is_an_error() {
        let (_dir, path) = fake_cloudflared(
            "echo 'ERR no more connections active and exiting' >&2\n\
             exit 1\n",
        );
        let cancel = CancellationToken::new();
        assert!(start_tunnel(&path, &Mode::Quick, cancel).await.is_err());
    }

    #[tokio::test]
    async fn a_tunnel_that_keeps_failing_ready_becomes_stale_after_the_grace() {
        // A port nobody listens on is the shape of a live process with no edge.
        let closed = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port();
        let (kill_tx, _kill_rx) = watch::channel(false);
        let (metrics_tx, metrics_rx) = watch::channel(Some(closed));
        let (_done_tx, done_rx) = watch::channel(false);
        let tunnel = Tunnel {
            url: "https://gone.trycloudflare.com".to_string(),
            pid: None,
            metrics: metrics_rx,
            done: done_rx,
            kill: kill_tx,
        };
        let verdict = stale_edge_within(
            &tunnel,
            Duration::from_millis(120),
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(verdict, "no edge for over a minute");
        drop(metrics_tx);
    }

    #[tokio::test]
    async fn a_tunnel_with_a_live_edge_is_not_restarted() {
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let serve = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        });
        let (kill_tx, _kill_rx) = watch::channel(false);
        let (_metrics_tx, metrics_rx) = watch::channel(Some(port));
        let (_done_tx, done_rx) = watch::channel(false);
        let tunnel = Tunnel {
            url: "https://live.trycloudflare.com".to_string(),
            pid: None,
            metrics: metrics_rx,
            done: done_rx,
            kill: kill_tx,
        };
        let watched = stale_edge_within(
            &tunnel,
            Duration::from_millis(60),
            Duration::from_millis(15),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), watched)
                .await
                .is_err(),
            "a healthy edge must never trigger a restart"
        );
        serve.abort();
    }

    #[test]
    fn the_metrics_port_is_read_from_the_line_cloudflared_prints() {
        assert_eq!(
            metrics_port("INF Starting metrics server on 127.0.0.1:32889/metrics"),
            Some(32889)
        );
        assert_eq!(
            metrics_port("INF Starting metrics server on [::1]:45000/metrics"),
            Some(45000)
        );
        assert_eq!(metrics_port("INF Registered tunnel connection"), None);
        assert_eq!(metrics_port("Starting metrics server on nonsense"), None);
    }

    #[tokio::test]
    async fn a_live_ready_endpoint_reads_healthy_and_a_dead_one_does_not() {
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind a stand-in");
        let port = listener.local_addr().expect("addr").port();
        let serve = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        });
        assert!(tunnel_ready(port).await);
        assert!(tunnel_ready(port).await);
        serve.abort();

        // Nothing listens on a closed port, so `/ready` must not read healthy.
        let closed = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port();
        assert!(!tunnel_ready(closed).await);
    }

    #[test]
    fn a_pidfile_naming_anything_else_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pidfile = dir.path().join(PID_FILE);

        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        std::fs::write(&pidfile, format!("{}\n", other.id())).expect("record the pid");
        assert_eq!(
            reap_stale_tunnel(&pidfile),
            None,
            "a pid recycled onto an unrelated process must never be signalled"
        );
        let _ = other.kill();
        let _ = other.wait();

        std::fs::write(&pidfile, "not a pid\n").expect("write garbage");
        assert_eq!(reap_stale_tunnel(&pidfile), None, "garbage is not a pid");
        assert_eq!(
            reap_stale_tunnel(&dir.path().join("absent.pid")),
            None,
            "a first boot has nothing to reap"
        );
    }
}
