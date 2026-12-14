//! Updates and in-place restart.
//!
//! This lets a running engine replace its own binary and restart without ending
//! the host session. The swap is always `execve`, so the pid never changes:
//! only the image behind it is replaced.
//!
//! * [`latest`] compares the published release asset against the running
//!   executable and reports whether they differ.
//! * [`install`] downloads the published asset, verifies it by sha256 against
//!   the running copy, and swaps it into place.
//! * [`apply`] installs and, when the binary changed, replaces this process
//!   with it: same pid and arguments, with application configuration variables
//!   removed from the inherited environment.
//! * [`notify_update`] makes `kill -USR1 <pid>` mean "install the published build
//!   and continue as it"; the signal is the whole handshake, so no inbound port
//!   has to be this engine's.
//!
//! Nothing checks the release page on its own. An engine installs a new build
//! when an operator asks for one, because the swap replaces the running process
//! and anything talking to it at that moment — a terminal asking for its
//! ticket, a chat mid-turn — sees the engine disappear. The signal is the only
//! trigger.
//!
//! Every install is gated on the engine being idle: a chat in flight never gets
//! its process replaced underneath it. A request that arrives mid-chat is
//! queued with [`mark_pending`] and applied as soon as the engine goes idle, so
//! one `aixodia update` is enough.
//!
//! On Linux the running bytes are always read from `/proc/self/exe`, which
//! stays bound to the inode that was loaded even after `install.sh` renames a
//! new binary over the path. [`running_image`] deliberately does not use
//! `std::env::current_exe`: it would report the path of the *new* binary and
//! [`install`] would then conclude the published build is already running.

use std::ffi::CString;
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The published release this engine tracks.
pub const RELEASE_URL: &str =
    "https://api.github.com/repos/Tulipskun/aixodia-engine/releases/tags/engine-latest";

/// The binary that is swapped in place.
pub const TARGET_PATH: &str = "/usr/local/bin/aixodia-engine";

/// `User-Agent` sent to GitHub and to the asset host.
pub const USER_AGENT: &str = "aixodia-engine/1.0";

/// Errors from the self-update path.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("github release: {0}")]
    ReleaseStatus(String),
    #[error("asset {0} not found")]
    AssetNotFound(String),
    #[error("download: {0}")]
    DownloadStatus(String),
    #[error("cannot locate the running executable")]
    NoRunningImage,
    #[error("{operation} failed: {message}")]
    Io { operation: String, message: String },
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// The one release asset the engine publishes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Release {
    pub url: String,
    pub updated_at: String,
    pub size: i64,
    /// GitHub's `sha256:…` for the asset, empty when the release predates it.
    pub digest: String,
}

impl fmt::Display for Release {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (published {})", self.url, self.updated_at)
    }
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "browser_download_url")]
    url: String,
    #[serde(default, rename = "updated_at")]
    updated_at: String,
    #[serde(default)]
    size: i64,
    #[serde(default)]
    digest: String,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    #[serde(default)]
    assets: Vec<GhAsset>,
}

/// The asset name this host downloads, chosen from the architecture Go's
/// `runtime.GOARCH` reports.
pub fn asset_name() -> String {
    match std::env::consts::ARCH {
        "aarch64" => "aixodia-engine-linux-arm64",
        _ => "aixodia-engine-linux-amd64",
    }
    .to_string()
}

/// Finds the published release asset for this host.
pub async fn latest() -> Result<Release> {
    let response = aixodia_net::client_builder()
        .build()
        .expect("http client")
        .get(RELEASE_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await?;

    let status = response.status();
    if status != reqwest::StatusCode::OK {
        return Err(Error::ReleaseStatus(status.to_string()));
    }
    let release: GhRelease = response.json().await?;

    let name = asset_name();
    release
        .assets
        .into_iter()
        .find(|asset| asset.name == name)
        .map(|asset| Release {
            url: asset.url,
            updated_at: asset.updated_at,
            size: asset.size,
            digest: asset.digest,
        })
        .ok_or_else(|| Error::AssetNotFound(name))
}

/// The hex sha256 of the bytes at `path`.
pub fn sha256_file(path: &str) -> Result<String> {
    let file = fs::File::open(path).map_err(|e| Error::Io {
        operation: format!("open {path}"),
        message: e.to_string(),
    })?;
    let mut reader = io::BufReader::new(file);
    let mut hasher = Sha256::new();
    io::copy(&mut reader, &mut hasher).map_err(|e| Error::Io {
        operation: format!("hash {path}"),
        message: e.to_string(),
    })?;
    Ok(hex::encode(hasher.finalize()))
}

/// The path to the bytes this process is actually executing. On Linux that is
/// `/proc/self/exe`; elsewhere the executable the process started from.
pub fn running_image() -> String {
    if cfg!(target_os = "linux") {
        return "/proc/self/exe".to_string();
    }
    std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_string))
        .unwrap_or_default()
}

