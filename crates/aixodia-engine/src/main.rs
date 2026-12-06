//! aixodia-engine: the engine binary.
//!
//! Port of the Go `main` package: verify the token, open D1, build the gateway,
//! the run manager, the phone hub and the terminal, serve them on
//! `127.0.0.1:8787`, put a Cloudflare Named Tunnel in front, and publish its
//! stable endpoint through Workers KV.

mod auth_gate;
mod client_auth;
mod d1log;
mod devices;
mod handover;
mod instance;
mod provision;
mod registry;
mod screen;
mod tunnel;
mod update_api;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use aixodia_config as config;
use aixodia_db::Client as DbClient;
use aixodia_io::gateway::SessionStore;
use aixodia_io::Gateway;
use aixodia_mobile::{ChatCall, ChatResult, Hub};
use aixodia_run::{ChatExecutor, ChatJob, D1Store, Manager, SseSink};
use aixodia_selfupdate as selfupdate;
use aixodia_session::D1;
use aixodia_terminal::Server as TerminalServer;
use aixodia_tools::run::tools_with;

use handover::UnfinishedStore;
use tunnel::{now_unix, version_string};

/// Counts the turns the phone hub is running. A deploy waits for zero.
static ACTIVE_CHATS: AtomicI64 = AtomicI64::new(0);

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async_main());
}

