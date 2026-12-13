//! One authenticated `/room` session. WebSocket owns session lifetime, control
//! and signaling; each application channel can independently use a DataChannel.

mod link;
mod pool;
mod rtc;
mod streams;
mod udp;
mod wire;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use link::Link;

pub use link::Event;
pub use udp::DirectUdp;
use wire::{Channel, Control, Packet, WINDOW};

pub struct Config {
    pub api: Router,
    pub term: Arc<aixodia_terminal::Server>,
    pub screen: Arc<aixodia_screen::ScreenHub>,
    pub shutdown: CancellationToken,
    /// Shared session token slot; the direct-UDP key derives from it.
    pub session_token: Arc<std::sync::Mutex<String>>,
    /// Direct-UDP socket bound once per process (fixed port), shared by
    /// the one live session instead of rebinding per session.
    pub direct: tokio::sync::OnceCell<Option<(udp::DirectUdp, std::net::SocketAddr)>>,
    /// Routes of the currently live session (tagged with its generation
    /// so a stale session cannot clear a newer one's routes).
    pub direct_routes: Arc<std::sync::Mutex<Option<(u64, [mpsc::Sender<Event>; 4])>>>,
    pub direct_recv_started: std::sync::atomic::AtomicBool,
    pub direct_session_gen: std::sync::atomic::AtomicU64,
    /// The live session: its own writer is woken to tell the phone it was
    /// replaced (close 4001) before the session is cancelled, plus that
    /// cancel handle and the start time. A new session takes the slot —
    /// unless another device is still live, in which case the newcomer is
    /// refused so its user can decide.
    pub direct_kick: Arc<
        std::sync::Mutex<
            Option<(
                Arc<tokio::sync::Notify>,
                CancellationToken,
                std::time::Instant,
            )>,
        >,
    >,
}

/// Mount behind the engine's authentication guard, which strips any external
/// verification header before checking the cookie or bearer.
pub fn router(cfg: Config) -> Router {
    Router::new()
        .route("/room", axum::routing::get(upgrade))
        .with_state(Arc::new(cfg))
}

/// Set by the phone only after its user confirmed taking the session over
/// from another device. Without it a newcomer is never allowed to evict
/// the live session — it is told the engine is occupied and the user
/// decides, instead of two apps kicking each other on a timer.
const TAKEOVER_HEADER: &str = "x-aixodia-takeover";

/// The room is pinned to one live phone: a newcomer is refused while
/// another device is still fresh, and only a confirmed takeover evicts it.
/// Closing with this code tells the newcomer "ask your user", not "retry".
const CLOSE_OCCUPIED: u16 = 4000;

/// Sent to the device whose session a takeover replaced. It must not ask
/// its own user to take the session back — that is a kick loop with extra
/// steps. It just says the session moved.
const CLOSE_REPLACED: u16 = 4001;

async fn upgrade(
    State(cfg): State<Arc<Config>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !headers.contains_key(aixodia_wsock::VERIFIED_HEADER) {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    }
    let takeover = headers.contains_key(TAKEOVER_HEADER);
    ws.max_frame_size(64 * 1024)
        .max_message_size(64 * 1024)
        .on_upgrade(move |socket| async move {
            if let Err(err) = serve(socket, cfg, takeover).await {
                tracing::debug!(%err, "room closed");
            }
        })
}

#[derive(Clone)]
struct WebSocketOut(mpsc::Sender<Message>);

impl WebSocketOut {
    async fn control(&self, control: Control) -> Result<()> {
        self.send(Message::Text(serde_json::to_string(&control)?))
            .await
    }

    async fn send(&self, message: Message) -> Result<()> {
        self.0.send(message).await?;
        Ok(())
    }
}

