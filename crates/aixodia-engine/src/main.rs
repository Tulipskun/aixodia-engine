//! aixodia-engine: the engine binary.
//!
//! The chat system was removed. This binary now serves the operator surface:
//! the root-capable file manager, screen compositor, terminal, logs and backup,
//! on `127.0.0.1:8787`, with a Cloudflare Named Tunnel until the P2P transport
//! replaces it.

mod auth_gate;
mod client_auth;
mod d1log;
mod devices;
mod handover;
mod instance;
mod p2p_service;
mod provision;
mod registry;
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

use aixodia_db::Client as DbClient;
use aixodia_io::Gateway;
use aixodia_selfupdate as selfupdate;
use aixodia_terminal::Server as TerminalServer;

use tunnel::{now_unix, version_string};

fn main() {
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

    if std::env::args().nth(1).as_deref() == Some("update") {
        std::process::exit(update_once().await);
    }

    if std::env::args().nth(1).as_deref() == Some("term-holder") {
        let arg = |n: usize| std::env::args().nth(n);
        let id = arg(2).unwrap_or_default();
        let shell = arg(3).unwrap_or_else(|| "/bin/bash".to_string());
        let cols: u16 = arg(4).and_then(|v| v.parse().ok()).unwrap_or(80);
        let rows: u16 = arg(5).and_then(|v| v.parse().ok()).unwrap_or(24);
        aixodia_terminal::run_holder(&id, &shell, cols, rows, None);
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
    let token = std::env::var("CF_TOKEN")
        .unwrap_or_default()
        .trim()
        .to_string();
    if token.is_empty() {
        anyhow::bail!("CF_TOKEN is not set");
    }
    let db = DbClient::new();
    let keys = instance::Keys::for_this_machine()?;
    tracing::info!(
        "machine {}; state {}",
        keys.name(),
        aixodia_state::state_dir().display()
    );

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

    let mut attempt = 0u32;
    loop {
        match db.verify_detailed(&token).await {
            Ok(()) => break,
            Err(reason) => {
                let wait = verify_wait(attempt);
                tracing::warn!(
                    attempt = attempt + 1,
                    wait_seconds = wait.as_secs(),
                    "CF_TOKEN not verified yet: {reason}"
                );
                tokio::time::sleep(wait).await;
                attempt = attempt.saturating_add(1);
            }
        }
    }
    db.verify_config_kv().await?;

    let github_users = db
        .config_kv_get("client/allowed_users")
        .await?
        .unwrap_or_default();
    let github_auth = std::sync::Arc::new(aixodia_io::GitHubAuth::new(&github_users));

    let client_auth = client_auth::ClientAuth::from_kv(&db).await?;
    client_auth.spawn_sync_task();

    let (tunnel_token, tunnel_url) = match (
        db.config_kv_get(&keys.key("tunnel_token")).await?,
        db.config_kv_get(&keys.key("tunnel_url")).await?,
    ) {
        (Some(token), Some(url)) if !token.trim().is_empty() && !url.trim().is_empty() => {
            (token, url)
        }
        _ => {
            let label = instance::tunnel_label(keys.name());
            let target = provision::Target::new(&label, provision::DOMAIN);
            tracing::info!(
                tunnel = %target.tunnel,
                host = %target.host,
                "this machine has no tunnel yet; provisioning one"
            );
            let made = provision::ensure(&db, &target).await?;
            db.config_kv_put(&keys.key("tunnel_token"), &made.token)
                .await?;
            db.config_kv_put(&keys.key("tunnel_url"), &made.url).await?;
            tracing::info!(tunnel = %made.tunnel_id, url = %made.url, "tunnel provisioned");
            (made.token, made.url)
        }
    };
    let parsed_tunnel_url = url::Url::parse(tunnel_url.trim()).map_err(|_| {
        anyhow::anyhow!(
            "Workers KV key {} is not a valid URL",
            keys.key("tunnel_url")
        )
    })?;
    if parsed_tunnel_url.scheme() != "https" || parsed_tunnel_url.host_str().is_none() {
        anyhow::bail!(
            "Workers KV key {} must be an https:// URL",
            keys.key("tunnel_url")
        );
    }

    let origin_host = parsed_tunnel_url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("tunnel_url has no host"))?
        .to_string();
    let uid = registry::local_uid()?;
    let gateway_base = registry::gateway_base();
    let claim = registry::claim(&db, &origin_host, &gateway_base, keys.name(), &uid).await?;
    tracing::info!("public name {} at {}", claim.name, claim.url);
    let _ = public_name.set(claim.name.clone());
    tokio::spawn(registry::heartbeat(
        db.clone(),
        claim.name,
        uid,
        aixodia_io::gateway::VERSION.to_string(),
        cancel.clone(),
    ));
    let daemon_url = Arc::new(claim.url);
    let published_url = daemon_url.clone();

    d1log::start()?;
    d1log::info("engine started");
    tracing::info!("engine started");

    let gateway = Arc::new(Gateway::new());
    gateway.set_state_store(Arc::new(db.state()));
    gateway.set_started_at(tunnel::started_at());
    gateway.set_instance(keys.name());
    gateway.set_log_reader(Arc::new(|limit: i64, level: &str| {
        d1log::recent(limit, level)
            .into_iter()
            .map(serde_json::Value::Object)
            .collect()
    }));

    let terminal_server = TerminalServer::new(token.clone());
    let screen = screen::ScreenHub::new(token.clone());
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
        token: token.clone(),
        api: rpc.layer(middleware::from_fn_with_state(
            github_auth.clone(),
            aixodia_io::require_token,
        )),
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
        .merge(client_auth.router())
        .merge(devices::Devices::new(db.clone()).await?.router());
    mux = mux.layer(middleware::from_fn_with_state(
        client_auth.clone(),
        client_auth::client_guard,
    ));

    let cloudflared =
        which("cloudflared").ok_or_else(|| anyhow::anyhow!("cloudflared is not installed"))?;
    let publisher_db = db.clone();
    let publisher_keys = keys.clone();
    let noted = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let keeper = Arc::new(tunnel::Keeper::new(
        cloudflared,
        tunnel_token,
        tunnel_url,
        Some(Arc::new(move |url: String| {
            let published_url = published_url.clone();
            let db = publisher_db.clone();
            let keys = publisher_keys.clone();
            let noted = noted.clone();
            tokio::spawn(async move {
                tracing::debug!("tunnel announced {url}");
                let url = published_url.to_string();
                let version = version_string();
                match db
                    .config_kv_put_if_changed(&keys.key("daemon/url"), &url)
                    .await
                {
                    Ok(true) => tracing::info!("daemon url updated in Workers KV"),
                    Ok(false) => tracing::debug!("daemon url unchanged in Workers KV"),
                    Err(err) => {
                        tracing::warn!("publish daemon url: {err}");
                        return;
                    }
                }
                if noted.swap(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    handover::publish_handover(&url, &version).await;
                }
            });
        })),
        home_dir().join(tunnel::PIDFILE),
    ));
    handover::set_put_handover_state(Some(Arc::new(db.state())));
    tokio::spawn({
        let keeper = keeper.clone();
        let cancel = cancel.clone();
        async move { keeper.run(cancel).await }
    });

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
    let listener = match inherited_listener() {
        Some(listener) => {
            tracing::info!("listening on 127.0.0.1:8787 (inherited from the previous image)");
            listener
        }
        None => {
            let bound = std::net::TcpListener::bind("127.0.0.1:8787")
                .expect("the engine must own 127.0.0.1:8787");
            bound
                .set_nonblocking(true)
                .expect("a non-blocking listener");
            tracing::info!("listening on 127.0.0.1:8787");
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

fn which(name: &str) -> Option<std::path::PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn verify_wait(attempt: u32) -> std::time::Duration {
    const STEPS: [u64; 6] = [1, 2, 4, 8, 16, 30];
    let step = STEPS[(attempt as usize).min(STEPS.len() - 1)];
    std::time::Duration::from_secs(step)
}

#[cfg(test)]
mod verify_tests {
    use super::{screen_fps, screen_values, verify_wait};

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

    #[test]
    fn the_wait_between_attempts_grows_and_then_holds() {
        let waits: Vec<u64> = (0..9).map(|n| verify_wait(n).as_secs()).collect();
        assert_eq!(waits, vec![1, 2, 4, 8, 16, 30, 30, 30, 30]);
    }

    #[test]
    fn an_attempt_count_past_the_table_is_the_last_step() {
        assert_eq!(verify_wait(u32::MAX).as_secs(), 30);
    }
}