async fn async_main() {
    // Info by default. `AIXODIA_LOG=debug` (or `aixodia_wayland=debug` for one
    // crate) is how a compositor that draws the wrong thing gets diagnosed
    // without a rebuild: a picture is the last thing to say what went wrong.
    let filter = tracing_subscriber::EnvFilter::try_from_env("AIXODIA_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    tunnel::set_started_at(now_unix());

    if std::env::args().nth(1).as_deref() == Some("update") {
        std::process::exit(update_once().await);
    }

    // The shell holder: the engine starts this binary again to own a terminal's
    // pty, so the shell is not a child of the engine's lifetime and survives it.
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
    // Every machine keeps its tunnel credentials and its published URL under its
    // own key, so several engines can share one Workers KV namespace, one
    // Cloudflare account and one public domain without overwriting each other.
    let keys = instance::Keys::for_this_machine()?;
    tracing::info!(
        "machine {}; state {}",
        keys.name(),
        aixodia_state::state_dir().display()
    );

    // The socket comes first, before anything that talks to the network.
    //
    // An update replaces this image with `execve`, and the image it replaces
    // held the listening socket. Taking the port over is therefore the very
    // first thing the new image has to do: every check and read below crosses
    // the tunnel and costs seconds, and doing them first left the port
    // unaccepted for as long as they took — which the phone saw as the engine
    // being gone, even though the swap itself had no gap at all.
    let listener = listen();

    // Start answering on the inherited socket before reading any configuration.
    //
    // The reads below cross the tunnel and take tens of seconds together. Until
    // this process calls `accept`, a request that arrived during the `execve`
    // sits in the accept queue unanswered, and the phone reads that silence as
    // the engine being gone. So the routes are served through a slot that holds
    // the real router once it is built: `/healthz` answers from the first
    // instant (that is the request the tunnel watches), anything else is told
    // plainly that the engine is still starting rather than left to time out.
    let routes: SharedRoutes = Arc::new(tokio::sync::RwLock::new(None));
    let booting = routes.clone();
    let boot_instance = keys.name().to_string();
    // Filled in once the registry has given this engine its public name; until
    // then the engine answers on its own routes only.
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

    // A verification that failed is not a verdict, and it is not a reason to die.
    //
    // Measured 2026-12-03 15:22 on instabox-alpha: the engine logged
    // "CF_TOKEN could not be verified: db: /accounts failed: Invalid access token"
    // and exited with status 1, and the same token from the same machine answered
    // 200 on /accounts a minute later. One refused answer therefore left that
    // machine dark for eighteen minutes — no heartbeat, nothing to switch to, a card
    // that says offline with no way to know why. So the asking goes on with a wait
    // that grows, and every attempt says what it was told: a token that is really
    // wrong says so every thirty seconds in the log, which is how an operator finds
    // it, instead of once and then silence.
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
    if let Err(err) = db.verify_kv().await {
        tracing::warn!("provider kv: {err}");
    }
    db.verify_config_kv().await?;

    // GitHub bearer allowlist is operator configuration in AIXODIA_CONFIG.
    // Missing/empty fails closed; KV read errors abort startup rather than silently
    // turning a configuration failure into an authorization failure.
    let github_users = db
        .config_kv_get("client/allowed_users")
        .await?
        .unwrap_or_default();
    let github_auth = std::sync::Arc::new(aixodia_io::GitHubAuth::new(&github_users));

    // Browser clients no longer go through the dashboard Worker: the engine
    // issues its own short-lived token and answers CORS preflights itself.
    // ALLOWED_* fall back to Workers KV AIXODIA_CONFIG, so verify the db first.
    let client_auth = client_auth::ClientAuth::from_kv(&db).await?;
    // Pulls the Worker's live token set before answering requests, then keeps it
    // current every minute so a token issued while this process was down still
    // works (see auth_system.md's sync rules).
    client_auth.spawn_sync_task();
    // A machine's tunnel and hostname are its own to create. The first start on a
    // fresh host used to fail here with a missing Workers KV key, which is a
    // provisioning step dressed up as an error; now the missing keys are the
    // reason to make them.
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

    // The public name this engine answers under: `https://<tunnel host>/<name>/…`.
    // It is claimed in the shared `engines` table, so a second machine with the
    // same desired name gets `-1` rather than a second row with one id.
    let origin_host = parsed_tunnel_url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("tunnel_url has no host"))?
        .to_string();
    // A stable per-installation uid distinguishes this engine from a clone that
    // shares the same machine id, KV keys and tunnel. claim() refuses to start
    // if another live uid already owns this host.
    let uid = registry::local_uid()?;
    // The row's url is the gateway front door, not this tunnel's hostname: a
    // client that dials the origin is stopped by the Access app in front of it.
    let gateway = registry::gateway_base();
    let claim = registry::claim(&db, &origin_host, &gateway, keys.name(), &uid).await?;
    tracing::info!("public name {} at {}", claim.name, claim.url);
    // From here on every request is also served under `/name/…`, which is the
    // address a client is given: it survives a rename and needs no hostname of
    // its own.
    let _ = public_name.set(claim.name.clone());
    // From this moment the registry knows this engine is alive, and keeps
    // knowing for as long as the task runs.
    tokio::spawn(registry::heartbeat(
        db.clone(),
        claim.name,
        uid,
        aixodia_io::gateway::VERSION.to_string(),
        cancel.clone(),
    ));
    // What the app is told. The tunnel's own hostname is only the Worker's way
    // in, so announcing it would hand a client an address it may not use.
    let daemon_url = Arc::new(claim.url);
    let published_url = daemon_url.clone();

    d1log::start()?;
    d1log::info("engine started");
    tracing::info!("engine started");

    let store = Arc::new(D1::new(db.clone()));
    store.ensure_turns(SESSION_SCHEMA).await;
    let objectives = Arc::new(aixodia_goals::D1::new(db.clone()));
    objectives.ensure(GOALS_SCHEMA).await;
    config::set_store(Some(Arc::new(config::Store::new(Arc::new(db.kv())))));

    spawn_config_reloader(cancel.clone(), db.clone());

    let registry = Arc::new(aixodia_provider::Registry::new());
    let tools = tools_with(Some(objectives.clone() as Arc<dyn aixodia_goals::Store>));
    let gateway = Arc::new(Gateway::new(
        store.clone() as Arc<dyn SessionStore>,
        registry,
        tools,
    ));
    gateway.set_objective_store(objectives.clone() as Arc<dyn aixodia_goals::Store>);
    gateway.set_state_store(Arc::new(db.state()));
    gateway.set_started_at(tunnel::started_at());
    gateway.set_instance(keys.name());
    gateway.set_log_reader(Arc::new(|limit: i64, level: &str| {
        d1log::recent(limit, level)
            .into_iter()
            .map(Value::Object)
            .collect()
    }));
    gateway.set_upload_dir(upload_dir());

    let executor = Arc::new(GatewayExecutor {
        gateway: gateway.clone(),
    });
    let runs = Arc::new(Manager::new(Arc::new(D1Store::new(db.clone())), executor));
    runs.start().await?;

    let hub = Arc::new(Hub::new());
    let chat = chat_func(gateway.clone());
    let terminal_server = TerminalServer::new(token.clone());
    // The screen is a hub per process, like the terminal server: one display,
    // one capture, however many phones are looking at it.
    let screen = screen::ScreenHub::new(token.clone());
    // The rate and browser are local settings. The launcher unsets every
    // `AIXODIA_*` variable before starting the engine, so keep them beside its
    // other state. A client can still override the default frame rate.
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
    // The second door onto the display: a stock VNC viewer, on loopback, with no
    // password of its own. The app's own socket stays the faster path; this one
    // exists so a viewer somebody already has can be used without installing
    // anything. It is loopback because RFB's unauthenticated mode is exactly
    // that, and a display on a public interface is an open desktop.
    //
    // The settings come from a file first, because the launcher unsets every
    // `AIXODIA_*` variable before it execs the engine — a shell variable cannot
    // reach a supervised engine — and from the environment second, for a
    // hand-run one.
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
            // Loopback is the default because RFB's `None` security type is no
            // password at all. An operator who wants a LAN viewer — or who wants to
            // measure one — says so, and is told what they just did.
            let host = vnc
                .host
                .clone()
                .or_else(|| std::env::var("AIXODIA_RFB_HOST").ok())
                .filter(|host| !host.trim().is_empty())
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if host != "127.0.0.1" && host != "localhost" && host != "::1" {
                tracing::warn!(
                "vnc (RFB) on {host}: no password, so anyone who can reach that address can use this desktop"
            );
            }
            // A recorded stream is how another client's behaviour gets measured —
            // its speed, its thresholds, its timing — instead of guessed at from its
            // documentation.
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
    // The shells a previous engine left in their holders are still running: take
    // them back before serving, so a phone's tab reattaches to the shell it had
    // instead of being told the engine holds nothing.
    terminal.resume();

    // The phone can ask for an update but cannot signal this process, so
    // `POST /api/update` wakes the install loop through this instead of the
    // loop waiting out its tick after a button press.
    let update_wake = Arc::new(tokio::sync::Notify::new());

    // The relay dispatches rpc frames through this in-process mux, exactly as
    // the phone's direct HTTP calls reach the same routes.
    let rpc = gateway
        .router()
        .merge(aixodia_run::router(runs.clone()))
        .merge(screen::router(screen.clone()))
        .merge(terminal.router())
        .merge(update_api::router(update_wake.clone()));
    let relay_cfg = Arc::new(aixodia_relay::Config {
        token: token.clone(),
        api_token: token.clone(),
        hub: hub.clone(),
        chat: chat.clone(),
        api: rpc.layer(middleware::from_fn_with_state(
            github_auth.clone(),
            aixodia_io::require_token,
        )),
        term: terminal.clone(),
    });

    let hub_for_ws = hub.clone();
    let token_for_ws = token.clone();
    let chat_for_ws = chat.clone();
    let mut mux = gateway
        .router()
        .merge(aixodia_run::router(runs.clone()))
        .merge(screen::router(screen.clone()))
        .merge(terminal.router())
        .merge(aixodia_relay::router(relay_cfg))
        .merge(update_api::router(update_wake.clone()))
        .merge(client_auth.router())
        .merge(devices::Devices::new(db.clone()).await?.router())
        .route(
            "/ws",
            get(move |request: axum::extract::Request| {
                let hub = hub_for_ws.clone();
                let token = token_for_ws.clone();
                let chat = chat_for_ws.clone();
                async move { aixodia_mobile::handler(request, hub, token, chat) }
            }),
        );
    mux = mux.layer(middleware::from_fn_with_state(
        client_auth.clone(),
        client_auth::client_guard,
    ));

    // Publish the stable Named Tunnel URL only after cloudflared has registered
    // an edge connection. The hostname and origin route are configured in Cloudflare.
    let cloudflared =
        which("cloudflared").ok_or_else(|| anyhow::anyhow!("cloudflared is not installed"))?;
    let publisher_db = db.clone();
    let publisher_keys = keys.clone();
    let publisher_hub = hub.clone();
    let noted = Arc::new(AtomicI64::new(0));
    let keeper = Arc::new(tunnel::Keeper::new(
        cloudflared,
        tunnel_token,
        tunnel_url,
        Some(Arc::new(move |url: String| {
            let published_url = published_url.clone();
            let db = publisher_db.clone();
            let keys = publisher_keys.clone();
            let hub = publisher_hub.clone();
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
                let _ = hub
                    .broadcast_daemon(&url, &version, tunnel::started_at(), true)
                    .await;
                if noted.swap(1, Ordering::SeqCst) == 0 {
                    handover::publish_handover(&url).await;
                }
            });
        })),
        home_dir().join(tunnel::PIDFILE),
    ));
    handover::set_session_store(Some(store.clone() as Arc<dyn UnfinishedStore>));
    handover::set_put_handover_state(Some(Arc::new(db.state())));
    tokio::spawn({
        let keeper = keeper.clone();
        let cancel = cancel.clone();
        async move { keeper.run(cancel).await }
    });

    aixodia_io::auto_backup::spawn(gateway.clone(), cancel.clone());

    // What "safe to replace this image" means: no turn is being answered and no
    // run is being driven. Both are work whose result is owed to someone still
    // connected, and an exec ends it mid-answer.
    //
    // A write queued to D1 deliberately does not count. Waiting for one was
    // wrong twice over: `execve` ends the runtime whether or not the queue is
    // empty, so waiting only moves the loss later instead of preventing it, and
    // a D1 call that hangs left the condition false forever with nothing else
    // running — an engine that could then never be updated at all. The queue is
    // drained on shutdown, where the engine can afford to wait, and a queued
    // write lost to an update is the history of a turn whose answer the caller
    // already has.
    let idle = {
        let runs = runs.clone();
        move || ACTIVE_CHATS.load(Ordering::SeqCst) == 0 && runs.active() == 0
    };
    // Updates install only while no chat is in flight, and always as an
    // in-place exec, so the pid never changes. Nothing polls the release page:
    // an install happens when `aixodia update` signals this process, and not
    // otherwise. A scheduled check replaced the running binary underneath
    // whoever was connected — a terminal asking for a ticket during the swap
    // got no answer and the screen read that as the engine being gone.
    let update_idle = idle.clone();
    let _update = selfupdate::notify_update(idle);
    let update_loop_wake = update_wake.clone();
    let _update_loop = tokio::spawn(async move {
        // A request queued while a chat was in flight has to get its moment:
        // nothing else calls `apply_pending` except the end of a chat, and a
        // machine whose chat has been quiet for hours would wait forever. This
        // loop does not poll the release page — it only checks in when a queue
        // exists, so an idle install is still driven by `aixodia update` and
        // never by the clock.
        loop {
            // Either the clock, or a phone that has just asked for an update and
            // should not have to wait out the rest of a tick for it.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = update_loop_wake.notified() => {}
            }
            if selfupdate::is_pending() && update_idle() {
                selfupdate::apply_pending().await;
            }
        }
    });

    // Every route is up; the requests that were waiting in the accept queue are
    // answered by the real router from this point on.
    *routes.write().await = Some(mux);
    tracing::info!("routes installed");

    // A run the previous image left behind still reads as "running" until this
    // statement lands, and it takes seconds here: it is one `UPDATE` over the
    // tunnel. Nothing a client waits for depends on its answer, so it is sent
    // now that requests are already being served instead of holding the phone on
    // "engine is starting" while it runs. The cutoff is this process's own start,
    // because a turn accepted during these seconds is this image's to finish.
    tokio::spawn({
        let runs = runs.clone();
        let started_at = tunnel::started_at();
        async move {
            let began = std::time::Instant::now();
            runs.interrupt_stale(started_at).await;
            tracing::info!(
                elapsed_ms = began.elapsed().as_millis() as u64,
                "stale runs marked interrupted"
            );
        }
    });

    tokio::select! {
        result = &mut serving_task => {
            match result {
                Ok(served) => served?,
                Err(err) => return Err(err.into()),
            }
        }
        _ = cancel.cancelled() => {
            // Stop the turns this process owns before waiting for connections,
            // and give a wedged SSE stream the same five seconds Go does.
            runs.close();
            let _ = tokio::time::timeout(Duration::from_secs(5), &mut serving_task).await;
        }
    }
    // A turn can answer while its rows are still on their way to D1, and those
    // writes belong to this process: an exit must not take the catch-up with it.
    let _ = tokio::time::timeout(Duration::from_secs(5), gateway.await_all_backups()).await;
    Ok(())
}

