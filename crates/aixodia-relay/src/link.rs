use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Result};
use axum::extract::ws::Message;
use bytes::Bytes;
use tokio::sync::mpsc;

use crate::rtc::{self, Attempt};
use crate::streams::Streams;
use crate::wire::{Channel, Control, Packet, WINDOW};
use crate::{Config, WebSocketOut};

pub enum Event {
    Control(Control),
    Packet(u64, Packet),
    Open(u32, rtc::DataChannel),
    Direct(u32, bool, Bytes),
    Closed(u32),
}

/// Sequence state belongs to the channel, and survives any changes of path.
pub(crate) struct Link {
    channel: Channel,
    ws: WebSocketOut,
    events: mpsc::Sender<Event>,
    streams: Streams,
    output: mpsc::Receiver<Packet>,
    sent: u64,
    received: u64,
    pending: BTreeMap<u64, Bytes>,
    reorder: BTreeMap<u64, Packet>,
    last_attempt: u32,
    /// Live sub-attempts racing in parallel for this channel, and the
    /// wire id of the first to prove (the winner carries traffic).
    attempts: Vec<Attempt>,
    winner: Option<u32>,
    /// Direct UDP transport (shared across channels), preferred over
    /// both WebRTC and the WebSocket while it keeps proving fresh.
    direct: Option<crate::udp::DirectUdp>,
}

impl Link {
    pub fn new(
        channel: Channel,
        cfg: Arc<Config>,
        ws: WebSocketOut,
        events: mpsc::Sender<Event>,
        direct: Option<crate::udp::DirectUdp>,
    ) -> Self {
        let (streams, output) = Streams::new(channel, cfg, ws.clone());
        Self {
            channel,
            ws,
            events,
            streams,
            output,
            sent: 0,
            received: 0,
            pending: BTreeMap::new(),
            reorder: BTreeMap::new(),
            last_attempt: 0,
            attempts: Vec::new(),
            winner: None,
            direct,
        }
    }

