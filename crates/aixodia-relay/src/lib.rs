//! One authenticated `/room` session. WebSocket owns session lifetime, control
//! and signaling; each application channel can independently use a DataChannel.

mod link;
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
}

/// Mount behind the engine's authentication guard, which strips any external
/// verification header before checking the cookie or bearer.
pub fn router(cfg: Config) -> Router {
    Router::new()
        .route("/room", axum::routing::get(upgrade))
        .with_state(Arc::new(cfg))
}

async fn upgrade(
    State(cfg): State<Arc<Config>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !headers.contains_key(aixodia_wsock::VERIFIED_HEADER) {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    }
    ws.max_frame_size(64 * 1024)
        .max_message_size(64 * 1024)
        .on_upgrade(move |socket| async move {
            if let Err(err) = serve(socket, cfg).await {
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

async fn serve(socket: WebSocket, cfg: Arc<Config>) -> Result<()> {
    let shutdown = cfg.shutdown.child_token();
    let _close_children = shutdown.clone().drop_guard();
    let (mut sink, mut source) = socket.split();
    let (tx, mut rx) = mpsc::channel(4 * WINDOW);
    let out = WebSocketOut(tx);
    // One UDP socket per room session: a process-wide socket with a
    // single learned peer cross-delivers packets when two phones share
    // this engine at once (the other phone's replies never arrive).
    let direct = {
        let token = cfg
            .session_token
            .lock()
            .map(|token| token.clone())
            .unwrap_or_default();
        udp::DirectUdp::bind(udp::derive_key(&token)).await
    };
    let direct_handle = direct.as_ref().map(|(direct, _)| direct.clone());
    let udp_endpoint = direct.as_ref().map(|(_, addr)| addr.to_string());
    let channels = Channel::ALL.map(|channel| {
        let (events, inbox) = mpsc::channel(4 * WINDOW);
        let link = Link::new(
            channel,
            cfg.clone(),
            out.clone(),
            events.clone(),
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
        events
    });
    if let Some((direct, _)) = &direct {
        direct
            .clone()
            .spawn_recv(channels.clone(), shutdown.clone());
        direct.clone().spawn_probe(shutdown.clone());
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
                    let Some(channel) = msg.client_channel() else {
                        bail!("unexpected room control");
                    };
                    (channel, Event::Control(msg))
                }
                Message::Ping(_) | Message::Pong(_) => continue,
            };
            channels[channel as usize].try_send(event)?;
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
            };
            tokio::time::timeout(Duration::from_secs(15), sink.send(message)).await??;
        }
    };
    tokio::select! {
        result = read => result,
        result = write => result,
        _ = shutdown.cancelled() => Ok(()),
    }
}