/// One chat turn through the gateway's HTTP chat route, in process, exactly as
/// Go's `chatViaGateway` does. The phone socket and the API share routing,
/// history and persistence.
/// The router the listening socket dispatches to, empty until it is built.
///
/// The socket has to accept before the engine has read its configuration, so the
/// accept loop is started with a stand-in and given the real router through this
/// slot once every route exists.
type SharedRoutes = Arc<tokio::sync::RwLock<Option<Router>>>;

/// Takes the port this process must answer on, as early as possible.
///
/// An inherited socket is adopted as-is; otherwise the port is bound here. Called
/// before the configuration reads so an update's new image is accept-ready
/// immediately rather than after the network round-trips those reads need.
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
    // An update carries this socket across the swap, so the port is never
    // unbound: requests arriving during the `execve` wait in the accept queue
    // instead of being refused.
    {
        use std::os::unix::io::AsRawFd as _;
        selfupdate::keep_listener_across_update(listener.as_raw_fd());
    }
    listener
}

/// The env var naming the listener an update handed over.
const HANDOVER_LISTENER_ENV: &str = "AIXODIA_HANDOVER_LISTENER_FD";

/// Takes the listening socket this process inherited, if any.
///
/// An update replaces this process with `execve`, which closes every descriptor
/// not marked to survive it. The socket therefore has to be both marked and
/// described to the next image, and it is the *same* kernel socket either way:
/// connections queued while the swap happened are still there to accept, so no
/// request is refused.
fn inherited_listener() -> Option<tokio::net::TcpListener> {
    use std::os::unix::io::FromRawFd as _;

    let raw: std::os::unix::io::RawFd = std::env::var(HANDOVER_LISTENER_ENV).ok()?.parse().ok()?;
    // The variable must not leak into anything this image starts.
    std::env::remove_var(HANDOVER_LISTENER_ENV);
    if raw < 0 || !is_listening_socket(raw) {
        // A name that does not describe a listening socket is an inheritance
        // that did not happen — a launcher that copied the environment, or a
        // shell that exported it. Adopting the number anyway would take over
        // whatever descriptor now holds it, and a closed one would make the
        // bind below fail with "address already in use" for a port nothing
        // listens on.
        return None;
    }
    // The descriptor was made inheritable so it could cross the `execve` that
    // replaced the previous image, and that flag is still on it. Every process
    // this one starts would inherit a listening socket it has no business
    // holding — a shell a user types into would be able to accept on the engine's
    // port. It is closed again here now that the handover is over.
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
    // SAFETY: the descriptor was just verified to be a listening socket of this
    // process, and nothing else owns it here. `from_raw_fd` takes ownership, so
    // it is closed when the listener is dropped.
    let std_listener = unsafe { std::net::TcpListener::from_raw_fd(raw) };
    if std_listener.set_nonblocking(true).is_err() {
        return None;
    }
    tokio::net::TcpListener::from_std(std_listener).ok()
}

