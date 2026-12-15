use anyhow::{ensure, Result};
use axum::extract::ws::Message;
use bytes::Bytes;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::pool::Pool;
use crate::rtc;
use crate::streams::Streams;
use crate::wire::{Channel, Control, Packet, WINDOW};
use crate::{Config, WebSocketOut};

pub(crate) enum Event {
    Control(Control),
    Packet(u64, Packet),
    Open(u32, rtc::DataChannel),
    Direct(u32, bool, Bytes),
    Closed(u32),
    /// A punched path went away: whatever this channel handed it has to go
    /// over the WebSocket instead, so the journal is replayed.
    PathLost,
}

/// Sequence state belongs to the channel, and survives any changes of path.
pub(crate) struct Link {
    channel: Channel,
    ws: WebSocketOut,
    streams: Streams,
    output: mpsc::Receiver<Packet>,
    sent: u64,
    received: u64,
    pending: BTreeMap<u64, Bytes>,
    reorder: BTreeMap<u64, Packet>,
    /// Punched transports, shared by every channel (see `pool`). The link
    /// keeps only its own sequence state.
    pool: Arc<Pool>,
    /// Direct UDP transport (shared across channels), preferred over
    /// both WebRTC and the WebSocket while it keeps proving fresh.
    direct: Option<crate::udp::DirectUdp>,
}

impl Link {
    pub fn new(
        channel: Channel,
        cfg: Arc<Config>,
        ws: WebSocketOut,
        pool: Arc<Pool>,
        direct: Option<crate::udp::DirectUdp>,
    ) -> Self {
        let (streams, output) = Streams::new(channel, cfg, ws.clone());
        Self {
            channel,
            ws,
            streams,
            output,
            sent: 0,
            received: 0,
            pending: BTreeMap::new(),
            reorder: BTreeMap::new(),
            pool,
            direct,
        }
    }

    pub async fn run(mut self, mut events: mpsc::Receiver<Event>) -> Result<()> {
        loop {
            tokio::select! {
                Some(event) = events.recv() => self.event(event).await?,
                Some(packet) = self.output.recv(), if self.pending.len() < WINDOW => {
                    if self.streams.accept_output(&packet) {
                        self.send(packet).await?;
                    }
                }
            }
        }
    }

    async fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Control(control) => self.control(control).await?,
            Event::Packet(seq, packet) => self.receive(seq, packet).await?,
            Event::PathLost => {
                // A punched path is gone. Packets handed to it may never
                // arrive, and the peer drops whatever it already has by
                // sequence number, so replaying the journal is safe.
                tracing::debug!(
                    channel = self.channel.label(),
                    pending = self.pending.len(),
                    "room channel replaying journal after path loss"
                );
                for bytes in self.pending.values() {
                    if let Err(err) = self.ws.send(Message::Binary(bytes.to_vec())).await {
                        tracing::debug!(%err, "room: journal replay hit a dead socket");
                        break;
                    }
                }
            }
            // Open/Direct/Closed are pool-level events; a channel link never
            // owns them. Log instead of silently swallowing a routing bug.
            other => {
                tracing::debug!(
                    channel = self.channel.label(),
                    "room channel: ignoring a pool-level event on its queue"
                );
                let _ = other;
            }
        }
        Ok(())
    }

    async fn control(&mut self, control: Control) -> Result<()> {
        match control {
            Control::Ack { seq, .. } => {
                ensure!(seq <= self.sent, "ack for an unsent packet");
                self.pending.retain(|pending, _| *pending > seq);
            }
            Control::Credit { stream, .. } => self.streams.credit(stream)?,
            Control::UdpPeer { addr, .. } => match addr.parse::<std::net::SocketAddr>() {
                Ok(peer) => {
                    if let Some(direct) = &self.direct {
                        direct.prime(peer);
                    }
                }
                Err(_) => {
                    tracing::debug!(%addr, "room udp: unparsable peer endpoint");
                }
            },
            _ => {}
        }
        Ok(())
    }

    async fn receive(&mut self, seq: u64, packet: Packet) -> Result<()> {
        if seq <= self.received {
            return Ok(());
        }
        if seq - self.received > WINDOW as u64 {
            // One out-of-window sequence must not tear down the whole session
            // (every channel shares the shutdown token). Drop the packet.
            tracing::debug!(
                channel = self.channel.label(),
                seq,
                received = self.received,
                "room: packet outside the receive window dropped"
            );
            return Ok(());
        }
        self.reorder.entry(seq).or_insert(packet);
        let before = self.received;
        while let Some(packet) = self.reorder.remove(&(self.received + 1)) {
            self.streams.receive(packet)?;
            self.received += 1;
        }
        if self.received != before {
            self.ws
                .control(Control::Ack {
                    ch: self.channel,
                    seq: self.received,
                })
                .await?;
        }
        Ok(())
    }

    async fn send(&mut self, packet: Packet) -> Result<()> {
        self.sent += 1;
        let bytes = packet.encode(self.channel, self.sent);
        self.pending.insert(self.sent, bytes.clone());
        // Files never need low latency: always WebSocket, so bulk
        // transfers cannot head-of-line block interactive channels.
        if self.channel == Channel::Files {
            return self.ws.send(Message::Binary(bytes.to_vec())).await;
        }
        // Direct UDP first: one socket for all channels, learned peer
        // address, no per-channel dial. A refused packet falls through
        // to the paths below and stays in the journal either way.
        if let Some(direct) = &self.direct {
            if direct.is_proved() && direct.send_packet(&bytes).await {
                return Ok(());
            }
        }
        // Any punched path will do: the packet names its own channel, so the
        // pool sends it on whichever transport is currently proved (active
        // first, then the spare). A refused packet stays in the journal and
        // falls through to the WebSocket below.
        if self.pool.send(self.channel, &bytes).await {
            return Ok(());
        }
        self.ws.send(Message::Binary(bytes.to_vec())).await
    }
}
