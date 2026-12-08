//! Peer-to-peer terminal transport: WebRTC data channels as a second door
//! onto the same terminal server the `/terminal` WebSocket serves.
//!
//! Signaling rides the existing authenticated HTTPS surface — the phone
//! POSTs a complete (non-trickle) SDP offer here and gets the complete
//! answer back, exactly like a ticket fetch — so no new rendezvous server
//! exists. The data itself then runs peer-to-peer over DTLS/SCTP when ICE
//! can pair the two sides (host or server-reflexive candidates via STUN),
//! and the phone falls back to the tunnel WebSocket when it cannot. There
//! is deliberately no TURN in this experiment: a pair ICE cannot connect
//! uses the tunnel path, which is the fallback this transport sits beside.
//!
//! The bridge mirrors what the removed `/room` relay did for terminals:
//! `TerminalServer::attach` speaks WebSocket framing (`aixodia-wsock`) over
//! whatever stream it is handed, so the data channel is bridged to a duplex
//! pair whose far side is framed, and data-channel messages map onto the
//! same binary (PTY bytes) / text (control JSON) split the WebSocket used.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use bytes::BytesMut;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::oneshot;

use aixodia_terminal::Server as TerminalServer;
use aixodia_wsock::{ServerConn, OP_BINARY, OP_CLOSE, OP_TEXT};
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::{
    register_default_interceptors, MediaEngine, PeerConnection, PeerConnectionBuilder,
    PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceGatheringState, RTCIceServer,
    RTCPeerConnectionState, RTCSessionDescription, Registry,
};

/// The only data channel this transport serves. The phone creates it; any
/// other label is refused by closing the channel.
const TERMINAL_LABEL: &str = "terminal";

/// Outbound chunks stop here: one terminal frame can be a multi-megabyte
/// replay, and a single data-channel message that large stresses the
/// receiving SCTP cap on some stacks. The phone appends PTY bytes in
/// arrival order, so splitting a binary frame loses nothing.
const MAX_CHUNK: usize = 16 * 1024;

/// How long the answer waits for ICE gathering to finish before returning
/// the candidates gathered so far. Non-trickle by design for the
/// experiment: both sides exchange complete SDPs.
const GATHER_WAIT: Duration = Duration::from_secs(10);

/// Signaling request: the phone's complete offer plus the terminal it
/// wants attached, in the same terms the WebSocket attach carries.
#[derive(Debug, Deserialize)]
pub struct OfferRequest {
    pub sdp: String,
    #[serde(default)]
    pub terminal_id: String,
    #[serde(default)]
    pub cols: i64,
    #[serde(default)]
    pub rows: i64,
}

#[derive(Debug, Serialize)]
pub struct OfferResponse {
    pub id: String,
    pub sdp: String,
}

/// The live peer connections, by signaling id. A connection leaves the map
/// when its bridge ends, and is closed with it.
struct P2p {
    terminal: Arc<TerminalServer>,
    sessions: Arc<Mutex<HashMap<String, Arc<dyn PeerConnection>>>>,
}

pub fn router(terminal: Arc<TerminalServer>) -> Router {
    Router::new()
        .route("/api/p2p/terminal", post(offer))
        .with_state(Arc::new(P2p {
            terminal,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }))
}

/// Per-connection event sink. Owns the terminal attach parameters from the
/// signaling request and the one-shot that releases the answer once ICE
/// has gathered.
struct Handler {
    terminal: Arc<TerminalServer>,
    terminal_id: String,
    cols: i64,
    rows: i64,
    gather_done: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    sessions: Arc<Mutex<HashMap<String, Arc<dyn PeerConnection>>>>,
    id: String,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let tx = self
                .gather_done
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(tx) = tx {
                let _ = tx.send(());
            }
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.id);
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        // Must spawn: blocking here would stall the connection driver.
        let terminal = self.terminal.clone();
        let terminal_id = self.terminal_id.clone();
        let (cols, rows) = (self.cols, self.rows);
        let sessions = Arc::clone(&self.sessions);
        let id = self.id.clone();
        tokio::spawn(async move {
            bridge(terminal, dc, terminal_id, cols, rows, sessions, id).await;
        });
    }
}