/// The sha256 of the running image, or an error when it cannot be located.
pub fn current_sha256() -> Result<String> {
    let image = running_image();
    if image.is_empty() {
        return Err(Error::NoRunningImage);
    }
    sha256_file(&image)
}

/// Where the last applied release is remembered.
pub fn state_path() -> PathBuf {
    aixodia_state::path("selfupdate.state")
}

/// The `updated_at` of the release this engine last applied, empty when none.
pub fn read_state() -> String {
    fs::read_to_string(state_path())
        .map(|raw| raw.trim().to_string())
        .unwrap_or_default()
}

/// Records the release that is now installed, so the next check does not
/// download it again.
fn write_state(value: &str) {
    let path = state_path();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(&path, format!("{value}\n"));
}

/// Whether the published asset differs from the running copy. The asset's
/// `updated_at` is the change signal, and the asset's own sha256 is the second
/// one: a release that says it is newer than the recorded state is not proof
/// that the bytes on disk are the bytes it publishes, and a state file that
/// agrees with the release while the image differs left `aixodia update`
/// reporting "already the published build" over a binary it never replaced.
/// [`install`] confirms by sha256 of the downloaded bytes either way.
pub async fn need_update() -> Result<(bool, Release)> {
    let release = latest().await?;
    if release.updated_at.is_empty() || release.updated_at == read_state() {
        if release_matches_running(&release) {
            return Ok((false, release));
        }
        return Ok((true, release));
    }
    Ok((true, release))
}

/// Whether the running image already has the published bytes.
///
/// An empty digest means the release predates GitHub publishing one; the state
/// file is then the only evidence available and it is trusted.
fn release_matches_running(release: &Release) -> bool {
    let published = release.digest.trim().trim_start_matches("sha256:");
    if published.is_empty() {
        return true;
    }
    match current_sha256() {
        Ok(running) => running == published,
        Err(_) => true,
    }
}

/// The two halves of an update, behind one lock so a test can swap them and
/// exercise the signal path without the network or an exec of the test binary
/// over itself.
type NeedFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(bool, Release)>> + Send>>;
type ApplyFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
type NeedFn = Arc<dyn Fn() -> NeedFuture + Send + Sync>;
type ApplyFn = Arc<dyn Fn(Release, String) -> ApplyFuture + Send + Sync>;

static NEED_FN: RwLock<Option<NeedFn>> = RwLock::new(None);
static APPLY_FN: RwLock<Option<ApplyFn>> = RwLock::new(None);

