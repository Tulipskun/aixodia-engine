//! The room: the one authenticated session a phone holds with this engine.
//!
//! `/room` is a WebSocket that owns the session's lifetime, its control
//! channel and its signalling. Every application channel (rpc, terminal,
//! screen, files) starts on that WebSocket and may move itself to a direct
//! path — a WebRTC DataChannel or the engine's own UDP socket — when one is
//! punched through. The room does not care which: the header on each packet
//! says where it belongs, not the path that carried it.
//!
//! Three things live here, and the split matters more than the code:
//!
//! - [`Config`] is what the engine passes in at startup and never changes.
//! - [`Shared`] is the config plus [`hub::Hub`], the state that outlives a
//!   session: the bound UDP socket, the live session's queues, and who holds
//!   the room.
//! - [`session`] is one session, from accept to close, and owns nothing that
//!   survives itself.
//!
//! Nothing outside this crate can construct the hub, which is what keeps a
//! caller from having to know — or to get right — how a session is admitted.

#![deny(clippy::type_complexity, clippy::too_many_arguments)]
#![warn(clippy::too_many_lines)]

mod adapters;
mod hub;
mod link;
mod pool;
mod rtc;
mod session;
mod spray;
mod streams;
mod stun;
mod udp;
mod wire;

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub use udp::DirectUdp;

use hub::Hub;
use session::serve;
use wire::Control;

/// What the engine fixes at startup. Nothing here changes while the process
/// runs; anything that does belongs to [`Hub`], not to the caller.
pub struct Config {
    pub api: Router,
    pub term: Arc<aixodia_terminal::Server>,
    pub screen: Arc<aixodia_screen::ScreenHub>,
    pub shutdown: CancellationToken,
    /// Shared session token slot; the direct-UDP key derives from it.
    pub session_token: Arc<std::sync::Mutex<String>>,
}

impl Config {
    pub fn new(
        api: Router,
        term: Arc<aixodia_terminal::Server>,
        screen: Arc<aixodia_screen::ScreenHub>,
        shutdown: CancellationToken,
        session_token: Arc<std::sync::Mutex<String>>,
    ) -> Self {
        Self {
            api,
            term,
            screen,
            shutdown,
            session_token,
        }
    }
}

/// The router's state: the caller's config, and the hub the router built.
///
/// Private on purpose. A caller that could build it would be free to build it
/// twice, and two hubs mean two UDP sockets for one processor.
struct Shared {
    cfg: Arc<Config>,
    hub: Hub,
}

/// Mount behind the engine's authentication guard, which strips any external
/// verification header before checking the cookie or bearer.
pub fn router(cfg: Config) -> Router {
    let shared = Arc::new(Shared {
        cfg: Arc::new(cfg),
        hub: Hub::new(),
    });
    Router::new()
        .route("/room", axum::routing::get(upgrade))
        .with_state(shared)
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
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let verified = headers
        .get(aixodia_wsock::VERIFIED_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == "1");
    if !verified {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    }
    let takeover = headers.contains_key(TAKEOVER_HEADER);
    ws.max_frame_size(64 * 1024)
        .max_message_size(64 * 1024)
        .on_upgrade(move |socket| async move {
            if let Err(err) = serve(socket, shared, takeover).await {
                tracing::debug!(%err, "room closed");
            }
        })
}

/// The session's one handle for writing to the phone. A clone of it is the
/// whole interface a channel has: everything a channel emits goes through
/// the room's writer, which is the only owner of the sink.
#[derive(Clone)]
struct WebSocketOut(mpsc::Sender<Message>);

impl WebSocketOut {
    async fn control(&self, control: Control) -> anyhow::Result<()> {
        self.send(Message::Text(serde_json::to_string(&control)?))
            .await
    }

    async fn send(&self, message: Message) -> anyhow::Result<()> {
        self.0.send(message).await?;
        Ok(())
    }
}
