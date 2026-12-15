//! One session: admit it, wire its channels, carry it until it ends.
//!
//! The three phases are visible as functions because they fail differently.
//! Admission can refuse; wiring can come up without a direct path; carrying
//! runs until either side stops talking. The state each phase needs is
//! narrower than the state the next one needs, and keeping that true is what
//! stops this file from turning into one `serve` with everything in scope.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::SinkExt;
use futures_util::StreamExt;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::hub::{Admission, Channels, Direct, Occupant};
use crate::link::{Event, Link};
use crate::pool::Pool;
use crate::wire::{Channel, Control, Packet, WINDOW};
use crate::{Shared, WebSocketOut, CLOSE_OCCUPIED, CLOSE_REPLACED};

/// How long an evicted session is given to announce its replacement before
/// its token is cancelled and its channels are torn down.
const REPLACED_GRACE: Duration = Duration::from_millis(150);

/// The phone is silent for this long and the session is considered gone. The
/// phone pings every 20s, so this tolerates a few missed ones.
const IDLE_TIMEOUT: Duration = Duration::from_secs(75);

/// A single write that takes longer than this means the phone is not reading,
/// and buffering more for it only delays the discovery.
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a full channel queue may block the read loop before the session is
/// declared stalled.
const BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn serve(socket: WebSocket, shared: Arc<Shared>, takeover: bool) -> Result<()> {
    let shutdown = shared.cfg.shutdown.child_token();
    let _close_children = shutdown.clone().drop_guard();
    let replaced = Arc::new(Notify::new());
    let occupant = Occupant {
        replaced: replaced.clone(),
        cancel: shutdown.clone(),
    };
    let previous = match shared.hub.admit(takeover, occupant) {
        Admission::Occupied => return refuse(socket).await,
        Admission::Granted { replaced: previous } => previous,
    };
    // Wake the old session's own writer so it announces the takeover, then
    // give it a moment to flush before its token cancels it.
    if let Some(previous) = previous {
        previous.replaced.notify_one();
        tokio::time::sleep(REPLACED_GRACE).await;
    }

    let token = shared
        .cfg
        .session_token
        .lock()
        .map(|token| token.clone())
        .unwrap_or_default();
    let direct = shared.hub.direct(&token).await;

    let (mut sink, mut source) = socket.split();
    let (out, from_channels) = outgoing();
    let (channels, pool) = spawn_links(&shared, &out, direct.as_ref(), shutdown.clone());
    if let Some(direct) = &direct {
        shared
            .hub
            .start_receiver(direct, shared.cfg.shutdown.clone());
    }
    let generation = shared.hub.next_generation();
    shared.hub.publish(generation, channels.clone());

    let endpoint = direct.as_ref().map(|direct| direct.endpoint.to_string());
    let result = tokio::select! {
        result = read(&mut source, &pool, &channels) => result,
        result = write(&mut sink, from_channels, &replaced, &shutdown, endpoint) => result,
        _ = shutdown.cancelled() => Ok(()),
    };
    shared.hub.retire(generation);
    result
}

/// Refuse a session without pretending it was ever admitted: the code says
/// "ask your user", and nothing is sent after it.
async fn refuse(socket: WebSocket) -> Result<()> {
    let (mut sink, _) = socket.split();
    let _ = sink
        .send(Message::Close(Some(CloseFrame {
            code: CLOSE_OCCUPIED,
            reason: "another device holds the session".into(),
        })))
        .await;
    Ok(())
}

/// The room's writer queue, and the end of it the writer task drains.
fn outgoing() -> (WebSocketOut, mpsc::Receiver<Message>) {
    let (tx, rx) = mpsc::channel(4 * WINDOW);
    (WebSocketOut(tx), rx)
}

