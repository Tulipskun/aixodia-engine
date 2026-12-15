//! aixodia-engine: the engine binary.
//!
//! This binary serves the operator surface — the root-capable file manager,
//! the screen compositor, the terminal and logs — on a LAN address,
//! with no third-party account required. `aixodia start` decides who owns the
//! machine, and everything the engine stores is kept in its own state
//! directory.

mod auth;
mod devices;
mod gateway;
mod gateway_config;
mod handover;
mod host;
mod http;
mod instance;
mod launcher;
mod picker;
mod registry;
mod rendezvous;
mod screen;
mod tunnel;
mod update_api;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::middleware;
use axum::response::IntoResponse;
use axum::Router;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use aixodia_io::Gateway;
use aixodia_local::Store;
use aixodia_selfupdate as selfupdate;
use aixodia_terminal::Server as TerminalServer;

use tunnel::{now_unix, version_string};

/// Reloadable log filter. The launcher strips AIXODIA_* env vars before
/// spawning the engine, so the level cannot be changed on a running
/// engine from outside that way. Instead a background task re-reads
/// <state-dir>/log-filter every few seconds and swaps this filter in
/// place: writing e.g. `info,rtc_ice=debug` there changes verbosity
/// with no restart. Deleting the file keeps the last filter.
struct DynFilter(Arc<std::sync::RwLock<tracing_subscriber::EnvFilter>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for DynFilter {
    fn enabled(
        &self,
        metadata: &tracing::Metadata<'_>,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        self.0
            .read()
            .map(|filter| filter.enabled(metadata, ctx))
            .unwrap_or(true)
    }

    fn max_level_hint(&self) -> Option<tracing_subscriber::filter::LevelFilter> {
        // Deliberately None: reporting the current filter's max level
        // makes the registry cache callsite interest against it, and
        // callsites above the startup level (info) then stay disabled
        // forever even after the filter is reloaded to debug. None
        // forces a per-event enabled() check, which is the point of a
        // reloadable filter.
        None
    }
}

fn init_logging() -> Arc<std::sync::RwLock<tracing_subscriber::EnvFilter>> {
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    let filter = tracing_subscriber::EnvFilter::try_from_env("AIXODIA_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let shared = Arc::new(std::sync::RwLock::new(filter));
    let _ = tracing_subscriber::registry()
        .with(DynFilter(shared.clone()))
        .with(tracing_subscriber::fmt::layer())
        .try_init();
    shared
}

/// Serializes tests that mutate process-global env (`AIXODIA_STATE_DIR` and
/// friends): cargo runs them on parallel threads in one process, and two
/// such tests racing over one variable flaked CI (the rendezvous owner test
/// reading a state dir another test had just replaced).
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn env_guard() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn main() {
    // Launcher subcommands (start/stop/status/…) and the one-shot `publish`
    // are blocking commands that do not need the server runtime. `serve`
    // (and no argument) prepares the owner/dir then falls through to the
    // runtime below; anything else (`__update`, `term-holder`) is handled
    // inside `async_main`.
    match std::env::args().nth(1).as_deref() {
        Some("publish") => std::process::exit(publish_once()),
        Some("__supervise") => std::process::exit(launcher::supervise()),
        Some(
            "start" | "run" | "up" | "stop" | "status" | "logs" | "gateway" | "autostart"
            | "update" | "help" | "-h" | "--help",
        ) => std::process::exit(launcher::main()),
        Some("serve") | None => launcher::prepare_serve(),
        _ => {}
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async_main());
}

async fn async_main() {
    let log_filter = init_logging();
    {
        let shared = log_filter.clone();
        tokio::spawn(async move {
            let path = aixodia_state::state_dir().join("log-filter");
            let mut last = String::new();
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let Ok(text) = tokio::fs::read_to_string(&path).await else {
                    continue;
                };
                let text = text.trim();
                if text.is_empty() || text == last {
                    continue;
                }
                if let Ok(filter) = tracing_subscriber::EnvFilter::try_new(text) {
                    if let Ok(mut current) = shared.write() {
                        *current = filter;
                    }
                    last = text.to_string();
                    eprintln!("log filter reloaded from {}: {text}", path.display());
                }
            }
        });
    }

    tunnel::set_started_at(now_unix());

    match std::env::args().nth(1).as_deref() {
        Some("__update") => std::process::exit(update_once().await),
        Some("term-holder") => {
            let arg = |n: usize| std::env::args().nth(n);
            let id = arg(2).unwrap_or_default();
            let shell = arg(3).unwrap_or_else(|| "/bin/bash".to_string());
            let cols: u16 = arg(4).and_then(|v| v.parse().ok()).unwrap_or(80);
            let rows: u16 = arg(5).and_then(|v| v.parse().ok()).unwrap_or(24);
            aixodia_terminal::run_holder(&id, &shell, cols, rows, None);
        }
        _ => {}
    }

    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    tokio::spawn(async move {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        signal_cancel.cancel();
    });

    if let Err(err) = run(cancel.clone()).await {
        tracing::error!("{err}");
        eprintln!("aixodia-engine: {err}");
        std::process::exit(1);
    }

    cancel.cancelled().await;
    tracing::info!("engine stopped");
}

async fn run(cancel: CancellationToken) -> anyhow::Result<()> {
    let keys = instance::Keys::for_this_machine()?;
    tracing::info!(
        "machine {}; state {}",
        keys.name(),
        aixodia_state::state_dir().display()
    );

    let store = Store::for_this_engine()?;
    tracing::info!("local state {}", Store::path().display());

    // The socket is up before anything else, answering "starting" until the
    // real routes are installed: a host that restarts the engine should see a
    // refusal for a second, not a connection error.
    let listener = listen()?;
    let routes: SharedRoutes = Arc::new(tokio::sync::RwLock::new(None));
    let public_name: Arc<std::sync::OnceLock<String>> = Arc::new(std::sync::OnceLock::new());
    let boot = boot_router(routes.clone(), keys.name().to_string(), public_name.clone());
    let mut serving_task = spawn_serving(listener, boot, cancel.clone());

    // The owner is decided by `aixodia start`; an engine with no owner file
    // still runs, but nobody can sign in. Saying so at boot is cheaper than a
    // support round trip every time a sign-in is refused.
    let auth = Arc::new(auth::Auth::load()?);
    if auth.allowed_logins().is_empty() {
        tracing::warn!(
            "no owner is recorded; run 'aixodia start' (with gh logged in) to record one"
        );
    }

    let lan_base =
        host::lan_base(host::PORT).unwrap_or_else(|| format!("http://127.0.0.1:{}", host::PORT));
    let daemon_url = Arc::new(lan_base.clone());
    let _ = public_name.set(keys.name().to_string());

    let mut address = gateway::start(cancel.clone());
    if !gateway::await_first(&mut address).await {
        tracing::warn!("gateway: no tunnel address yet; announcing the LAN address");
    }
    tokio::spawn(rendezvous::watch_gateway(
        address,
        keys.name().to_string(),
        auth.session_tokens(),
        cancel.clone(),
    ));

    tracing::info!("engine started");

    let gateway = build_gateway(&store, keys.name());

    let terminal_server = TerminalServer::new(daemon_url.to_string());
    let screen = screen::ScreenHub::new(daemon_url.to_string());
    configure_screen(&screen);
    start_vnc();

    let terminal = Arc::new(terminal_server);
    terminal.set_logf(Arc::new(|message| {
        tracing::info!("{message}");
    }));
    terminal.resume();

    let api = gateway
        .router()
        .merge(screen::router(screen.clone()))
        .merge(terminal.router())
        .merge(update_api::router())
        .merge(devices::Devices::new(store.clone()).await?.router());
    let room = aixodia_room::router(aixodia_room::Config::new(
        api.clone(),
        terminal.clone(),
        screen,
        cancel.clone(),
        auth.session_tokens(),
    ));

    let mux = api
        .merge(room)
        .layer(middleware::from_fn_with_state(auth, auth::guard));

    handover::set_put_handover_state(Some(Arc::new(store.clone())));
    if let Some(base) = host::lan_base(host::PORT) {
        tracing::info!("engine answers on {base}");
        handover::publish_handover(&base, &version_string()).await;
    }
    let _ = daemon_url;

    // Nothing to wait for: an update is installed when it is asked for. The
    // shell holder is a process of its own and survives the swap, so a terminal
    // or screen stream is not a reason to hold a deploy back.
    let _update = selfupdate::notify_update();

    *routes.write().await = Some(mux);
    tracing::info!("routes installed");

    tokio::select! {
        result = &mut serving_task => {
            match result {
                Ok(served) => served?,
                Err(err) => return Err(err.into()),
            }
        }
        _ = cancel.cancelled() => {
            let _ = tokio::time::timeout(Duration::from_secs(5), &mut serving_task).await;
        }
    }
    Ok(())
}

/// The router the listening socket starts with: "starting" until `run` has
/// something to install, then every request goes to it.
fn boot_router(
    routes: SharedRoutes,
    instance: String,
    public_name: Arc<std::sync::OnceLock<String>>,
) -> Router {
    Router::new().fallback(move |mut request: axum::extract::Request| {
        let booting = routes.clone();
        let boot_instance = instance.clone();
        let boot_name = public_name.clone();
        async move {
            if let Some(name) = boot_name.get() {
                registry::take_name(name, &mut request);
            }
            if let Some(router) = booting.read().await.clone() {
                return router
                    .oneshot(request)
                    .await
                    .unwrap_or_else(|never| match never {});
            }
            if request.uri().path() == "/healthz" {
                let body = json!({
                    "ok": true,
                    "instance": boot_instance,
                    "version": aixodia_io::gateway::VERSION,
                    "pid": std::process::id(),
                    "update": "signal:USR1",
                    "starting": true,
                });
                return (StatusCode::OK, axum::Json(body)).into_response();
            }
            (StatusCode::SERVICE_UNAVAILABLE, "engine is starting").into_response()
        }
    })
}

/// Serve until the token cancels; the handle is awaited at the end of `run`.
fn spawn_serving(
    listener: tokio::net::TcpListener,
    router: Router,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<std::io::Result<()>> {
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move { cancel.cancelled().await })
        .await
    })
}

