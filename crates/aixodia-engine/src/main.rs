//! aixodia-engine: the engine binary.
//!
//! This binary serves the operator surface — the root-capable file manager,
//! the screen compositor, the terminal, logs and backup — on a LAN address,
//! with no third-party account required. `aixodia start` decides who owns the
//! machine and mints a browser's one-time link, and everything the engine
//! stores is kept in its own state directory.

mod auth;
mod d1log;
mod devices;
mod gateway;
mod handover;
mod host;
mod http;
mod instance;
mod p2p_service;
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

fn main() {
    // `publish` runs the blocking GitHub client, and a blocking drop inside a
    // tokio runtime panics. It is a one-shot command with no async work at all,
    // so it runs before the runtime exists. `aixodia start` calls it to put the
    // address of an already-running engine on GitHub again.
    if std::env::args().nth(1).as_deref() == Some("publish") {
        std::process::exit(publish_once());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async_main());
}

async fn async_main() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("AIXODIA_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    tunnel::set_started_at(now_unix());

    match std::env::args().nth(1).as_deref() {
        Some("update") => std::process::exit(update_once().await),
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
        d1log::error(err.to_string());
        eprintln!("aixodia-engine: {err}");
        std::process::exit(1);
    }

    cancel.cancelled().await;
    d1log::info("engine stopped");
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

    let listener = listen();

    let routes: SharedRoutes = Arc::new(tokio::sync::RwLock::new(None));
    let booting = routes.clone();
    let boot_instance = keys.name().to_string();
    let public_name: Arc<std::sync::OnceLock<String>> = Arc::new(std::sync::OnceLock::new());
    let boot_name = public_name.clone();
    let boot = Router::new().fallback(move |mut request: axum::extract::Request| {
        let booting = booting.clone();
        let boot_instance = boot_instance.clone();
        let boot_name = boot_name.clone();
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
    });
    let shutting_down = cancel.clone();
    let mut serving_task = tokio::spawn(async move {
        axum::serve(
            listener,
            boot.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move { shutting_down.cancelled().await })
        .await
    });

    // The owner is decided by `aixodia start`; an engine with no owner file
    // still runs, but nobody can sign in. Saying so at boot is cheaper than a
    // support round trip every time a pairing link is refused.
    let auth = Arc::new(auth::Auth::load()?);
    if auth.allowed_logins().is_empty() {
        tracing::warn!(
            "no owner is recorded; run 'aixodia start' (with gh logged in) so a pairing link works"
        );
    }

    let lan_base =
        host::lan_base(host::PORT).unwrap_or_else(|| format!("http://127.0.0.1:{}", host::PORT));
    let daemon_url = Arc::new(lan_base.clone());
    let _ = public_name.set(keys.name().to_string());

    // The address this engine publishes. On a LAN that is the machine's own
    // address and never changes; with a tunnel it is whatever cloudflared
    // printed, and the keeper below replaces it when the tunnel restarts.
    let (mut public_base, _gateway) = gateway::start(lan_base.clone(), cancel.clone());
    if gateway::Config::load().mode.is_tunnel() {
        // A tunnel needs a few seconds to register. Waiting here makes the row
        // that `aixodia start` reports the tunnel's address rather than a LAN
        // address the caller did not ask for. A tunnel that never comes up
        // leaves the LAN address in place; the keeper keeps retrying.
        if !gateway::await_first(&mut public_base, gateway::READY_TIMEOUT).await {
            tracing::warn!("gateway: no tunnel address yet; announcing the LAN address");
        }
    }

    // Announce where this engine is, so an app signed in with the same GitHub
    // account finds it without an address typed in. The row includes the live
    // pairing code `aixodia start` just minted, which is what removes the need
    // for a separate pairing step: the app reads the address and the code
    // together, and the code is dropped from the row as soon as it expires.
    //
    // The first publish is awaited, because `aixodia start` reports its result
    // and would otherwise report before anything had been tried. Later ones are
    // background: refreshed every five minutes so a lease that has fallen out of
    // DHCP is republished, and at once whenever the tunnel hands the engine a
    // new address.
    {
        let engine = keys.name().to_string();
        let boot_base = public_base.borrow().clone();
        let boot_engine = engine.clone();
        let boot = tokio::task::spawn_blocking(move || publish_row(&boot_base, &boot_engine)).await;
        match boot {
            Ok(Ok(())) => tracing::info!("rendezvous: address and pairing code published"),
            Ok(Err(err)) => tracing::warn!("rendezvous: {err}"),
            Err(err) => tracing::warn!("rendezvous: {err}"),
        }
        let mut row_base = public_base;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5 * 60)) => {}
                    changed = row_base.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                }
                let base = row_base.borrow().clone();
                let engine = engine.clone();
                let outcome =
                    tokio::task::spawn_blocking(move || publish_row(&base, &engine)).await;
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => tracing::warn!("rendezvous: {err}"),
                    Err(err) => tracing::warn!("rendezvous: {err}"),
                }
            }
        });
    }

    d1log::start()?;
    d1log::info("engine started");
    tracing::info!("engine started");

    let gateway = Arc::new(Gateway::new());
    gateway.set_state_store(Arc::new(store.clone()));
    gateway.set_started_at(tunnel::started_at());
    gateway.set_instance(keys.name());
    gateway.set_log_reader(Arc::new(|limit: i64, level: &str| {
        d1log::recent(limit, level)
            .into_iter()
            .map(serde_json::Value::Object)
            .collect()
    }));

    let terminal_server = TerminalServer::new(daemon_url.to_string());
    let screen = screen::ScreenHub::new(daemon_url.to_string());
    {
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
    {
        let vnc_file = std::env::var("AIXODIA_RFB_CONF")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| home_dir().join("vnc.conf"));
        let vnc = match std::fs::read_to_string(&vnc_file) {
            Ok(text) => {
                tracing::info!("vnc (RFB) settings from {}", vnc_file.display());
                screen::rfb::Settings::parse(&text)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                screen::rfb::Settings::default()
            }
            Err(err) => {
                tracing::warn!("vnc (RFB) cannot read {}: {err}", vnc_file.display());
                screen::rfb::Settings::default()
            }
        };
        let environment_off = matches!(
            std::env::var("AIXODIA_RFB").as_deref(),
            Ok("0" | "off" | "no")
        );
        if !vnc.off && !environment_off {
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
    }
    let terminal = Arc::new(terminal_server);
    terminal.set_logf(Arc::new(|message| {
        d1log::info(message.clone());
        tracing::info!("{message}");
    }));
    terminal.resume();

    let update_wake = Arc::new(tokio::sync::Notify::new());

    let rpc = gateway
        .router()
        .merge(screen::router(screen.clone()))
        .merge(terminal.router())
        .merge(update_api::router(update_wake.clone()));
    let relay_cfg = Arc::new(aixodia_relay::Config {
        token: daemon_url.to_string(),
        api: rpc,
        term: terminal.clone(),
    });

    // Direct phone ↔ engine transport. Enabled when a signaling Worker URL is
    // configured; it carries the same RPC/terminal/files API over WebRTC
    // DataChannels. This is a deployment choice, not a data-path fallback.
    spawn_p2p(relay_cfg.clone(), cancel.clone());

    let mut mux = gateway
        .router()
        .merge(screen::router(screen.clone()))
        .merge(terminal.router())
        .merge(aixodia_relay::router(relay_cfg))
        .merge(update_api::router(update_wake.clone()))
        .merge(devices::Devices::new(store.clone()).await?.router())
        // The pairing exchange has to be reachable before any session exists,
        // so it is merged ahead of the guard rather than behind it.
        .merge(auth::router(auth.clone()));
    mux = mux.layer(middleware::from_fn_with_state(auth.clone(), auth::guard));

    handover::set_put_handover_state(Some(Arc::new(store.clone())));
    if let Some(base) = host::lan_base(host::PORT) {
        tracing::info!("engine answers on {base}");
        handover::publish_handover(&base, &version_string()).await;
    }
    let _ = daemon_url;

    aixodia_io::auto_backup::spawn(gateway.clone(), cancel.clone());

    // No chat means no chat in flight. An update is safe as soon as no terminal
    // or screen stream is being driven; those streams are short-lived and the
    // shell holder survives an exec on its own.
    let idle = || true;
    let _update = selfupdate::notify_update(idle);
    let update_loop_wake = update_wake.clone();
    let _update_loop = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = update_loop_wake.notified() => {}
            }
            if selfupdate::is_pending() && idle() {
                selfupdate::apply_pending().await;
            }
        }
    });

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