async fn serve(socket: WebSocket, cfg: Arc<Config>, takeover: bool) -> Result<()> {
    let shutdown = cfg.shutdown.child_token();
    let _close_children = shutdown.clone().drop_guard();
    let replaced = Arc::new(tokio::sync::Notify::new());
    let replaced_children = replaced.clone();
    // The room belongs to one phone at a time (the direct socket learns a
    // single peer). A newcomer is refused while another device holds the
    // session, so its user can decide instead of the two apps kicking each
    // other on a timer. Only a confirmed takeover evicts the holder.
    let previous = {
        let mut holder = cfg
            .direct_kick
            .lock()
            .map_err(|_| anyhow::anyhow!("holder lock poisoned"))?;
        let occupied = holder
            .as_ref()
            .is_some_and(|(_, token, _)| !token.is_cancelled());
        if occupied && !takeover {
            None
        } else {
            Some(holder.replace((
                replaced_children,
                shutdown.clone(),
                std::time::Instant::now(),
            )))
        }
    };
    let Some(previous) = previous else {
        let (mut sink, _) = socket.split();
        let _ = sink
            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                code: CLOSE_OCCUPIED,
                reason: "another device holds the session".into(),
            })))
            .await;
        return Ok(());
    };
    if let Some((previous, _, _)) = previous {
        // Wake the old session's own writer so it announces the takeover,
        // then give it a moment to flush before the token cancels it.
        previous.notify_one();
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let (mut sink, mut source) = socket.split();
    let (tx, mut rx) = mpsc::channel(4 * WINDOW);
    let out = WebSocketOut(tx);
    let direct = cfg
        .direct
        .get_or_init(|| async {
            let token = cfg
                .session_token
                .lock()
                .map(|token| token.clone())
                .unwrap_or_default();
            udp::DirectUdp::bind(udp::derive_key(&token)).await
        })
        .await;
    if let Some((direct, _)) = direct.as_ref() {
        direct.clear_peer();
    }
    let direct_handle = direct.as_ref().map(|(direct, _)| direct.clone());
    let udp_endpoint = direct.as_ref().map(|(_, addr)| addr.to_string());
    let queues: Vec<(mpsc::Sender<Event>, mpsc::Receiver<Event>)> = (0..Channel::ALL.len())
        .map(|_| mpsc::channel(4 * WINDOW))
        .collect();
    let channels: [mpsc::Sender<Event>; 4] = queues
        .iter()
        .map(|(events, _)| events.clone())
        .collect::<Vec<_>>()
        .try_into()
        .expect("one queue per channel");
    // Punched transports are shared: dialing one path per channel made rpc
    // wait on its own handshake while term and screen were already direct.
    let pool = pool::Pool::spawn(out.clone(), channels.clone(), shutdown.clone());
    for (channel, (_, inbox)) in Channel::ALL.into_iter().zip(queues) {
        let link = Link::new(
            channel,
            cfg.clone(),
            out.clone(),
            pool.clone(),
            direct_handle.clone(),
        );
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = shutdown.cancelled() => {}
                result = link.run(inbox) => {
                    if let Err(err) = result {
                        tracing::debug!(%err, ?channel, "room channel closed");
                    }
                    shutdown.cancel();
                }
            }
        });
    }
    if let Some((direct, _)) = direct.as_ref() {
        if !cfg
            .direct_recv_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            // Process-lifetime tasks on the root shutdown token, NOT this
            // session's child token: tying them to the first session made
            // them die with it, leaving the bound socket unread forever.
            direct
                .clone()
                .spawn_recv(cfg.direct_routes.clone(), cfg.shutdown.clone());
            direct.clone().spawn_keepalive(cfg.shutdown.clone());
        }
    }
    let session_gen = cfg
        .direct_session_gen
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1;
    if let Ok(mut routes) = cfg.direct_routes.lock() {
        *routes = Some((session_gen, channels.clone()));
    }
    let read = async {
        while let Some(message) =
            tokio::time::timeout(Duration::from_secs(75), source.next()).await?
        {
            let (channel, event) = match message? {
                Message::Close(_) => break,
                Message::Binary(bytes) => {
                    let (channel, seq, packet) = Packet::decode(bytes.into())?;
                    (channel, Event::Packet(seq, packet))
                }
                Message::Text(text) => {
                    let msg: Control = serde_json::from_str(&text)?;
                    // Dialing belongs to the transport pool, not to a
                    // channel: an offer, a candidate or a hang-up is about a
                    // path that carries every channel at once.
                    if matches!(
                        msg,
                        Control::Offer { .. } | Control::Ice { .. } | Control::Down { .. }
                    ) {
                        pool.control(msg).await?;
                        continue;
                    }
                    let Some(channel) = msg.client_channel() else {
                        bail!("unexpected room control");
                    };
                    (channel, Event::Control(msg))
                }
                Message::Ping(_) | Message::Pong(_) => continue,
            };
            if let Err(err) = channels[channel as usize].try_send(event) {
                // A per-channel queue only fills when one channel's traffic
                // outruns its link: rpc carries every HTTP call and takes the
                // phone's candidate spray, so it is the one that hits this.
                // Failing the read loop there tore down the whole room
                // mid-handshake (and with it every channel's dial). A
                // candidate is a best-effort hint and can be dropped;
                // everything else waits for room so no packet is lost.
                match err.into_inner() {
                    Event::Control(Control::Ice { .. }) => {
                        tracing::debug!(?channel, "room ICE candidate dropped, channel busy");
                    }
                    event => match tokio::time::timeout(
                        Duration::from_secs(10),
                        channels[channel as usize].send(event),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => bail!("room channel closed"),
                        Err(_) => bail!("room channel stalled"),
                    },
                }
            }
        }
        Ok(())
    };
    let write = async {
        let hello = serde_json::to_string(&Control::Hello { version: 1 })?;
        sink.send(Message::Text(hello)).await?;
        if let Some(addr) = udp_endpoint {
            let endpoint = serde_json::to_string(&Control::UdpEndpoint { addr })?;
            sink.send(Message::Text(endpoint)).await?;
        }
        let period = Duration::from_secs(20);
        let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        loop {
            let message = tokio::select! {
                Some(message) = rx.recv() => message,
                _ = ping.tick() => Message::Ping(Vec::new()),
                _ = replaced.notified() => {
                    // A takeover names the evicted phone's fate; a plain drop
                    // does not. Sending it from the writer is the only place
                    // the sink is still owned when the session ends.
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        sink.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                            code: CLOSE_REPLACED,
                            reason: "another device took the session".into(),
                        }))),
                    )
                    .await;
                    return Ok(());
                }
                _ = shutdown.cancelled() => return Ok(()),
            };
            tokio::time::timeout(Duration::from_secs(15), sink.send(message)).await??;
        }
    };
    let result = tokio::select! {
        result = read => result,
        result = write => result,
        _ = shutdown.cancelled() => Ok(()),
    };
    if let Ok(mut routes) = cfg.direct_routes.lock() {
        if routes.as_ref().is_some_and(|(gen, _)| *gen == session_gen) {
            *routes = None;
        }
    }
    result
}
