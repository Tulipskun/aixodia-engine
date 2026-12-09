//! A WebRTC peer connection carrying the engine's channels over DataChannels.
//!
//! The engine is the offerer: a phone asks to connect through the signaling
//! Worker, the engine creates an offer, and the answer comes back the same way.
//! ICE candidates are trickled through the same mailbox. Once the connection is
//! up, each application channel (`rpc`, `term`, `screen`, `files`) is a
//! DataChannel; `screen` is deliberately unordered and lossy so a stale frame
//! is dropped rather than queued.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::BytesMut;
use tokio::sync::mpsc;
use tracing::{info, warn};
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceServer,
};

pub use webrtc::data_channel::{DataChannel as DataChannelHandle, RTCDataChannelInit};
pub use webrtc::peer_connection::{
    RTCIceCandidateInit, RTCIceGatheringState, RTCPeerConnectionIceEvent, RTCSdpType,
    RTCSessionDescription,
};

/// The channels the engine exposes. Kept in one place so the phone and the
/// engine agree on labels.
pub const CHANNELS: &[Channel] = &[
    Channel::new("rpc", Reliability::Reliable),
    Channel::new("term", Reliability::Reliable),
    Channel::new("screen", Reliability::Lossy),
    Channel::new("files", Reliability::Reliable),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    pub label: &'static str,
    pub reliability: Reliability,
}

impl Channel {
    const fn new(label: &'static str, reliability: Reliability) -> Self {
        Self { label, reliability }
    }

    fn init(self) -> RTCDataChannelInit {
        let mut init = RTCDataChannelInit::default();
        match self.reliability {
            Reliability::Reliable => {
                init.ordered = true;
            }
            Reliability::Lossy => {
                init.ordered = false;
                init.max_retransmits = Some(0);
            }
        }
        init
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reliability {
    /// Every byte arrives, in order: terminal, files, RPC.
    Reliable,
    /// Late frames are dropped: screen pixels.
    Lossy,
}

/// An ICE server as configured by the operator. A `turn:` URL needs a username
/// and credential; a `stun:` URL does not.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub credential: String,
}

impl IceServer {
    fn into_rtc(self) -> RTCIceServer {
        RTCIceServer {
            urls: self.urls,
            username: self.username,
            credential: self.credential,
        }
    }
}

/// STUN servers used when the operator has not configured any. Google's public
/// STUN is the conventional default; a deployment with symmetric NAT must add
/// a TURN server explicitly — there is no silent tunnel fallback.
pub fn default_ice_servers() -> Vec<IceServer> {
    vec![IceServer {
        urls: vec!["stun:stun.l.google.com:19302".to_string()],
        username: String::new(),
        credential: String::new(),
    }]
}

/// A message delivered by a DataChannel: `true` for text, `false` for binary.
#[derive(Debug, Clone)]
pub struct Message {
    pub is_text: bool,
    pub data: BytesMut,
}

/// The event handler receives ICE candidates, DataChannel opens and gathering
/// completion, then pushes events to channels the caller drains.
struct Handler {
    candidates: mpsc::UnboundedSender<RTCIceCandidateInit>,
    channels: mpsc::UnboundedSender<Arc<dyn DataChannel>>,
    gather_done: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        match event.candidate.to_json() {
            Ok(candidate) => {
                let _ = self.candidates.send(candidate);
            }
            Err(err) => warn!("p2p: cannot serialize ICE candidate: {err}"),
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            info!("ice gathering complete");
            let _ = self.gather_done.send(());
        }
    }

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        let _ = self.channels.send(data_channel);
    }
}

/// A connected peer. The caller drives the signaling exchange with
/// [`create_offer`](Self::create_offer), [`accept_offer`](Self::accept_offer)
/// and [`add_candidate`](Self::add_candidate), then reads opened DataChannels
/// from [`next_channel`](Self::next_channel).
///
/// The concrete connection type is an opaque `impl PeerConnection` from the
/// builder, so this struct is generic over it rather than boxing the trait
/// object (which would hide the trait's methods from the compiler).
pub struct Peer<C>
where
    C: PeerConnection,
{
    connection: C,
    candidate_rx: mpsc::UnboundedReceiver<RTCIceCandidateInit>,
    channel_rx: mpsc::UnboundedReceiver<Arc<dyn DataChannel>>,
    gather_rx: mpsc::UnboundedReceiver<()>,
}

