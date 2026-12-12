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

pub(crate) enum Event {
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
    direct: Option<Attempt>,
}

impl Link {
    pub fn new(
        channel: Channel,
        cfg: Arc<Config>,
        ws: WebSocketOut,
        events: mpsc::Sender<Event>,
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
            direct: None,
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
                    if let Some(direct) = self.direct.as_mut() {
                        if !direct.heartbeat().await {
                            self.fallback(true).await?;
                        }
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
                let direct = self.direct.as_mut().unwrap();
                direct.channel = Some(dc);
                if !direct.heartbeat().await {
                    self.fallback(true).await?;
                }
            }
            Event::Direct(attempt, is_text, bytes) if self.is_current(attempt) => {
                if is_text {
                    if !self.direct.as_mut().unwrap().probe_message(&bytes).await {
                        self.fallback(true).await?;
                    }
                } else if self.direct.as_ref().unwrap().echoed {
                    let (channel, seq, packet) = Packet::decode(bytes)?;
                    ensure!(channel == self.channel, "packet on the wrong data channel");
                    self.receive(seq, packet).await?;
                }
            }
            Event::Closed(attempt) if self.is_current(attempt) => self.fallback(true).await?,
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
            Control::Offer { attempt, sdp, .. } if attempt > self.last_attempt => {
                self.last_attempt = attempt;
                self.fallback(false).await?;
                self.direct = Some(rtc::start(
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
                if self
                    .direct
                    .as_ref()
                    .unwrap()
                    .candidates
                    .try_send(candidate)
                    .is_err()
                    && !self.direct.as_ref().unwrap().ever_proved
                {
                    self.fallback(true).await?;
                }
            }
            Control::Down { attempt, .. } if self.is_current(attempt) => {
                self.fallback(false).await?
            }
            _ => {}
        }
        Ok(())
    }

    fn is_current(&self, attempt: u32) -> bool {
        self.direct
            .as_ref()
            .is_some_and(|direct| direct.id == attempt)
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
        if self.direct.as_ref().is_some_and(|direct| direct.proved) {
            let sent = self.direct.as_ref().unwrap().send_binary(&bytes).await;
            if sent {
                return Ok(());
            }
            // The packet that failed to send is already in the journal.
            // A once-proved attempt is only suspended — traffic returns to
            // the WebSocket while its probes keep trying to reprove on
            // the same punched pair — instead of being torn down and
            // redialed from zero at the next hiccup.
            if self.direct.as_ref().unwrap().ever_proved {
                self.direct.as_mut().unwrap().suspend();
                tracing::debug!(
                    channel = self.channel.label(),
                    "room channel suspended direct path, probing to reprove"
                );
                for pending in self.pending.values() {
                    self.ws.send(Message::Binary(pending.to_vec())).await?;
                }
                return Ok(());
            }
            return self.fallback(true).await;
        }
        self.ws.send(Message::Binary(bytes.to_vec())).await
    }

    async fn fallback(&mut self, notify: bool) -> Result<()> {
        let Some(direct) = self.direct.take() else {
            return Ok(());
        };
        let id = direct.id;
        let was_direct = direct.proved;
        drop(direct);
        if notify {
            self.ws
                .control(Control::Down {
                    ch: self.channel,
                    attempt: id,
                })
                .await?;
        }
        if was_direct {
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