/// Start one task per channel, and the transport pool they share.
///
/// The pool is shared rather than per channel because dialing one path per
/// channel made rpc wait on its own handshake while term and screen were
/// already direct.
fn spawn_links(
    shared: &Shared,
    out: &WebSocketOut,
    direct: Option<&Direct>,
    shutdown: CancellationToken,
) -> (Channels, Arc<Pool>) {
    let (channels, queues) = Channels::new();
    let pool = Pool::spawn(out.clone(), channels.clone(), shutdown.clone());
    for (channel, inbox) in Channel::ALL.into_iter().zip(queues) {
        let link = Link::new(
            channel,
            shared.cfg.clone(),
            out.clone(),
            pool.clone(),
            direct.map(|direct| direct.socket.clone()),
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
    (channels, pool)
}

/// The phone's side of the session: frames in, events out to the channels.
async fn read(source: &mut SplitStream<WebSocket>, pool: &Pool, channels: &Channels) -> Result<()> {
    while let Some(message) = tokio::time::timeout(IDLE_TIMEOUT, source.next()).await? {
        let (channel, event) = match message? {
            Message::Close(_) => break,
            Message::Binary(bytes) => {
                let Ok((channel, seq, packet)) = Packet::decode(bytes.into()) else {
                    tracing::debug!("room: dropping an undecodable packet");
                    continue;
                };
                (channel, Event::Packet(seq, packet))
            }
            Message::Text(text) => {
                let Ok(msg) = serde_json::from_str::<Control>(&text) else {
                    tracing::debug!("room: dropping an unparsable control frame");
                    continue;
                };
                // Dialing belongs to the transport pool, not to a channel:
                // an offer, a candidate or a hang-up is about a path that
                // carries every channel at once.
                if matches!(
                    msg,
                    Control::Offer { .. } | Control::Ice { .. } | Control::Down { .. }
                ) {
                    pool.control(msg).await?;
                    continue;
                }
                let Some(channel) = msg.client_channel() else {
                    tracing::debug!(?msg, "room: ignoring a control with no channel");
                    continue;
                };
                (channel, Event::Control(msg))
            }
            Message::Ping(_) | Message::Pong(_) => continue,
        };
        deliver(channels, channel, event).await?;
    }
    Ok(())
}

/// Hand one event to its channel, waiting for room if the queue is full.
///
/// A queue only fills when one channel's traffic outruns its link: rpc carries
/// every HTTP call and takes the phone's candidate spray, so it is the one
/// that hits this. Failing the read loop there tore down the whole room
/// mid-handshake (and with it every channel's dial). A candidate is a
/// best-effort hint and can be dropped; everything else waits, so no packet is
/// lost.
async fn deliver(channels: &Channels, channel: Channel, event: Event) -> Result<()> {
    let queue = &channels[channel as usize];
    let event = match queue.try_send(event) {
        Ok(()) => return Ok(()),
        Err(mpsc::error::TrySendError::Full(event)) => event,
        Err(mpsc::error::TrySendError::Closed(_)) => bail!("room channel closed"),
    };
    if matches!(event, Event::Control(Control::Ice { .. })) {
        tracing::debug!(?channel, "room ICE candidate dropped, channel busy");
        return Ok(());
    }
    match tokio::time::timeout(BACKPRESSURE_TIMEOUT, queue.send(event)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => bail!("room channel closed"),
        Err(_) => bail!("room channel stalled"),
    }
}

/// The engine's side: everything the channels produced, plus the keepalive,
/// plus the one message only a writer can send — the close that names the
/// evicted phone's fate.
async fn write(
    sink: &mut SplitSink<WebSocket, Message>,
    mut from_channels: mpsc::Receiver<Message>,
    replaced: &Notify,
    shutdown: &CancellationToken,
    endpoint: Option<String>,
) -> Result<()> {
    let hello = serde_json::to_string(&Control::Hello { version: 1 })?;
    sink.send(Message::Text(hello)).await?;
    if let Some(addr) = endpoint {
        let endpoint = serde_json::to_string(&Control::UdpEndpoint { addr })?;
        sink.send(Message::Text(endpoint)).await?;
    }
    let period = Duration::from_secs(20);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    loop {
        let message = tokio::select! {
            Some(message) = from_channels.recv() => message,
            _ = ping.tick() => Message::Ping(Vec::new()),
            _ = replaced.notified() => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    sink.send(Message::Close(Some(CloseFrame {
                        code: CLOSE_REPLACED,
                        reason: "another device took the session".into(),
                    }))),
                )
                .await;
                return Ok(());
            }
            _ = shutdown.cancelled() => return Ok(()),
        };
        tokio::time::timeout(WRITE_TIMEOUT, sink.send(message)).await??;
    }
}
