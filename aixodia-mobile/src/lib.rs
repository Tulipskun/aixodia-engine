//! The peer registry that survives the chat removal.
//!
//! The old crate carried the chat socket: one WebSocket per phone, JSON frames,
//! bearer token in the handshake. Chat is gone. What remains is the part that
//! does not depend on chat: tracking connected peers so the engine can push a
//! daemon frame to all of them at once. P2P will register its DataChannels here
//! as peers.

use std::sync::{Arc, Mutex};

use aixodia_wsock::{Error as WsError, OP_TEXT};
use serde::{Deserialize, Serialize};
use tokio::io::WriteHalf;

/// Everything the hub needs of a peer's transport. It is a trait rather than a
/// concrete writer so the hub does not have to name the upgraded stream type.
#[async_trait::async_trait]
pub trait FrameWriter: Send + Sync {
    async fn write_frame(&mut self, op: u8, payload: &[u8]) -> Result<(), WsError>;
}

#[async_trait::async_trait]
impl<S> FrameWriter for aixodia_wsock::MessageWriter<WriteHalf<S>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    async fn write_frame(&mut self, op: u8, payload: &[u8]) -> Result<(), WsError> {
        self.write_message(op, payload).await
    }
}

/// The frame a peer reads. Only the daemon presence frame survives; every chat
/// field (delta, trace, message, done, error) was deleted with the chat system.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct OutFrame {
    source: String,
    kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    daemon_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    daemon_version: String,
    daemon_started: i64,
    daemon_online: bool,
}

struct Peer {
    writer: tokio::sync::Mutex<Box<dyn FrameWriter>>,
}

impl Peer {
    async fn send(&self, mut frame: OutFrame) -> Result<(), WsError> {
        frame.source = "ai".to_string();
        let data = serde_json::to_vec(&frame).unwrap_or_else(|_| b"{}".to_vec());
        self.writer.lock().await.write_frame(OP_TEXT, &data).await
    }
}

/// Tracks every connected peer so the daemon can push a frame to all of them at
/// once, with no polling and no second connection per peer.
#[derive(Default)]
pub struct Hub {
    peers: Mutex<Vec<Arc<Peer>>>,
}

impl Hub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a peer's writer. P2P calls this when a DataChannel opens and
    /// [`remove`](Self::remove) when it closes.
    pub fn add(&self, writer: Box<dyn FrameWriter>) -> Arc<()> {
        let peer = Arc::new(Peer {
            writer: tokio::sync::Mutex::new(writer),
        });
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(peer.clone());
        // The token keeps `add`'s signature forward-compatible with a future
        // per-peer handle; the hub keeps the strong reference for now.
        Arc::new(())
    }

    /// Drops a peer by its writer's identity is not possible through the trait,
    /// so the hub clears all peers when asked. P2P re-registers the survivors.
    pub fn clear(&self) {
        self.peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Pushes one daemon frame to every connected peer. No heartbeat is stored
    /// or sent. No peers connected, no frame sent.
    pub async fn broadcast_daemon(
        &self,
        url: &str,
        version: &str,
        started: i64,
        online: bool,
    ) -> Option<WsError> {
        let peers: Vec<Arc<Peer>> = self.peers.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let frame = OutFrame {
            kind: "daemon".to_string(),
            daemon_url: url.to_string(),
            daemon_version: version.to_string(),
            daemon_started: started,
            daemon_online: online,
            ..OutFrame::default()
        };
        let mut first_err = None;
        for peer in peers {
            if let Err(err) = peer.send(frame.clone()).await {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        first_err
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_frame_serializes_with_the_wire_field_names() {
        let frame = OutFrame {
            source: "ai".to_string(),
            kind: "daemon".to_string(),
            daemon_url: "https://engine.example".to_string(),
            daemon_version: "v1".to_string(),
            daemon_started: 123,
            daemon_online: true,
        };
        let value = serde_json::to_value(&frame).unwrap();
        assert_eq!(value["kind"], "daemon");
        assert_eq!(value["daemon_url"], "https://engine.example");
        assert_eq!(value["daemon_online"], true);
    }
}