/// The gateway the HTTP surface is built on: what it knows about itself, and
/// how it reads back its own log.
fn build_gateway(store: &Store, instance: &str) -> Arc<Gateway> {
    let gateway = Arc::new(Gateway::new());
    gateway.set_state_store(Arc::new(store.clone()));
    gateway.set_started_at(tunnel::started_at());
    gateway.set_instance(instance);
    gateway
}

/// Frame rate and browser from `screen.conf`, if the host wrote one.
fn configure_screen(screen: &screen::ScreenHub) {
    let file = std::env::var("AIXODIA_SCREEN_CONF")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| home_dir().join("screen.conf"));
    let mut browser = None;
    match std::fs::read_to_string(&file) {
        Ok(text) => {
            browser = screen_values(&text, "browser")
                .find(|value| !value.is_empty())
                .map(str::to_owned);
            if let Some(fps) = screen_fps(&text) {
                screen.set_fps(fps);
                tracing::info!(
                    "screen frame rate {} fps from {}",
                    screen.fps(),
                    file.display()
                );
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!("screen: cannot read {}: {err}", file.display()),
    }
    aixodia_screen::launch::configure_browser(browser, home_dir().join("browser-profiles"));
}

/// The VNC door, if `vnc.conf` (or the environment) asks for it.
fn start_vnc() {
    let vnc_file = std::env::var("AIXODIA_RFB_CONF")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| home_dir().join("vnc.conf"));
    let vnc = match std::fs::read_to_string(&vnc_file) {
        Ok(text) => {
            tracing::info!("vnc (RFB) settings from {}", vnc_file.display());
            screen::rfb::Settings::parse(&text)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => screen::rfb::Settings::default(),
        Err(err) => {
            tracing::warn!("vnc (RFB) cannot read {}: {err}", vnc_file.display());
            screen::rfb::Settings::default()
        }
    };
    let environment_off = matches!(
        std::env::var("AIXODIA_RFB").as_deref(),
        Ok("0" | "off" | "no")
    );
    if vnc.off || environment_off {
        return;
    }
    let port = vnc
        .port
        .or_else(|| {
            std::env::var("AIXODIA_RFB_PORT")
                .ok()
                .and_then(|port| port.parse().ok())
        })
        .unwrap_or(5900);
    let host = vnc
        .host
        .clone()
        .or_else(|| std::env::var("AIXODIA_RFB_HOST").ok())
        .filter(|host| !host.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    if host != "127.0.0.1" && host != "localhost" && host != "::1" {
        tracing::warn!("vnc (RFB) on {host}: no password, so anyone who can reach that address can use this desktop");
    }
    let log_path = vnc.input_log.clone().or_else(|| {
        std::env::var("AIXODIA_RFB_INPUT_LOG")
            .ok()
            .filter(|path| !path.trim().is_empty())
    });
    let record = match log_path {
        Some(path) => match std::fs::File::create(&path) {
            Ok(file) => {
                tracing::info!("vnc (RFB) recording input to {path}");
                Some(std::sync::Arc::new(std::sync::Mutex::new(
                    std::io::BufWriter::new(file),
                )))
            }
            Err(err) => {
                tracing::warn!("vnc (RFB) not recording input: {err}");
                None
            }
        },
        None => None,
    };
    match screen::rfb::start(screen::rfb::Config {
        port,
        host: host.clone(),
        quality: vnc.quality.unwrap_or(75),
        tile: 64,
        record,
    }) {
        Ok(port) => tracing::info!("vnc (RFB) listening on {host}:{port}"),
        Err(err) => tracing::warn!("vnc (RFB) not started: {err}"),
    }
}

/// The router the listening socket dispatches to, empty until it is built.
type SharedRoutes = Arc<tokio::sync::RwLock<Option<Router>>>;

fn listen() -> anyhow::Result<tokio::net::TcpListener> {
    let (host, port) = registry::bind();
    let target = format!("{host}:{port}");
    let listener = match inherited_listener() {
        Some(listener) => {
            tracing::info!("listening on {target} (inherited from the previous image)");
            listener
        }
        None => {
            // A bind failure is a boot error for run() to report, not a panic
            // that bypasses its error path and cleanup.
            let bound = std::net::TcpListener::bind(&target)
                .map_err(|err| anyhow::anyhow!("the engine must own {target}: {err}"))?;
            bound.set_nonblocking(true)?;
            tracing::info!("listening on {target}");
            tokio::net::TcpListener::from_std(bound)?
        }
    };
    {
        use std::os::unix::io::AsRawFd as _;
        selfupdate::keep_listener_across_update(listener.as_raw_fd());
    }
    Ok(listener)
}

const HANDOVER_LISTENER_ENV: &str = "AIXODIA_HANDOVER_LISTENER_FD";

fn inherited_listener() -> Option<tokio::net::TcpListener> {
    use std::os::unix::io::FromRawFd as _;
    let raw: std::os::unix::io::RawFd = std::env::var(HANDOVER_LISTENER_ENV).ok()?.parse().ok()?;
    std::env::remove_var(HANDOVER_LISTENER_ENV);
    if raw < 0 || !is_listening_socket(raw) {
        return None;
    }
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
    let std_listener = unsafe { std::net::TcpListener::from_raw_fd(raw) };
    if std_listener.set_nonblocking(true).is_err() {
        return None;
    }
    tokio::net::TcpListener::from_std(std_listener).ok()
}

fn is_listening_socket(fd: std::os::unix::io::RawFd) -> bool {
    let mut accepting: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            &mut accepting as *mut libc::c_int as *mut libc::c_void,
            &mut len,
        )
    };
    if rc < 0 || accepting == 0 {
        return false;
    }
    let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut addr_len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockname(
            fd,
            &mut addr as *mut libc::sockaddr_storage as *mut libc::sockaddr,
            &mut addr_len,
        )
    };
    // Both families: an IPv6 listener handed over by a previous image is a
    // perfectly good listener, and rejecting it fell through to a bind that
    // then panicked with EADDRINUSE.
    rc == 0
        && (addr.ss_family as libc::c_int == libc::AF_INET
            || addr.ss_family as libc::c_int == libc::AF_INET6)
}