/// Start the direct P2P transport when it is configured. A missing signaling
/// URL means the operator has not opted into P2P yet, so the service is simply
/// not started; any other configuration error is fatal and logged as such.
fn spawn_p2p(relay_cfg: Arc<aixodia_relay::Config>, cancel: CancellationToken) {
    let config = match aixodia_p2p::Config::from_env() {
        Ok(config) => config,
        Err(err) if err.to_string().contains("AIXODIA_P2P_SIGNAL_URL") => {
            tracing::info!("P2P transport not configured (no AIXODIA_P2P_SIGNAL_URL)");
            return;
        }
        Err(err) => {
            tracing::error!("invalid P2P configuration: {err}");
            return;
        }
    };
    let (identity, allowlist) = match aixodia_p2p::load_identity_and_allowlist(&config) {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!("cannot load P2P identity/allowlist: {err}");
            return;
        }
    };
    let ctx = p2p_service::P2pContext {
        config,
        relay_cfg,
        identity,
        allowlist,
    };
    tokio::spawn(async move {
        if let Err(err) = p2p_service::run(ctx, cancel).await {
            tracing::error!("p2p service stopped: {err}");
        }
    });
}

/// The router the listening socket dispatches to, empty until it is built.
type SharedRoutes = Arc<tokio::sync::RwLock<Option<Router>>>;