/// Set when an update was requested while a chat was still running.
///
/// The signal handler cannot wait for the chat to finish, and the operator must
/// not have to send the signal a second time, so the request is remembered here
/// and [`take_pending`] hands it back once the engine reports idle. This is what
/// makes one `aixodia update` enough even during a long turn.
static PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records that an update is wanted but could not be applied yet.
pub fn mark_pending() {
    PENDING.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Returns true once if an update is queued, clearing the flag.
pub fn take_pending() -> bool {
    PENDING.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// True while an update is queued, without consuming it.
pub fn is_pending() -> bool {
    PENDING.load(std::sync::atomic::Ordering::SeqCst)
}

/// Applies an update that was queued while a chat was in flight.
///
/// The caller decides when to ask: this is not a poll of the release page, it
/// only spends a request that was already made. It returns false when nothing
/// was queued, so a caller can call it cheaply on every idle transition.
pub async fn apply_pending() -> bool {
    if !take_pending() {
        return false;
    }
    match need_update().await {
        Ok((true, release)) => {
            tracing::info!(published = %release.updated_at, "selfupdate: installing the queued build");
            match apply(release, &target_path()).await {
                Ok(()) => true,
                Err(err) => {
                    // Put the request back so a later idle moment retries it.
                    mark_pending();
                    tracing::warn!(%err, "selfupdate:");
                    false
                }
            }
        }
        Ok((false, _)) => {
            tracing::info!("selfupdate: the queued update is already installed");
            false
        }
        Err(err) => {
            mark_pending();
            tracing::warn!(%err, "selfupdate:");
            false
        }
    }
}

fn default_need() -> NeedFn {
    Arc::new(|| Box::pin(async { need_update().await }))
}

fn default_apply() -> ApplyFn {
    Arc::new(|release, target| Box::pin(async move { apply(release, &target).await }))
}

fn halves() -> (NeedFn, ApplyFn) {
    let need = NEED_FN.read().unwrap().clone().unwrap_or_else(default_need);
    let apply = APPLY_FN
        .read()
        .unwrap()
        .clone()
        .unwrap_or_else(default_apply);
    (need, apply)
}

/// Overrides the network and exec halves of an update. Only tests use this.
#[cfg(test)]
fn with_halves<R>(f: impl FnOnce(&mut Option<NeedFn>, &mut Option<ApplyFn>) -> R) -> R {
    let mut need = NEED_FN.write().unwrap();
    let mut apply = APPLY_FN.write().unwrap();
    f(&mut need, &mut apply)
}

/// The published size and digest are part of the asset metadata, and the
/// download URL is served through a CDN that can still hand back the previous
/// build after a clobber. A payload that does not match them is stale, not a
/// build to run: swapping it in would install old code and record the new
/// release as applied, so nothing would ever retry it.
fn verify_payload(release: &Release, payload: &[u8]) -> Result<()> {
    if release.size > 0 && payload.len() as i64 != release.size {
        return Err(Error::DownloadStatus(format!(
            "asset is {} bytes but the release lists {} — the download served a stale build",
            payload.len(),
            release.size
        )));
    }
    let Some(expected) = release.digest.strip_prefix("sha256:") else {
        return Ok(());
    };
    let got = hex::encode(Sha256::digest(payload));
    if !expected.eq_ignore_ascii_case(&got) {
        return Err(Error::DownloadStatus(format!(
            "asset hashes to {got} but the release lists {expected} — the download served a stale build"
        )));
    }
    Ok(())
}

/// Downloads `release` into `target` and swaps it into place, unless the
/// published bytes are the running executable's. Returns whether `target` now
/// holds a different binary.
pub async fn install(release: &Release, target: &str) -> Result<bool> {
    let response = aixodia_net::client_builder()
        .build()
        .expect("http client")
        .get(&release.url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await?;

    let status = response.status();
    if status != reqwest::StatusCode::OK {
        return Err(Error::DownloadStatus(status.to_string()));
    }

    let payload = response.bytes().await?.to_vec();
    verify_payload(release, &payload)?;
    let got = hex::encode(Sha256::digest(&payload));

    let current = current_sha256().unwrap_or_default();
    if !current.is_empty() && got == current {
        // The published build is already running; remember its timestamp so
        // the next check does not download it again. Without this the engine
        // re-downloads the whole asset every tick and `aixodia update` waits
        // for an answer that never comes.
        write_state(&release.updated_at);
        return Ok(false);
    }

    let tmp = format!("{target}.new");
    write_executable(&tmp, &payload).map_err(|e| Error::Io {
        operation: format!("write {tmp}"),
        message: e.to_string(),
    })?;
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(Error::Io {
            operation: format!("rename {tmp}"),
            message: e.to_string(),
        });
    }
    write_state(&release.updated_at);
    Ok(true)
}

/// Creates `path` with 0755 and writes `payload` into it.
pub(crate) fn write_executable(path: &str, payload: &[u8]) -> io::Result<()> {
    fs::write(path, payload)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Installs `release` and, when the binary changed, replaces this process with
/// it: same pid and arguments, while removing application configuration variables
/// from the inherited environment.
///
/// This does not return on success; the new binary takes over with this pid.
pub async fn apply(release: Release, target: &str) -> Result<()> {
    if !install(&release, target).await? {
        return Ok(());
    }
    exec_in_place(target)
}

/// The path [`apply`] swaps: the installed binary when it exists, otherwise
/// the executable this process started from.
pub fn target_path() -> String {
    if fs::metadata(TARGET_PATH)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
    {
        return TARGET_PATH.to_string();
    }
    std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_string))
        .unwrap_or_else(|| TARGET_PATH.to_string())
}

/// Whether an inherited variable is application configuration rather than an
/// operating-system setting or the Engine's one credential.
fn is_application_config_env(key: &std::ffi::OsStr) -> bool {
    let Some(key) = key.to_str() else {
        return false;
    };
    // Keep the listening descriptor and the deployment settings needed to
    // reopen the same engine state and publish to the same discovery repo.
    if matches!(
        key,
        HANDOVER_FD_ENV | "AIXODIA_STATE_DIR" | "AIXODIA_PAIR_REPO" | "AIXODIA_CLOUDFLARED"
    ) {
        return false;
    }
    key.starts_with("AIXODIA_")
        || matches!(
            key,
            "ACCESS_TEAM_DOMAIN"
                | "ACCESS_APP_AUD"
                | "ACCESS_ACCEPTED_AUDIENCES"
                | "ALLOWED_ORIGINS"
                | "ALLOWED_GITHUB_USERS"
                | "AUTH_WORKER_URL"
                | "AUTH_SYNC_SECRET"
                | "AUTH_ALLOWED_EMAILS"
                | "CF_API_TOKEN"
                | "CLOUDFLARE_API_TOKEN"
                | "GITHUB_CLIENT_ID"
                | "GITHUB_CLIENT_SECRET"
                | "GITHUB_REDIRECT_URI"
                | "HF_TOKEN"
                | "RUST_LOG"
                | "TUNNEL_TOKEN"
        )
}

/// The listening socket to hand to the next image, if the caller kept one.
///
/// An update is an `execve`, which closes every descriptor not marked to
/// survive it. A server that bound its own port would therefore have to bind
/// again afterwards, and the requests arriving in between would be refused.
/// Registering the socket here is what lets the swap happen without that gap.
static HANDOVER_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Names the descriptor the next image should adopt as its listener.
pub const HANDOVER_FD_ENV: &str = "AIXODIA_HANDOVER_LISTENER_FD";

/// Registers the listening socket an update must carry across `execve`.
#[cfg(unix)]
pub fn keep_listener_across_update(fd: std::os::unix::io::RawFd) {
    HANDOVER_FD.store(fd, std::sync::atomic::Ordering::SeqCst);
}

/// No descriptor to keep on platforms without `execve`.
#[cfg(not(unix))]
pub fn keep_listener_across_update(_fd: i32) {}

/// The status an update exits with when this host cannot swap in place.
///
/// 75 is `EX_TEMPFAIL`: "try me again", which is exactly what a launcher that
/// restarts the engine has to do. It is not a failure of the build.
pub const RESTART_EXIT_CODE: i32 = 75;

/// Whether this process is being traced by a supervisor that emulates syscalls.
///
/// `execve` is the whole of an in-place update, and a ptrace-based sandbox
/// (proot and friends) emulates a process's syscalls from the outside: replacing
/// the image underneath it leaves the tracer following a program it no longer
/// has state for, and the traced process dies with SIGSEGV before the new image
/// has said a word. The kernel is not at fault and neither is the build — the
/// swap is simply not a thing this host can do. An engine there asks to be
/// started again instead, and the launcher supplies the missing supervisor.
#[cfg(target_os = "linux")]
fn traced_by_syscall_emulator() -> bool {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return false;
    };
    let traced = status
        .lines()
        .find_map(|line| line.strip_prefix("TracerPid:"))
        .and_then(|value| value.trim().parse::<i32>().ok())
        .map(|pid| pid != 0)
        .unwrap_or(false);
    traced
}

