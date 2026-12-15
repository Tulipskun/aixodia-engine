//! A WebRTC peer connection carrying the engine's channels over DataChannels.
//!
//! The phone offers and the engine answers. SDP and ICE travel through the
//! authenticated room socket. Screen deltas and input share the same ordered,
//! reliable delivery contract as terminal, RPC and files.

use std::sync::Arc;

use async_trait::async_trait;
use bytes::BytesMut;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use webrtc::data_channel::{DataChannel, DataChannelEvent};
/// The connection trait a [`Peer`] is built over. Public because `answer`
/// returns `Peer<impl PeerConnection>`, and a caller that cannot name the bound
/// cannot hold the peer in a struct of its own.
pub use webrtc::peer_connection::PeerConnection;
use webrtc::peer_connection::{
    PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceServer,
};

pub use webrtc::data_channel::{
    DataChannel as DataChannelHandle, DataChannelEvent as ChannelEvent, RTCDataChannelInit,
    RTCDataChannelState,
};
pub use webrtc::peer_connection::{
    RTCIceCandidateInit, RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCSdpType,
    RTCSessionDescription,
};

/// The channels the engine exposes. Kept in one place so the phone and the
/// engine agree on labels.
pub const CHANNELS: [&str; 4] = ["rpc", "term", "screen", "files"];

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

/// The room uses STUN only. When ICE can't find a direct path the room's
/// WebSocket continues to carry application traffic.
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

struct Handler {
    candidates: mpsc::Sender<RTCIceCandidateInit>,
    channels: mpsc::Sender<Arc<dyn DataChannel>>,
    disconnected: watch::Sender<bool>,
    conn_state: watch::Sender<RTCPeerConnectionState>,
}

#[async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        match event.candidate.to_json() {
            Ok(candidate) => {
                // Bounded queue: a flooding peer grows memory until the
                // consumer drains, which unbounded channels allowed forever.
                if let Err(err) = self.candidates.try_send(candidate) {
                    warn!("p2p: candidate dropped ({err})");
                }
            }
            Err(err) => warn!("p2p: cannot serialize ICE candidate: {err}"),
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.conn_state.send_replace(state);
        // Disconnected is transient by spec: the pair can return to
        // Connected on its own after a loss burst or a NAT rebinding, and
        // reporting it as gone here tore the attempt down (and dropped
        // the user back to the WebSocket) for every such blip — frequent
        // on a long path, rare on a short one. The relay's probe echo
        // timeout is the death detector; only terminal states count.
        if matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            self.disconnected.send_replace(true);
        }
    }

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        if let Err(err) = self.channels.try_send(data_channel) {
            warn!("p2p: data channel announcement dropped ({err})");
        }
    }
}

/// A connected peer. The caller drives the signaling exchange with
/// [`create_offer`](Self::create_offer), [`accept_offer`](Self::accept_offer)
/// and [`add_candidate`](Self::add_candidate), then drives the event streams.
///
/// The concrete connection type is an opaque `impl PeerConnection` from the
/// builder, so this struct is generic over it rather than boxing the trait
/// object (which would hide the trait's methods from the compiler).
pub struct Peer<C>
where
    C: PeerConnection,
{
    connection: C,
    candidate_rx: mpsc::Receiver<RTCIceCandidateInit>,
    channel_rx: mpsc::Receiver<Arc<dyn DataChannel>>,
    streams_taken: bool,
    disconnected: watch::Receiver<bool>,
    conn_state: watch::Receiver<RTCPeerConnectionState>,
}

impl<C> Peer<C>
where
    C: PeerConnection,
{
    /// Current peer-connection state (new/connecting/connected/...),
    /// updated live as the driver reports transitions.
    pub fn connection_state(&self) -> watch::Receiver<RTCPeerConnectionState> {
        self.conn_state.clone()
    }

    /// Produces an SDP offer and installs it as the local description. The
    /// candidates are trickled separately through the event stream.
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

    pub fn disconnects(&self) -> watch::Receiver<bool> {
        self.disconnected.clone()
    }

    /// Hand out the candidate and channel receivers as owned values, for callers
    /// that need to drive both streams concurrently in one `select!`.
    pub fn take_event_streams(
        &mut self,
    ) -> (
        mpsc::Receiver<RTCIceCandidateInit>,
        mpsc::Receiver<Arc<dyn DataChannel>>,
    ) {
        if self.streams_taken {
            warn!("p2p: take_event_streams called twice; the first pair owns the events");
        }
        self.streams_taken = true;
        (
            std::mem::replace(&mut self.candidate_rx, mpsc::channel(1).1),
            std::mem::replace(&mut self.channel_rx, mpsc::channel(1).1),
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
    build(servers, &CHANNELS).await
}

/// Creates a peer that answers an offer. The phone opens the channels; the
/// engine only receives them.
pub async fn answer(servers: Vec<IceServer>) -> anyhow::Result<Peer<impl PeerConnection>> {
    build(servers, &[]).await
}

/// Listen addresses for ICE: IPv6 too when the host can bind it (a dual-stack
/// phone lost its v6 path entirely when only 0.0.0.0 was offered).
fn udp_addrs() -> Vec<String> {
    let mut addrs = vec!["0.0.0.0:0".to_string()];
    if std::net::UdpSocket::bind("[::]:0").is_ok() {
        addrs.push("[::]:0".to_string());
    }
    addrs
}

async fn build(
    servers: Vec<IceServer>,
    labels: &[&str],
) -> anyhow::Result<Peer<impl PeerConnection>> {
    let (candidate_tx, candidate_rx) = mpsc::channel(256);
    let (channel_tx, channel_rx) = mpsc::channel(16);
    let (disconnected_tx, disconnected) = watch::channel(false);
    let (conn_state_tx, conn_state) = watch::channel(RTCPeerConnectionState::New);
    let config = RTCConfigurationBuilder::default()
        .with_ice_servers(servers.into_iter().map(IceServer::into_rtc).collect())
        .build();
    // Answer as the DTLS server. The default (ICE-derived) answering role
    // makes this side the DTLS client, which leaves both peers acting as
    // SCTP clients: simultaneous INITs that neither endpoint accepts
    // (the SCTP endpoint refuses the peer's first packet indefinitely),
    // so channels stall after ICE and abort seconds later. The phone
    // offers, so it is the DTLS+SCTP client; answering as server keeps
    // exactly one initiator.
    let setting_engine = webrtc::peer_connection::SettingEngineBuilder::new()
        .with_answering_dtls_role(rtc::peer_connection::transport::RTCDtlsRole::Server)
        .build();
    let connection = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_setting_engine(setting_engine)
        .with_handler(Arc::new(Handler {
            candidates: candidate_tx,
            channels: channel_tx.clone(),
            disconnected: disconnected_tx,
            conn_state: conn_state_tx,
        }))
        .with_data_channel_send_buffer_limit(1024 * 1024)
        .with_udp_addrs(udp_addrs())
        .build()
        .await?;
    for label in labels {
        let init = RTCDataChannelInit {
            ordered: true,
            ..Default::default()
        };
        let dc = connection.create_data_channel(label, Some(init)).await?;
        if let Err(err) = channel_tx.try_send(dc) {
            warn!("p2p: created data channel announcement dropped ({err})");
        }
    }
    Ok(Peer {
        connection,
        candidate_rx,
        channel_rx,
        streams_taken: false,
        disconnected,
        conn_state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ice_uses_only_stun() {
        let servers = default_ice_servers();
        assert!(!servers.is_empty());
        assert!(servers
            .iter()
            .all(|s| s.urls.iter().all(|u| u.starts_with("stun:"))));
    }
}