async fn update_once() -> i32 {
    match selfupdate::need_update().await {
        Ok((false, _)) => {
            println!("already the published build");
            0
        }
        Ok((true, release)) => {
            match selfupdate::install(&release, &selfupdate::target_path()).await {
                Ok(false) => {
                    println!("already the published build");
                    0
                }
                Ok(true) => {
                    println!("installed the build published {}", release.updated_at);
                    0
                }
                Err(err) => {
                    eprintln!("selfupdate: {err}");
                    1
                }
            }
        }
        Err(err) => {
            eprintln!("selfupdate: {err}");
            1
        }
    }
}

/// `aixodia-engine publish`: checks this machine's pointer without restarting.
pub(crate) fn publish_once() -> i32 {
    let result = instance::machine_name()
        .map_err(|err| err.to_string())
        .and_then(|engine| {
            let tokens = auth::session_token_slot().map_err(|err| err.to_string())?;
            rendezvous::publish(&engine, gateway::published_base, &tokens)
        });
    match result {
        Ok(result) => {
            if result.changed {
                println!("Published the engine address to {}.", result.repo);
            } else {
                println!("The engine address in {} is already current.", result.repo);
            }
            0
        }
        Err(err) => {
            eprintln!("publish: {err}");
            1
        }
    }
}