#[cfg(not(target_os = "linux"))]
fn traced_by_syscall_emulator() -> bool {
    false
}

/// Replaces this process with the binary at `target`. The pid and arguments
/// remain stable; CF_TOKEN and standard OS environment are preserved, while
/// application configuration variables are reloaded from KV/D1 by the new image.
#[cfg(unix)]
pub fn exec_in_place(target: &str) -> Result<()> {
    use std::os::unix::ffi::OsStringExt;

    if traced_by_syscall_emulator() {
        // The bytes are already installed; only the handover is impossible.
        tracing::info!(
            "selfupdate: this host traces execve, so the new build starts as a new process"
        );
        std::process::exit(RESTART_EXIT_CODE);
    }

    let handover = HANDOVER_FD.load(std::sync::atomic::Ordering::SeqCst);
    if handover >= 0 {
        // Cleared, so it survives the exec, and told to the next image by name.
        unsafe {
            let flags = libc::fcntl(handover, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(handover, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
        }
        std::env::set_var(HANDOVER_FD_ENV, handover.to_string());
    }

    let args: Vec<CString> = std::env::args_os()
        .map(|arg| CString::new(arg.into_vec()).unwrap_or_default())
        .collect();
    let env: Vec<CString> = std::env::vars_os()
        .filter(|(key, _)| !is_application_config_env(key))
        .map(|(key, value)| {
            let mut raw = key.into_vec();
            raw.push(b'=');
            raw.extend_from_slice(&value.into_vec());
            CString::new(raw).unwrap_or_default()
        })
        .collect();
    let target = CString::new(target).map_err(|e| Error::Io {
        operation: "exec".to_string(),
        message: e.to_string(),
    })?;
    let arg_ptrs: Vec<*const libc::c_char> = args
        .iter()
        .map(|arg| arg.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    let env_ptrs: Vec<*const libc::c_char> = env
        .iter()
        .map(|var| var.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    unsafe {
        libc::execve(target.as_ptr(), arg_ptrs.as_ptr(), env_ptrs.as_ptr());
    }
    // Only reached when execve fails.
    Err(Error::Io {
        operation: "exec".to_string(),
        message: io::Error::last_os_error().to_string(),
    })
}

#[cfg(not(unix))]
pub fn exec_in_place(_target: &str) -> Result<()> {
    Err(Error::Io {
        operation: "exec".to_string(),
        message: "in-place exec is only supported on unix".to_string(),
    })
}

/// The signal a launcher sends to ask a running engine to update in place.
#[cfg(unix)]
pub const UPDATE_SIGNAL: i32 = libc::SIGUSR1;

#[cfg(not(unix))]
pub const UPDATE_SIGNAL: i32 = 0;

/// Makes `kill -USR1 <pid>` mean "install the published build and continue as
/// it". `idle` reports whether a chat is in flight; when it is, the request is
/// queued with [`mark_pending`] and applied as soon as the engine goes idle, so
/// the operator never has to send the signal twice.
///
/// The returned guard stops the handler when dropped.
#[cfg(unix)]
pub fn notify_update<F>(idle: F) -> UpdateSignalGuard
where
    F: Fn() -> bool + Send + Sync + 'static,
{
    let idle = Arc::new(idle);
    let handler = Arc::new(move || {
        tracing::info!("selfupdate: update requested on signal");
        if !idle() {
            mark_pending();
            tracing::info!(
                "selfupdate: a chat is in flight; queued and applying as soon as it ends"
            );
            return;
        }
        let (need, apply) = halves();
        let release = match block_on(need()) {
            Ok((true, release)) => release,
            Ok((false, _)) => {
                tracing::info!("selfupdate: already the published build");
                return;
            }
            Err(err) => {
                tracing::warn!(%err, "selfupdate:");
                return;
            }
        };
        tracing::info!(published = %release.updated_at, "selfupdate: installing the build");
        // On success this does not return: the new binary takes over with
        // this pid, so the session the caller holds survives.
        let target = target_path();
        if let Err(err) = block_on(apply(release, target)) {
            tracing::warn!(%err, "selfupdate:");
        } else {
            // `apply` only returns when the published bytes already match the
            // running image; a real swap execs and never comes back. Say so,
            // because the launcher reads this line to end `aixodia update`
            // without waiting for its timeout.
            tracing::info!("selfupdate: already the published build");
        }
    });
    UpdateSignalGuard::arm(handler)
}

#[cfg(not(unix))]
pub fn notify_update<F>(_idle: F) -> UpdateSignalGuard
where
    F: Fn() -> bool + Send + Sync + 'static,
{
    UpdateSignalGuard::arm()
}

/// Stops the [`notify_update`] handler when dropped.
pub struct UpdateSignalGuard {
    #[cfg(unix)]
    handler: Arc<dyn Fn() + Send + Sync>,
}

impl UpdateSignalGuard {
    #[cfg(unix)]
    fn arm(handler: Arc<dyn Fn() + Send + Sync>) -> Self {
        SIGNAL_HANDLER.get_or_init(|| Mutex::new(Vec::new()));
        // The pipe is created once, before the signal can arrive, so the
        // handler never allocates. A second arm reuses it.
        if SIGNAL_WRITE_FD.load(std::sync::atomic::Ordering::SeqCst) < 0 {
            let mut fds = [0 as libc::c_int; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
                SIGNAL_WRITE_FD.store(fds[1], std::sync::atomic::Ordering::SeqCst);
                spawn_signal_reader(fds[0]);
            }
        }
        // A launcher can leave the update signal blocked in the mask this
        // process inherited, and a blocked signal is never delivered however
        // well it is caught: `aixodia update` would wait for an install that
        // could not start. Unblocking it here is what makes the command work.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, UPDATE_SIGNAL);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::signal(
                UPDATE_SIGNAL,
                handle_signal as *const () as libc::sighandler_t,
            );
        }
        SIGNAL_HANDLER
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .push(handler.clone());
        Self { handler }
    }

    #[cfg(not(unix))]
    fn arm() -> Self {
        Self {}
    }

    /// Delivers the update signal to this process, the way
    /// `kill -USR1 <pid>` does.
    #[cfg(unix)]
    pub fn raise() -> io::Result<()> {
        let result = unsafe { libc::kill(libc::getpid(), UPDATE_SIGNAL) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(not(unix))]
    pub fn raise() -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no signal on this platform",
        ))
    }
}