fn listen() -> tokio::net::TcpListener {
    let (host, port) = registry::bind();
    let target = format!("{host}:{port}");
    let listener = match inherited_listener() {
        Some(listener) => {
            tracing::info!("listening on {target} (inherited from the previous image)");
            listener
        }
        None => {
            let bound = std::net::TcpListener::bind(&target)
                .unwrap_or_else(|err| panic!("the engine must own {target}: {err}"));
            bound
                .set_nonblocking(true)
                .expect("a non-blocking listener");
            tracing::info!("listening on {target}");
            tokio::net::TcpListener::from_std(bound).expect("a tokio listener")
        }
    };
    {
        use std::os::unix::io::AsRawFd as _;
        selfupdate::keep_listener_across_update(listener.as_raw_fd());
    }
    listener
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
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut addr_len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockname(
            fd,
            &mut addr as *mut libc::sockaddr_in as *mut libc::sockaddr,
            &mut addr_len,
        )
    };
    rc == 0 && addr.sin_family as libc::c_int == libc::AF_INET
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

/// `aixodia-engine publish`: announces this machine's address and the live
/// pairing code now, without starting or restarting anything.
///
/// A running engine publishes as its first act and again every five minutes;
/// this exists for the second `aixodia start`, which mints a fresh code and
/// wants it on GitHub without waiting for that cycle.
fn publish_once() -> i32 {
    // A tunnel's address is the one the running keeper last learned; a LAN
    // install has no such file and publishes the address the kernel reports.
    let base = gateway::published_base().or_else(|| host::lan_base(host::PORT));
    let Some(base) = base else {
        eprintln!(
            "publish: this machine has no LAN address and no tunnel is up; connect from \
             the machine itself and set AIXODIA_BIND, or choose a gateway with \
             'aixodia gateway'"
        );
        return 1;
    };
    match publish_row(&base, &instance::machine_name().unwrap_or_default()) {
        Ok(()) => match rendezvous::repo() {
            Ok(repo) => {
                println!("Published to {repo} so a signed-in app can find this engine.");
                0
            }
            Err(err) => {
                eprintln!("publish: {err}");
                1
            }
        },
        Err(err) => {
            eprintln!("publish: {err}");
            1
        }
    }
}

/// The row published for a running engine: this address, its name, and the
/// pairing code if one is still live.
///
/// Reading the code from the file the engine already spends is deliberate — the
/// announcement cannot advertise a code that the engine would refuse, and an
/// expired code falls out of the row with nothing having to sweep it.
fn publish_row(base: &str, engine: &str) -> Result<(), String> {
    let (pair, expires) = match auth::live_pair() {
        Some((code, expires)) => (auth::pair_path(&code), expires),
        None => (String::new(), 0),
    };
    rendezvous::publish(&rendezvous::Rendezvous {
        base: base.to_string(),
        engine: engine.to_string(),
        pair,
        expires,
        updated_at: now_unix(),
    })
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