/// Bridges one data channel to one terminal attach, message for message.
/// When the bridge ends the peer connection leaves the session map and is
/// closed, whatever side hung up first.
async fn bridge(
    terminal: Arc<TerminalServer>,
    dc: Arc<dyn DataChannel>,
    terminal_id: String,
    cols: i64,
    rows: i64,
    sessions: Arc<Mutex<HashMap<String, Arc<dyn PeerConnection>>>>,
    id: String,
) {
    // Wait for the channel to open before attaching, so the ready frame
    // and the replay land on a channel that can carry them.
    loop {
        match dc.poll().await {
            Some(DataChannelEvent::OnOpen) => break,
            Some(DataChannelEvent::OnClose) | None => return,
            _ => continue,
        }
    }

    let label = dc.label().await.unwrap_or_default();
    if label != TERMINAL_LABEL {
        tracing::warn!("p2p {id}: refusing data channel {label:?}");
        let _ = dc.close().await;
        return;
    }

    let (client_side, engine_side) = tokio::io::duplex(1 << 20);
    let attach_terminal = terminal.clone();
    let attach_id = terminal_id.clone();
    let attach_task = tokio::spawn(async move {
        let _ = attach_terminal
            .attach(engine_side, attach_id, cols, rows)
            .await;
    });
    let (mut reader, writer) = ServerConn::new(client_side).split();

    loop {
        tokio::select! {
            event = dc.poll() => {
                match event {
                    Some(DataChannelEvent::OnMessage(msg)) => {
                        let op = if msg.is_string { OP_TEXT } else { OP_BINARY };
                        if writer.write_message(op, &msg.data).await.is_err() {
                            break;
                        }
                    }
                    Some(DataChannelEvent::OnClose) | None => break,
                    _ => {}
                }
            }
            message = reader.read_message() => {
                match message {
                    Ok((OP_BINARY, payload)) => {
                        let mut sent = true;
                        for chunk in payload.chunks(MAX_CHUNK) {
                            if dc.send(BytesMut::from(chunk)).await.is_err() {
                                sent = false;
                                break;
                            }
                        }
                        if !sent {
                            break;
                        }
                    }
                    Ok((OP_TEXT, payload)) => {
                        let text = String::from_utf8_lossy(&payload);
                        if dc.send_text(&text).await.is_err() {
                            break;
                        }
                    }
                    Ok((OP_CLOSE, _)) => {
                        let _ = dc.close().await;
                        break;
                    }
                    Ok(_) => {
                        // Pings stay inside the framed side; ICE consent
                        // is this transport's liveness signal now.
                    }
                    Err(_) => break,
                }
            }
        }
    }

    // Dropping the writer ends the framed side, which ends the attach.
    drop(writer);
    attach_task.abort();

    // The close is deferred to its own task: send() resolves once the frame
    // is queued, not once SCTP has carried it, and closing the channel in
    // the same breath can discard the last engine frame (the ready/error
    // this bridge exists in the first place to deliver first). Half a
    // second is several round trips of grace; the session map entry is
    // removed now, only the close waits.
    let pc = sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    let dc_close = dc.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = dc_close.close().await;
        if let Some(pc) = pc {
            let _ = pc.close().await;
        }
    });
    tracing::info!("p2p {id}: bridge ended for terminal {terminal_id}");
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