impl<C> Peer<C>
where
    C: PeerConnection,
{
    fn wrap(
        connection: C,
        candidate_rx: mpsc::UnboundedReceiver<RTCIceCandidateInit>,
        channel_rx: mpsc::UnboundedReceiver<Arc<dyn DataChannel>>,
        gather_rx: mpsc::UnboundedReceiver<()>,
    ) -> Self {
        Self {
            connection,
            candidate_rx,
            channel_rx,
            gather_rx,
        }
    }

    /// Produces an SDP offer and installs it as the local description. The
    /// candidates are trickled separately through [`next_candidate`](Self::next_candidate).
    pub async fn create_offer(&self) -> anyhow::Result<String> {
        let mut offer = self.connection.create_offer(None).await?;
        offer.sdp_type = RTCSdpType::Offer;
        let sdp = offer.sdp.clone();
        self.connection.set_local_description(offer).await?;
        Ok(sdp)
    }

    /// Produces an SDP answer to a remote offer.
    pub async fn accept_offer(&self, sdp: &str) -> anyhow::Result<String> {
        self.connection
            .set_remote_description(RTCSessionDescription::offer(sdp.to_string())?)
            .await?;
        let mut answer = self.connection.create_answer(None).await?;
        answer.sdp_type = RTCSdpType::Answer;
        let out = answer.sdp.clone();
        self.connection.set_local_description(answer).await?;
        Ok(out)
    }

    /// Installs the remote answer.
    pub async fn accept_answer(&self, sdp: &str) -> anyhow::Result<()> {
        self.connection
            .set_remote_description(RTCSessionDescription::answer(sdp.to_string())?)
            .await?;
        Ok(())
    }

    /// Adds one trickled ICE candidate from the remote peer.
    pub async fn add_candidate(&self, candidate: RTCIceCandidateInit) -> anyhow::Result<()> {
        self.connection.add_ice_candidate(candidate).await?;
        Ok(())
    }

    /// Waits until ICE gathering has completed (with a safety timeout).
    ///
    /// After this returns, [`local_sdp`](Self::local_sdp) contains all candidates
    /// and can be sent as a single message — useful when the signaling mailbox
    /// is a simple one-shot store rather than a live trickle channel.
    pub async fn wait_gather_complete(&mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(10), self.gather_rx.recv()).await;
    }

    /// Returns the current local SDP description.
    pub async fn local_sdp(&self) -> anyhow::Result<String> {
        self.connection
            .local_description()
            .await
            .map(|d| d.sdp)
            .ok_or_else(|| anyhow::anyhow!("no local description"))
    }

    /// Waits for the next locally gathered candidate, if any.
    pub async fn next_candidate(&mut self) -> Option<RTCIceCandidateInit> {
        self.candidate_rx.recv().await
    }

    /// Waits for the next DataChannel the remote peer opened.
    pub async fn next_channel(&mut self) -> Option<Arc<dyn DataChannel>> {
        self.channel_rx.recv().await
    }

    /// Hand out the candidate and channel receivers as owned values, for callers
    /// that need to drive both streams concurrently in one `select!`. After
    /// this, `next_candidate`/`next_channel` on this peer will return `None`.
    pub fn take_event_streams(
        &mut self,
    ) -> (
        mpsc::UnboundedReceiver<RTCIceCandidateInit>,
        mpsc::UnboundedReceiver<Arc<dyn DataChannel>>,
    ) {
        (
            std::mem::replace(&mut self.candidate_rx, mpsc::unbounded_channel().1),
            std::mem::replace(&mut self.channel_rx, mpsc::unbounded_channel().1),
        )
    }

    pub async fn close(&self) {
        if let Err(err) = self.connection.close().await {
            warn!("p2p: close: {err}");
        }
    }
}