/// Whether `fd` is this process's listening TCP socket.
///
/// The kernel answers both questions, so an inherited number is never trusted on
/// its own: `SO_ACCEPTCONN` says it is listening, and a successful
/// `getsockname` on a TCP socket says it is the right kind of descriptor.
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

fn chat_func(gateway: Arc<Gateway>) -> aixodia_mobile::ChatFunc {
    Arc::new(move |call: ChatCall| {
        let gateway = gateway.clone();
        Box::pin(async move {
            ACTIVE_CHATS.fetch_add(1, Ordering::SeqCst);
            let result = chat_once(gateway, call).await;
            ACTIVE_CHATS.fetch_sub(1, Ordering::SeqCst);
            // A turn that ends is the only moment a queued update can run, now
            // that nothing polls the release page. It costs one HTTP request
            // when the queue is empty, and is skipped entirely when it is not.
            let _ = selfupdate::apply_pending().await;
            result
        })
    })
}

async fn chat_once(gateway: Arc<Gateway>, call: ChatCall) -> Result<ChatResult, String> {
    let attachments: Vec<Value> = call
        .attachments
        .iter()
        .map(|a| json!({"path": a.path, "name": a.name, "mime": a.mime}))
        .collect();
    let messages = if call.retry {
        Vec::new()
    } else {
        vec![json!({"role": "user", "content": call.text})]
    };
    let body = serde_json::to_vec(&json!({
        "session_id": call.session_id,
        "stream": true,
        "append": true,
        "retry": call.retry,
        "messages": messages,
        "attachments": attachments,
    }))
    .map_err(|err| err.to_string())?;

    let response = aixodia_io::chat::chat(State(gateway.clone()), Bytes::from(body)).await;

    let mut result = ChatResult::default();
    if response.status() != axum::http::StatusCode::OK {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .map_err(|err| err.to_string())?;
        return Err(format!(
            "chat {}: {}",
            status.as_u16(),
            String::from_utf8_lossy(&bytes).trim()
        ));
    }

    let mut pending: Vec<u8> = Vec::new();
    let mut full = String::new();
    let mut in_tokens = 0i64;
    let mut out_tokens = 0i64;
    let mut stream_error = String::new();
    let mut stream = response.into_body().into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| err.to_string())?;
        pending.extend_from_slice(&chunk);
        while let Some(index) = find(&pending, b"\n\n") {
            let event: Vec<u8> = pending.drain(..index + 2).collect();
            let Some(data) = event.strip_prefix(b"data: ") else {
                continue;
            };
            let data = data.strip_suffix(b"\n\n").unwrap_or(data);
            if data == b"[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(data) else {
                continue;
            };
            if let Some(turns) = value.get("turns").and_then(Value::as_array) {
                for turn in turns {
                    if let Ok(turn) = serde_json::from_value(turn.clone()) {
                        result.turns.push(turn);
                    }
                }
            }
            if let Some(turn) = value.get("turn") {
                if let Ok(turn) = serde_json::from_value(turn.clone()) {
                    result.answer = turn;
                }
                result.turns_synced = value
                    .get("turns_synced")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
            if let Some(error) = value
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
            {
                stream_error = error.to_string();
                continue;
            }
            if let Some(usage) = value.get("usage") {
                in_tokens = usage
                    .get("prompt_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(in_tokens);
                out_tokens = usage
                    .get("completion_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(out_tokens);
            }
            if let Some(choices) = value.get("choices").and_then(Value::as_array) {
                for choice in choices {
                    if let Some(text) = choice
                        .get("delta")
                        .and_then(|delta| delta.get("content"))
                        .and_then(Value::as_str)
                    {
                        if !text.is_empty() {
                            full.push_str(text);
                            (call.on_delta)(text);
                        }
                    }
                }
            }
            if let Some(tool) = value.get("tool_event").and_then(Value::as_object) {
                let event = aixodia_mobile::ToolEvent {
                    stage: string_field(tool, "stage"),
                    name: string_field(tool, "name"),
                    call_id: string_field(tool, "call_id"),
                    arguments: string_field(tool, "arguments"),
                    text: string_field(tool, "text"),
                    is_error: tool
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    duration_ms: tool.get("duration_ms").and_then(Value::as_i64).unwrap_or(0),
                    round: tool.get("round").and_then(Value::as_i64).unwrap_or(0),
                    state: string_field(tool, "state"),
                    prompt_tokens: tool
                        .get("prompt_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    completion_tokens: tool
                        .get("completion_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    cache_read_tokens: tool
                        .get("cache_read_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    cache_write_tokens: tool
                        .get("cache_write_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    reasoning_tokens: tool
                        .get("reasoning_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    input_includes_cache: tool
                        .get("input_includes_cache")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                (call.on_tool)(event);
            }
        }
    }
    if !stream_error.is_empty() {
        return Err(format!("chat: {stream_error}"));
    }
    if result.answer.text.is_empty() && result.answer.seq == 0 {
        result.answer.text = full;
        result.answer.input_tokens = in_tokens;
        result.answer.output_tokens = out_tokens;
    }
    Ok(result)
}

fn string_field(map: &serde_json::Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The gateway's executor for a run: it writes the same SSE stream into the
/// run's sink, so the run API and a direct client see one implementation.
struct GatewayExecutor {
    gateway: Arc<Gateway>,
}

#[async_trait::async_trait]
impl ChatExecutor for GatewayExecutor {
    async fn execute(
        &self,
        job: ChatJob,
        sink: Arc<SseSink>,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let messages = if job.retry {
            Vec::new()
        } else {
            vec![json!({"role": "user", "content": job.message})]
        };
        let attachments: Vec<Value> = job
            .attachments
            .iter()
            .map(|a| json!({"path": a.path, "name": a.name, "mime": a.mime}))
            .collect();
        let body = serde_json::to_vec(&json!({
            "session_id": job.session_id,
            "stream": true,
            "append": true,
            "retry": job.retry,
            "messages": messages,
            "attachments": attachments,
        }))
        .map_err(|err| err.to_string())?;
        let response = tokio::select! {
            response = aixodia_io::chat::chat(
                State(self.gateway.clone()),
                Bytes::from(body),
            ) => response,
            _ = cancel.cancelled() => return Err("cancelled".to_string()),
        };
        sink.write_header(response.status().as_u16());
        let mut stream = response.into_body().into_data_stream();
        loop {
            let next = tokio::select! {
                chunk = stream.next() => chunk,
                _ = cancel.cancelled() => return Err("cancelled".to_string()),
            };
            match next {
                Some(Ok(chunk)) => sink.write(&chunk),
                Some(Err(err)) => return Err(err.to_string()),
                None => return Ok(()),
            }
        }
    }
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

fn spawn_config_reloader(cancel: CancellationToken, db: DbClient) {
    tokio::spawn(async move {
        let load = |db: DbClient| {
            let db = db.clone();
            async move {
                if !db.kv_ready() {
                    if let Err(err) = db.verify_kv().await {
                        tracing::warn!("kv: {err}");
                        return;
                    }
                }
                if let Err(err) = aixodia_config::load_config().await {
                    tracing::warn!("config: {err}");
                }
            }
        };
        load(db.clone()).await;
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = ticker.tick() => load(db.clone()).await,
            }
        }
    });
}

/// The version of the `chat_turns` columns this image needs. Bump it whenever
/// the DDL in `aixodia_session::D1::ensure_turns` changes: the statements only
/// run on a machine that has not recorded this version. Every image after that
/// answers from `~/.aixodia/schema.json` and never asks D1 again.
const SESSION_SCHEMA: &str = "1";

/// The version of the `objectives` table this image needs. Bump it whenever the
/// DDL in `aixodia_goals::D1::ensure` changes.
const GOALS_SCHEMA: &str = "1";

/// Values from `screen.conf`, with `#` starting a comment.
fn screen_values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> {
    text.lines().filter_map(move |line| {
        let (name, value) = line.split('#').next()?.trim().split_once('=')?;
        (name == key).then_some(value.trim())
    })
}

fn screen_fps(text: &str) -> Option<u32> {
    screen_values(text, "fps").find_map(|value| value.parse().ok())
}

/// The engine's local state directory. The keeper records only its child
/// cloudflared pid here so an in-place executable update can reap an old tunnel.
fn home_dir() -> std::path::PathBuf {
    aixodia_state::state_dir()
}

fn upload_dir() -> String {
    home_dir().join("uploads").to_string_lossy().into_owned()
}

fn which(name: &str) -> Option<std::path::PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// How long a boot waits before asking Cloudflare about its token again.
///
/// The steps are seconds and they stop growing: a machine that cannot verify its
/// token is a machine whose log is read at some point, and a wait that doubled for
/// ever would make that reading rarer than the problem.
fn verify_wait(attempt: u32) -> std::time::Duration {
    const STEPS: [u64; 6] = [1, 2, 4, 8, 16, 30];
    let step = STEPS[(attempt as usize).min(STEPS.len() - 1)];
    std::time::Duration::from_secs(step)
}

#[cfg(test)]
mod verify_tests {
    use super::{screen_fps, screen_values, verify_wait};

    /// The rate is read from its line, comments and blanks are ignored, and a
    /// missing or unreadable value leaves the default alone.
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

    /// The wait grows, and then it stays where it is: an attempt every thirty
    /// seconds is a log an operator can still read.
    #[test]
    fn the_wait_between_attempts_grows_and_then_holds() {
        let waits: Vec<u64> = (0..9).map(|n| verify_wait(n).as_secs()).collect();
        assert_eq!(waits, vec![1, 2, 4, 8, 16, 30, 30, 30, 30]);
        assert!(
            waits.windows(2).all(|pair| pair[0] <= pair[1]),
            "never shorter than the wait before it: {waits:?}"
        );
    }

    /// A very large attempt count does not index past the table: an engine that
    /// has been retrying for a day must still be asked for a number.
    #[test]
    fn an_attempt_count_past_the_table_is_the_last_step() {
        assert_eq!(verify_wait(u32::MAX).as_secs(), 30);
    }
}
