use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use bytes::BytesMut;
use tokio::sync::mpsc;
use tokio::time::{timeout, Instant};
use tokio_util::sync::{CancellationToken, DropGuard};

use aixodia_p2p::peer::{self, ChannelEvent, RTCDataChannelState, RTCIceCandidateInit};

use crate::link::Event;
use crate::wire::{Channel, Control, MAX_PAYLOAD};
use crate::WebSocketOut;

pub(crate) type DataChannel = Arc<dyn peer::DataChannelHandle>;

const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_EVERY: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const SEND_TIMEOUT: Duration = Duration::from_millis(250);

pub(crate) struct Attempt {
    pub id: u32,
    pub candidates: mpsc::Sender<RTCIceCandidateInit>,
    pub channel: Option<DataChannel>,
    pub proved: bool,
    pub echoed: bool,
    started: Instant,
    last_probe: Instant,
    nonce: u64,
    awaiting_echo: bool,
    _close: DropGuard,
}

impl Attempt {
    pub async fn heartbeat(&mut self) -> bool {
        if !self.proved && self.started.elapsed() >= DIAL_TIMEOUT {
            return false;
        }
        let Some(channel) = &self.channel else {
            return true;
        };
        if self.awaiting_echo {
            return self.last_probe.elapsed() < PROBE_TIMEOUT;
        }
        if self.nonce != 0 && self.last_probe.elapsed() < PROBE_EVERY {
            return true;
        }
        self.nonce += 1;
        self.last_probe = Instant::now();
        self.awaiting_echo = true;
        send_text(channel, &format!("probe:{}", self.nonce)).await
    }

    pub async fn probe_message(&mut self, message: &[u8]) -> bool {
        let Some(channel) = &self.channel else {
            return false;
        };
        let Ok(text) = std::str::from_utf8(message) else {
            return false;
        };
        if let Some(nonce) = text
            .strip_prefix("probe:")
            .and_then(|value| value.parse::<u64>().ok())
        {
            self.echoed = send_text(channel, &format!("echo:{nonce}")).await;
            return self.echoed;
        }
        if text
            .strip_prefix("echo:")
            .and_then(|value| value.parse::<u64>().ok())
            == Some(self.nonce)
            && self.awaiting_echo
        {
            self.awaiting_echo = false;
            self.proved = true;
        }
        true
    }

    pub async fn send_binary(&self, bytes: &[u8]) -> bool {
        let Some(channel) = &self.channel else {
            return false;
        };
        matches!(
            timeout(SEND_TIMEOUT, channel.try_send(BytesMut::from(bytes))).await,
            Ok(Ok(()))
        )
    }
}

async fn send_text(channel: &DataChannel, text: &str) -> bool {
    matches!(
        timeout(SEND_TIMEOUT, channel.try_send_text(text)).await,
        Ok(Ok(()))
    )
}

pub(crate) fn start(
    ch: Channel,
    attempt: u32,
    sdp: String,
    ws: WebSocketOut,
    events: mpsc::Sender<Event>,
) -> Attempt {
    let (candidates, remote) = mpsc::channel(64);
    let cancel = CancellationToken::new();
    let close = cancel.clone().drop_guard();
    tokio::spawn(async move {
        let result = run(ch, attempt, sdp, ws, &events, remote, &cancel).await;
        if !cancel.is_cancelled() {
            if let Err(err) = result {
                tracing::debug!(%err, channel = ch.label(), "room data channel unavailable");
            }
        }
    });
    Attempt {
        id: attempt,
        candidates,
        channel: None,
        proved: false,
        echoed: false,
        started: Instant::now(),
        last_probe: Instant::now(),
        nonce: 0,
        awaiting_echo: false,
        _close: close,
    }
}

async fn run(
    ch: Channel,
    attempt: u32,
    sdp: String,
    ws: WebSocketOut,
    events: &mpsc::Sender<Event>,
    mut remote: mpsc::Receiver<RTCIceCandidateInit>,
    cancel: &CancellationToken,
) -> Result<()> {
    let answer = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        result = peer::answer(peer::default_ice_servers()) => result,
    };
    let mut peer = match answer {
        Ok(peer) => peer,
        Err(err) => {
            let _ = events.send(Event::Closed(attempt)).await;
            return Err(err);
        }
    };
    let mut disconnected = peer.disconnects();
    let (mut local, mut channels) = peer.take_event_streams();
    let exchange = async {
        let sdp = peer.accept_offer(&sdp).await?;
        ws.control(Control::Answer { ch, attempt, sdp }).await?;
        let mut pump = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Some(candidate) = remote.recv() => {
                    if let Err(err) = peer.add_candidate(candidate).await {
                        tracing::debug!(%err, "room ICE candidate unavailable");
                    }
                }
                Some(candidate) = local.recv() => {
                    ws.control(Control::Ice { ch, attempt, candidate }).await?;
                }
                Some(dc) = channels.recv() => {
                    if !pump.is_empty() || dc.label().await? != ch.label() || !dc.ordered().await?
                        || dc.max_retransmits().await?.is_some() || dc.max_packet_life_time().await?.is_some() {
                        bail!("unexpected room data channel");
                    }
                    pump.spawn(read(dc, attempt, events.clone()));
                }
                Some(result) = pump.join_next() => return result?,
                _ = async { drop(disconnected.wait_for(|down| *down).await) } => {
                    bail!("peer disconnected");
                }
            }
        }
    };
    let result = tokio::select! {
        _ = cancel.cancelled() => Ok(()),
        result = exchange => result,
    };
    // Notify the link before waiting for peer teardown. The WebSocket can
    // start replay immediately, even if the RTC driver is stuck.
    if !cancel.is_cancelled() {
        let _ = events.send(Event::Closed(attempt)).await;
    }
    let _ = timeout(Duration::from_secs(2), peer.close()).await;
    result
}

async fn read(dc: DataChannel, attempt: u32, events: mpsc::Sender<Event>) -> Result<()> {
    let mut reported_open = dc.ready_state().await? == RTCDataChannelState::Open;
    if reported_open {
        events.send(Event::Open(attempt, dc.clone())).await?;
    }
    while let Some(event) = dc.poll().await {
        match event {
            ChannelEvent::OnOpen if !reported_open => {
                reported_open = true;
                events.send(Event::Open(attempt, dc.clone())).await?;
            }
            ChannelEvent::OnMessage(message) if message.data.len() <= MAX_PAYLOAD + 14 => {
                events
                    .send(Event::Direct(
                        attempt,
                        message.is_string,
                        message.data.freeze(),
                    ))
                    .await?;
            }
            ChannelEvent::OnMessage(_) | ChannelEvent::OnClose | ChannelEvent::OnError => break,
            _ => {}
        }
    }
    Ok(())
}