    pub async fn run(mut self, mut events: mpsc::Receiver<Event>) -> Result<()> {
        let mut timer = tokio::time::interval(Duration::from_millis(500));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                Some(event) = events.recv() => self.event(event).await?,
                Some(packet) = self.output.recv(), if self.pending.len() < WINDOW => {
                    if self.streams.accept_output(&packet) {
                        self.send(packet).await?;
                    }
                }
                _ = timer.tick() => {
                    let mut dead = Vec::new();
                    for direct in &mut self.attempts {
                        if !direct.heartbeat().await {
                            dead.push(direct.id);
                        }
                    }
                    for id in dead {
                        self.remove_attempt(id, true).await?;
                    }
                }
            }
        }
    }

    async fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Control(control) => self.control(control).await?,
            Event::Packet(seq, packet) => self.receive(seq, packet).await?,
            Event::Open(attempt, dc) if self.is_current(attempt) => {
                let connected = {
                    let direct = self
                        .attempts
                        .iter_mut()
                        .find(|direct| direct.id == attempt)
                        .unwrap();
                    direct.channel = Some(dc);
                    direct.heartbeat().await
                };
                if !connected {
                    self.remove_attempt(attempt, true).await?;
                }
            }
            Event::Direct(attempt, is_text, bytes) if self.is_current(attempt) => {
                if is_text {
                    let alive = {
                        let direct = self
                            .attempts
                            .iter_mut()
                            .find(|direct| direct.id == attempt)
                            .unwrap();
                        direct.probe_message(&bytes).await
                    };
                    if !alive {
                        self.remove_attempt(attempt, true).await?;
                    } else {
                        self.elect_if_first(attempt).await?;
                    }
                } else if self
                    .attempts
                    .iter()
                    .any(|direct| direct.id == attempt && direct.echoed)
                {
                    let (channel, seq, packet) = Packet::decode(bytes)?;
                    ensure!(channel == self.channel, "packet on the wrong data channel");
                    self.receive(seq, packet).await?;
                }
            }
            Event::Closed(attempt) if self.is_current(attempt) => {
                self.remove_attempt(attempt, true).await?
            }
            _ => {}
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
            Control::Offer {
                ch: Channel::Files, ..
            } => {}
            Control::Offer { attempt, sdp, .. } if attempt > self.last_attempt => {
                self.last_attempt = attempt;
                self.attempts.push(rtc::start(
                    self.channel,
                    attempt,
                    sdp,
                    self.ws.clone(),
                    self.events.clone(),
                ));
            }
            Control::Ice {
                attempt, candidate, ..
            } if self.is_current(attempt) => {
                let full = {
                    let direct = self
                        .attempts
                        .iter()
                        .find(|direct| direct.id == attempt)
                        .unwrap();
                    direct.candidates.try_send(candidate).is_err() && !direct.ever_proved
                };
                if full {
                    self.remove_attempt(attempt, true).await?;
                }
            }
            Control::Down { attempt, .. } if self.is_current(attempt) => {
                self.remove_attempt(attempt, false).await?
            }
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

    fn is_current(&self, attempt: u32) -> bool {
        self.attempts.iter().any(|direct| direct.id == attempt)
    }

    /// The first sub-attempt to prove wins the channel; later provers and
    /// never-proved losers are closed so only the punched path remains.
    async fn elect_if_first(&mut self, attempt: u32) -> Result<()> {
        let proved = self
            .attempts
            .iter()
            .any(|direct| direct.id == attempt && direct.ever_proved);
        if !proved {
            return Ok(());
        }
        match self.winner {
            None => {
                self.winner = Some(attempt);
                let losers: Vec<u32> = self
                    .attempts
                    .iter()
                    .map(|direct| direct.id)
                    .filter(|&id| id != attempt)
                    .collect();
                for loser in losers {
                    self.remove_attempt(loser, true).await?;
                }
            }
            Some(winner) if winner != attempt => {
                self.remove_attempt(attempt, true).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn receive(&mut self, seq: u64, packet: Packet) -> Result<()> {
        if seq <= self.received {
            return Ok(());
        }
        ensure!(
            seq - self.received <= WINDOW as u64,
            "room receive window exceeded"
        );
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
        let winner = self
            .winner
            .filter(|id| self.attempts.iter().any(|a| a.id == *id && a.proved));
        if let Some(winner) = winner {
            let sent = self
                .attempts
                .iter()
                .find(|direct| direct.id == winner)
                .unwrap()
                .send_binary(&bytes)
                .await;
            if sent {
                return Ok(());
            }
            // The packet that failed to send is already in the journal.
            // The winner is only suspended — traffic returns to the
            // WebSocket while its probes keep trying to reprove on the
            // same punched pair — instead of being torn down and
            // redialed from zero at the next hiccup. (Proved implies
            // ever-proved, so no removal branch is needed here.)
            self.attempts
                .iter_mut()
                .find(|direct| direct.id == winner)
                .unwrap()
                .suspend();
            tracing::debug!(
                channel = self.channel.label(),
                "room channel suspended direct path, probing to reprove"
            );
            for pending in self.pending.values() {
                self.ws.send(Message::Binary(pending.to_vec())).await?;
            }
            return Ok(());
        }
        self.ws.send(Message::Binary(bytes.to_vec())).await
    }

    /// Close one sub-attempt, optionally telling the phone. Removing the
    /// winner replays the journal over the WebSocket, since its packets
    /// may have gone direct.
    async fn remove_attempt(&mut self, id: u32, notify: bool) -> Result<()> {
        let Some(pos) = self.attempts.iter().position(|direct| direct.id == id) else {
            return Ok(());
        };
        let attempt = self.attempts.remove(pos);
        let was_winner = self.winner == Some(id) && attempt.ever_proved;
        if self.winner == Some(id) {
            self.winner = None;
        }
        drop(attempt);
        if notify {
            self.ws
                .control(Control::Down {
                    ch: self.channel,
                    attempt: id,
                })
                .await?;
        }
        if was_winner {
            tracing::debug!(
                channel = self.channel.label(),
                attempt = id,
                "room channel returned to WebSocket"
            );
            for bytes in self.pending.values() {
                self.ws.send(Message::Binary(bytes.to_vec())).await?;
            }
        }
        Ok(())
    }
}