fn screen_values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> {
    text.lines().filter_map(move |line| {
        let (name, value) = line.split('#').next()?.trim().split_once('=')?;
        (name == key).then_some(value.trim())
    })
}

fn screen_fps(text: &str) -> Option<u32> {
    screen_values(text, "fps").find_map(|value| value.parse().ok())
}

fn home_dir() -> std::path::PathBuf {
    aixodia_state::state_dir()
}

#[cfg(test)]
mod verify_tests {
    use super::{screen_fps, screen_values};

    #[test]
    fn a_screen_conf_names_the_frame_rate_or_nothing() {
        assert_eq!(screen_fps("fps=8\n"), Some(8));
        assert_eq!(screen_fps("# fps=30\nfps=8  # eight\n"), Some(8));
        assert_eq!(screen_fps("quality=40\n"), None);
        assert_eq!(screen_fps("fps=lots\n"), None);
        assert_eq!(screen_fps(""), None);
    }

    #[test]
    fn a_screen_conf_can_select_an_executable_with_spaces() {
        let text = "# browser=chromium\nfps=8\nbrowser= /opt/My Browser/start # custom\n";
        assert_eq!(screen_fps(text), Some(8));
        assert_eq!(
            screen_values(text, "browser").next(),
            Some("/opt/My Browser/start")
        );
    }
}