/// Pump one DataChannel: read events until it closes, delivering each message
/// to `on_message`. Returns when the channel is closed. The caller is expected
/// to run this in a task; writes are done directly on the channel handle.
pub async fn pump_dc<F>(dc: Arc<dyn DataChannel>, mut on_message: F)
where
    F: FnMut(Message) + Send,
{
    loop {
        match dc.poll().await {
            Some(DataChannelEvent::OnMessage(msg)) => on_message(Message {
                is_text: msg.is_string,
                data: msg.data,
            }),
            Some(DataChannelEvent::OnOpen) => info!("data channel open"),
            Some(DataChannelEvent::OnClose) | None => break,
            _ => {}
        }
    }
}

/// Write text or binary to a DataChannel.
pub async fn send_text(dc: &dyn DataChannel, text: &str) -> anyhow::Result<()> {
    dc.send_text(text)
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))
}

pub async fn send_binary(dc: &dyn DataChannel, bytes: &[u8]) -> anyhow::Result<()> {
    dc.send(BytesMut::from(bytes))
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))
}

/// Creates an engine-side peer that opens all four channels.
pub async fn offer(servers: Vec<IceServer>) -> anyhow::Result<Peer<impl PeerConnection>> {
    let (candidate_tx, candidate_rx) = mpsc::unbounded_channel();
    let (channel_tx, channel_rx) = mpsc::unbounded_channel();
    let (gather_tx, gather_rx) = mpsc::unbounded_channel();
    let handler = Arc::new(Handler {
        candidates: candidate_tx,
        channels: channel_tx.clone(),
        gather_done: gather_tx,
    });
    let config = RTCConfigurationBuilder::default()
        .with_ice_servers(servers.into_iter().map(IceServer::into_rtc).collect())
        .build();
    let connection = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_handler(handler)
        .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
        .build()
        .await?;
    // Keep every handle we open. The offerer does NOT get on_data_channel
    // callbacks for its own channels — only the answering peer does — so the
    // handles must be queued here for the caller to drive.
    for channel in CHANNELS {
        let dc = connection
            .create_data_channel(channel.label, Some(channel.init()))
            .await?;
        let _ = channel_tx.send(dc);
    }
    Ok(Peer::wrap(connection, candidate_rx, channel_rx, gather_rx))
}

/// Creates a peer that answers an offer. The phone opens the channels; the
/// engine only receives them.
pub async fn answer(servers: Vec<IceServer>) -> anyhow::Result<Peer<impl PeerConnection>> {
    let (candidate_tx, candidate_rx) = mpsc::unbounded_channel();
    let (channel_tx, channel_rx) = mpsc::unbounded_channel();
    let (gather_tx, gather_rx) = mpsc::unbounded_channel();
    let config = RTCConfigurationBuilder::default()
        .with_ice_servers(servers.into_iter().map(IceServer::into_rtc).collect())
        .build();
    let connection = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_handler(Arc::new(Handler {
            candidates: candidate_tx,
            channels: channel_tx,
            gather_done: gather_tx,
        }))
        .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
        .build()
        .await?;
    Ok(Peer::wrap(connection, candidate_rx, channel_rx, gather_rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_is_lossy_and_the_other_channels_are_reliable() {
        let screen = CHANNELS.iter().find(|c| c.label == "screen").unwrap();
        assert_eq!(screen.reliability, Reliability::Lossy);
        let init = screen.init();
        assert!(!init.ordered);
        assert_eq!(init.max_retransmits, Some(0));

        for channel in CHANNELS.iter().filter(|c| c.label != "screen") {
            assert_eq!(channel.reliability, Reliability::Reliable);
            assert!(channel.init().ordered);
        }
    }

    #[test]
    fn default_ice_uses_only_stun() {
        let servers = default_ice_servers();
        assert!(!servers.is_empty());
        assert!(servers
            .iter()
            .all(|s| s.urls.iter().all(|u| u.starts_with("stun:"))));
    }
}