async fn offer(State(p2p): State<Arc<P2p>>, Json(request): Json<OfferRequest>) -> Response {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let (gather_tx, gather_rx) = oneshot::channel::<()>();
    let handler = Handler {
        terminal: p2p.terminal.clone(),
        terminal_id: request.terminal_id.clone(),
        cols: request.cols,
        rows: request.rows,
        gather_done: Arc::new(Mutex::new(Some(gather_tx))),
        sessions: Arc::clone(&p2p.sessions),
        id: id.clone(),
    };

    let mut media = MediaEngine::default();
    if let Err(err) = media.register_default_codecs() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
    }
    let registry = match register_default_interceptors(Registry::new(), &mut media) {
        Ok(registry) => registry,
        Err(err) => return error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };

    let pc: Arc<dyn PeerConnection> = match PeerConnectionBuilder::new()
        .with_configuration(
            RTCConfigurationBuilder::new()
                .with_ice_servers(vec![RTCIceServer {
                    urls: vec!["stun:stun.l.google.com:19302".to_owned()],
                    ..Default::default()
                }])
                .build(),
        )
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_handler(Arc::new(handler))
        .with_udp_addrs(vec!["0.0.0.0:0".to_owned()])
        .with_data_channel_send_buffer_limit(4 * 1024 * 1024)
        .build()
        .await
    {
        Ok(pc) => Arc::new(pc),
        Err(err) => return error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };

    let offer_sdp = match RTCSessionDescription::offer(request.sdp.clone()) {
        Ok(desc) => desc,
        Err(err) => {
            let _ = pc.close().await;
            return error(StatusCode::BAD_REQUEST, &err.to_string());
        }
    };
    if let Err(err) = pc.set_remote_description(offer_sdp).await {
        let _ = pc.close().await;
        return error(StatusCode::BAD_REQUEST, &err.to_string());
    }
    let answer = match pc.create_answer(None).await {
        Ok(answer) => answer,
        Err(err) => {
            let _ = pc.close().await;
            return error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    };
    if let Err(err) = pc.set_local_description(answer).await {
        let _ = pc.close().await;
        return error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
    }

    match tokio::time::timeout(GATHER_WAIT, gather_rx).await {
        Ok(Ok(())) => {}
        _ => tracing::warn!("p2p {id}: ICE gathering not complete in {GATHER_WAIT:?}; answering with a partial candidate set"),
    }

    let Some(local) = pc.local_description().await else {
        let _ = pc.close().await;
        return error(StatusCode::INTERNAL_SERVER_ERROR, "no local description");
    };

    p2p.sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), pc);
    tracing::info!(
        "p2p {id}: answer ready for terminal {:?}",
        request.terminal_id
    );

    (StatusCode::OK, Json(OfferResponse { id, sdp: local.sdp })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt as _;

    struct NullHandler {
        gathered: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for NullHandler {
        async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
            if state == RTCIceGatheringState::Complete {
                self.gathered
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    /// The whole exchange, offerer included: a complete offer through the
    /// signaling route gets a complete answer, the channel opens over ICE,
    /// and the terminal attach's first frame arrives on it. The attach
    /// itself may answer ready or an error frame (a test binary cannot
    /// spawn the term-holder), but either way a text frame proves the
    /// bridge carried a message from the engine side to the offerer.
    #[tokio::test]
    async fn signaling_answer_opens_the_channel_and_carries_a_frame() {
        let terminal = Arc::new(TerminalServer::new("test-token"));
        let app = router(terminal);

        let mut media = MediaEngine::default();
        media.register_default_codecs().unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media).unwrap();
        let gathered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(
                    RTCConfigurationBuilder::new()
                        .with_ice_servers(vec![RTCIceServer {
                            urls: vec!["stun:stun.l.google.com:19302".to_owned()],
                            ..Default::default()
                        }])
                        .build(),
                )
                .with_media_engine(media)
                .with_interceptor_registry(registry)
                .with_handler(Arc::new(NullHandler {
                    gathered: gathered.clone(),
                }))
                .with_udp_addrs(vec!["0.0.0.0:0".to_owned()])
                .build()
                .await
                .unwrap(),
        );
        let dc = pc.create_data_channel(TERMINAL_LABEL, None).await.unwrap();

        let offer = pc.create_offer(None).await.unwrap();
        pc.set_local_description(offer).await.unwrap();
        let gather_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !gathered.load(std::sync::atomic::Ordering::SeqCst)
            && tokio::time::Instant::now() < gather_deadline
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let offer_sdp = pc.local_description().await.unwrap().sdp;

        let body = serde_json::json!({
            "sdp": offer_sdp,
            "terminal_id": format!("p2p-test-{}", std::process::id()),
            "cols": 80,
            "rows": 24,
        })
        .to_string();
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/p2p/terminal")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let answer: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let answer_sdp = answer["sdp"].as_str().expect("answer carries an sdp");
        pc.set_remote_description(RTCSessionDescription::answer(answer_sdp.to_owned()).unwrap())
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut opened = false;
        let mut first_text: Option<String> = None;
        while tokio::time::Instant::now() < deadline && first_text.is_none() {
            match dc.poll().await {
                Some(DataChannelEvent::OnOpen) => opened = true,
                Some(DataChannelEvent::OnMessage(msg)) => {
                    if msg.is_string {
                        first_text = Some(String::from_utf8_lossy(&msg.data).into_owned());
                    }
                }
                Some(DataChannelEvent::OnClose) | None => break,
                _ => {}
            }
        }
        let _ = dc.close().await;
        let _ = pc.close().await;

        assert!(opened, "data channel never opened");
        let frame = first_text.expect("no frame arrived from the engine side");
        assert!(
            frame.contains("\"ready\"") || frame.contains("\"error\""),
            "unexpected first frame: {frame}"
        );
    }
}