/// The handlers armed for `SIGUSR1`. A process may arm more than one in tests,
/// so they are a list rather than a single slot.
#[cfg(unix)]
type SignalHandlers = Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>;

#[cfg(unix)]
static SIGNAL_HANDLER: OnceLock<SignalHandlers> = OnceLock::new();

/// The write end of the self-pipe the signal handler wakes.
///
/// `handle_signal` runs in signal context, where the only safe things are a
/// write to a file descriptor and a return. Reaching for the handler list
/// there — locking a mutex the main thread may already hold, spawning a thread
/// and joining it — could deadlock, and a mutex taken at the wrong moment left
/// `aixodia update` doing nothing at all with no log line to say so. The fd is
/// set up once, before any signal can arrive, and the handler's only job is to
/// push one byte through it.
#[cfg(unix)]
static SIGNAL_WRITE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
impl Drop for UpdateSignalGuard {
    fn drop(&mut self) {
        // Keep the Arc alive across the reset so a signal delivered right at
        // this moment cannot drop the closure mid-call.
        let _ = &self.handler;
        unsafe {
            libc::signal(UPDATE_SIGNAL, libc::SIG_DFL);
        }
        if let Some(list) = SIGNAL_HANDLER.get() {
            list.lock().unwrap().pop();
        }
    }
}

/// Woken by the signal handler. Reads the byte it pushed and runs the handlers
/// on a normal thread, where locking and I/O are allowed.
#[cfg(unix)]
fn spawn_signal_reader(fd: i32) {
    std::thread::spawn(move || loop {
        let mut byte = [0u8; 1];
        let read = unsafe { libc::read(fd, byte.as_mut_ptr() as *mut libc::c_void, 1) };
        if read < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if read == 0 {
            return;
        }
        let Some(list) = SIGNAL_HANDLER.get() else {
            continue;
        };
        let Ok(list) = list.lock() else {
            continue;
        };
        let Some(handler) = list.last().cloned() else {
            continue;
        };
        drop(list);
        handler();
    });
}

#[cfg(unix)]
extern "C" fn handle_signal(_signal: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(std::sync::atomic::Ordering::SeqCst);
    if fd < 0 {
        return;
    }
    // One byte, and nothing else: this is the only work a signal handler may do.
    let byte = [1u8; 1];
    unsafe {
        libc::write(fd, byte.as_ptr() as *const libc::c_void, 1);
    }
}

/// Runs a future to completion on a private single-threaded runtime. Used only
/// from the signal handler, which cannot await.
#[cfg(unix)]
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("signal handler runtime")
        .block_on(future)
}

// --- tests ------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::Router;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    #[test]
    fn in_place_update_keeps_only_non_application_environment_settings() {
        for key in [
            "AIXODIA_HOME",
            "AUTH_WORKER_URL",
            "AUTH_SYNC_SECRET",
            "ACCESS_TEAM_DOMAIN",
            "ACCESS_APP_AUD",
            "ALLOWED_ORIGINS",
            "ALLOWED_GITHUB_USERS",
            "GITHUB_CLIENT_SECRET",
            "GITHUB_REDIRECT_URI",
            "HF_TOKEN",
            "RUST_LOG",
            "TUNNEL_TOKEN",
        ] {
            assert!(
                is_application_config_env(std::ffi::OsStr::new(key)),
                "{key} must not survive an in-place Engine update"
            );
        }
        for key in [
            "CF_TOKEN",
            "HOME",
            "PATH",
            "LANG",
            "DISPLAY",
            "XAUTHORITY",
            "AIXODIA_STATE_DIR",
            "AIXODIA_PAIR_REPO",
            "AIXODIA_CLOUDFLARED",
        ] {
            assert!(
                !is_application_config_env(std::ffi::OsStr::new(key)),
                "{key} must survive an in-place Engine update"
            );
        }
        // The listening socket's descriptor number travels in this variable. It
        // matches the AIXODIA_ prefix that configuration is stripped by, so a
        // plain prefix rule dropped it and the new image bound the port again —
        // it died with "address already in use" while the old socket was open.
        assert!(
            !is_application_config_env(std::ffi::OsStr::new(HANDOVER_FD_ENV)),
            "the handover descriptor must survive an in-place update"
        );
    }

    /// The self-update tests share the process-wide HOME and SIGUSR1 handler,
    /// so they must run one at a time: a guard dropped by one test would leave
    /// the next test's signal on the default action, which kills the process.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// The published bytes land in the target, and the asset's `updated_at` is
    /// what stops the next check from downloading them again.
    #[tokio::test]
    async fn install_writes_the_published_build() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", dir.path());

        let payload = std::sync::Arc::new(b"#!/bin/sh\necho new\n".to_vec());
        let app = Router::new().route(
            "/engine",
            get({
                let payload = payload.clone();
                move || {
                    let payload = payload.clone();
                    async move {
                        (
                            [(reqwest::header::CONTENT_LENGTH, payload.len().to_string())],
                            (*payload).clone(),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let target = dir.path().join("aixodia-engine");
        write_executable(target.to_str().unwrap(), b"#!/bin/sh\necho old\n").unwrap();

        let rel = Release {
            url: format!("http://{addr}/engine"),
            updated_at: "2026-10-21T00:00:00Z".to_string(),
            size: 0,
            digest: String::new(),
        };
        let changed = install(&rel, target.to_str().unwrap())
            .await
            .expect("install");
        assert!(changed, "a different binary should report a change");

        assert_eq!(fs::read(&target).unwrap(), *payload);

        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        assert_eq!(read_state(), rel.updated_at);
    }

    /// The outage this pins: after a clobbered asset upload the download URL
    /// still served the previous build, whose bytes matched the running image,
    /// so install() reported "already running" and recorded the new release as
    /// applied. Wrong-length payloads must fail instead.
    #[tokio::test]
    async fn install_rejects_a_stale_payload_size() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", dir.path());

        let payload = b"#!/bin/sh\necho new\n".to_vec();
        let served = payload.clone();
        let app = Router::new().route(
            "/engine",
            get(move || {
                let served = served.clone();
                async move { served }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let target = dir.path().join("aixodia-engine");
        let old = b"#!/bin/sh\necho old\n";
        fs::write(&target, old).unwrap();

        let rel = Release {
            url: format!("http://{addr}/engine"),
            updated_at: "2026-10-21T00:00:00Z".to_string(),
            size: payload.len() as i64 + 12_288,
            digest: String::new(),
        };
        let result = install(&rel, target.to_str().unwrap()).await;

        assert!(result.is_err(), "a stale build must not install");
        assert_eq!(fs::read(&target).unwrap(), old, "the binary was replaced");
        assert!(
            read_state().is_empty(),
            "a stale download must not be recorded as applied"
        );
    }

    /// Consecutive builds can pad to the same length, so the size check alone
    /// cannot tell them apart; the published digest is what pins the bytes.
    #[tokio::test]
    async fn install_rejects_a_stale_payload_with_the_published_size() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", dir.path());

        let payload = b"#!/bin/sh\necho new\n".to_vec();
        let served = payload.clone();
        let app = Router::new().route(
            "/engine",
            get(move || {
                let served = served.clone();
                async move { served }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let target = dir.path().join("aixodia-engine");
        let old = b"#!/bin/sh\necho old\n";
        fs::write(&target, old).unwrap();

        let rel = Release {
            url: format!("http://{addr}/engine"),
            updated_at: "2026-10-21T00:00:00Z".to_string(),
            size: payload.len() as i64,
            digest: format!("sha256:{}", "0".repeat(64)),
        };
        let result = install(&rel, target.to_str().unwrap()).await;

        assert!(result.is_err(), "a stale build must not install");
        assert_eq!(fs::read(&target).unwrap(), old, "the binary was replaced");
        assert!(
            read_state().is_empty(),
            "a stale download must not be recorded as applied"
        );
    }

    /// A download that fails leaves the running binary alone.
    #[tokio::test]
    async fn install_keeps_the_binary_when_the_download_fails() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", dir.path());

        let app = Router::new().route(
            "/engine",
            get(|| async { axum::http::StatusCode::NOT_FOUND }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let target = dir.path().join("aixodia-engine");
        let old = b"#!/bin/sh\necho old\n";
        fs::write(&target, old).unwrap();

        let result = install(
            &Release {
                url: format!("http://{addr}/engine"),
                ..Release::default()
            },
            target.to_str().unwrap(),
        )
        .await;
        assert!(result.is_err(), "a 404 should fail the install");

        assert_eq!(fs::read(&target).unwrap(), old);
        assert!(
            !dir.path().join("aixodia-engine.new").exists(),
            "a partial download was left behind"
        );
    }

    /// The signal is what `aixodia update` sends instead of stopping the daemon:
    /// it must reach `apply` with the published release.
    #[test]
    fn update_signal_applies_the_published_build() {
        let _serial = serial();
        let rel = Release {
            url: "http://example.invalid/engine".to_string(),
            updated_at: "2026-10-21T00:00:00Z".to_string(),
            size: 0,
            digest: String::new(),
        };
        let applied = Arc::new(Mutex::new(None::<String>));
        let seen = applied.clone();
        let need_rel = rel.clone();
        let apply_rel = rel.clone();

        with_halves(move |need, apply| {
            *need = Some(Arc::new(move || {
                let rel = need_rel.clone();
                Box::pin(async move { Ok((true, rel)) })
            }));
            *apply = Some(Arc::new(move |_release, _target| {
                let seen = seen.clone();
                let stamp = apply_rel.updated_at.clone();
                Box::pin(async move {
                    *seen.lock().unwrap() = Some(stamp);
                    Ok(())
                })
            }));
        });

        let _guard = notify_update(|| true);
        UpdateSignalGuard::raise().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while applied.lock().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the update signal did not reach apply"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            applied.lock().unwrap().as_deref(),
            Some(rel.updated_at.as_str())
        );

        with_halves(|need, apply| {
            *need = None;
            *apply = None;
        });
    }

    /// A chat in flight must not be cut short by a deploy: the request is noted
    /// and left for the next tick, so nothing is installed while the turn runs.
    #[test]
    fn update_signal_queues_while_busy_and_never_applies_immediately() {
        let _serial = serial();
        let applied = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = applied.clone();

        with_halves(|need, apply| {
            *need = Some(Arc::new(|| {
                Box::pin(async {
                    Ok((
                        true,
                        Release {
                            updated_at: "2026-10-21T00:00:00Z".to_string(),
                            ..Release::default()
                        },
                    ))
                })
            }));
            *apply = Some(Arc::new(move |_release, _target| {
                let seen = seen.clone();
                Box::pin(async move {
                    seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
            }));
        });

        // Clear any request left behind by an earlier test before starting.
        take_pending();

        let _guard = notify_update(|| false);
        UpdateSignalGuard::raise().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !applied.load(std::sync::atomic::Ordering::SeqCst),
            "a busy engine must not apply an update immediately"
        );
        assert!(
            is_pending(),
            "the request must be remembered so it applies after the chat ends"
        );

        with_halves(|need, apply| {
            *need = None;
            *apply = None;
        });
        take_pending();
    }

    /// A queued request is consumed exactly once, so the loop applies it once.
    #[test]
    fn pending_request_is_taken_once() {
        let _serial = serial();
        take_pending();
        assert!(!take_pending(), "nothing queued means nothing taken");
        mark_pending();
        assert!(is_pending());
        assert!(take_pending(), "the first take sees the request");
        assert!(!take_pending(), "the second take must not repeat it");
    }

    /// Nothing published means nothing to do: the signal must not fall through
    /// to `apply`, which would swap a binary for the one already running.
    #[test]
    fn update_signal_does_nothing_when_the_build_matches() {
        let _serial = serial();
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = called.clone();

        with_halves(|need, apply| {
            *need = Some(Arc::new(|| {
                Box::pin(async { Ok((false, Release::default())) })
            }));
            *apply = Some(Arc::new(move |_release, _target| {
                let seen = seen.clone();
                Box::pin(async move {
                    seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
            }));
        });

        let _guard = notify_update(|| true);
        UpdateSignalGuard::raise().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !called.load(std::sync::atomic::Ordering::SeqCst),
            "apply ran for a build that was already in place"
        );

        with_halves(|need, apply| {
            *need = None;
            *apply = None;
        });
    }

    // The bug this pins: install.sh renames a new binary over the running one,
    // so the path this process was started from now holds *different* bytes.
    // Hashing `current_exe` would then hash the new file, conclude the
    // published build is already running, and never exec.
    #[test]
    fn running_image_is_the_linux_proc_self_exe() {
        let _serial = serial();
        if !cfg!(target_os = "linux") {
            // The replaced-binary case is Linux-specific (/proc/self/exe).
            return;
        }
        assert_eq!(running_image(), "/proc/self/exe");
        assert!(!current_sha256()
            .expect("the running image hashes")
            .is_empty());
    }
}
