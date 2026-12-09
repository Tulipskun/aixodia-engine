//! Direct phone ↔ engine transport over WebRTC DataChannels.
//!
//! The Cloudflare tunnel and its data-path gateway were removed. The phone
//! still uses the Workers for one small thing — exchanging SDP and ICE during
//! setup — but every application byte (screen frames, terminal input, files,
//! RPC) travels directly between the two peers.
//!
//! The engine opens four DataChannels: `rpc`, `term`, `files` (reliable and
//! ordered) and `screen` (unordered, no retransmits — a stale frame is useless).
//! [`mux`] carries the frame protocol that used to run over the WebSocket
//! `/room` socket; the application code above it does not change.

pub mod gate;
pub mod mux;
pub mod pairing;
pub mod peer;
pub mod signaling;

pub use gate::{admit, Admission, GateError};
pub use pairing::{Allowlist, Identity, PairingProof};
pub use peer::{Channel, IceServer, Peer, Reliability, CHANNELS};
pub use signaling::{Client as SignalingClient, Signal, SignalKind};

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Runtime configuration for the P2P transport. Everything comes from the
/// environment so an operator can change it without rebuilding the engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Base URL of the signaling Worker, e.g. `https://signal.example.workers.dev`.
    pub signal_url: String,
    /// Optional bearer token for the signaling endpoints.
    pub signal_token: String,
    /// STUN/TURN servers. A deployment behind symmetric NAT must add TURN;
    /// there is deliberately no fallback to the old tunnel.
    pub ice_servers: Vec<IceServer>,
    /// Path to the file holding this engine's Ed25519 secret (base64).
    pub identity_path: String,
    /// Path to the JSON allowlist of paired device public keys.
    pub allowlist_path: String,
}

impl Config {
    /// Reads configuration from `AIXODIA_P2P_*` variables.
    pub fn from_env() -> anyhow::Result<Self> {
        let signal_url = std::env::var("AIXODIA_P2P_SIGNAL_URL")
            .unwrap_or_default()
            .trim()
            .to_string();
        if signal_url.is_empty() {
            anyhow::bail!(
                "AIXODIA_P2P_SIGNAL_URL is required; set it to the signaling Worker base URL"
            );
        }
        let signal_token = std::env::var("AIXODIA_P2P_SIGNAL_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string();
        let ice_servers = match std::env::var("AIXODIA_P2P_ICE_SERVERS") {
            Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)?,
            _ => peer::default_ice_servers(),
        };
        let state = aixodia_path();
        let identity_path = std::env::var("AIXODIA_P2P_IDENTITY").unwrap_or_else(|_| {
            state
                .join("p2p-identity.key")
                .to_string_lossy()
                .into_owned()
        });
        let allowlist_path = std::env::var("AIXODIA_P2P_ALLOWLIST").unwrap_or_else(|_| {
            state
                .join("p2p-allowlist.json")
                .to_string_lossy()
                .into_owned()
        });
        Ok(Self {
            signal_url,
            signal_token,
            ice_servers,
            identity_path,
            allowlist_path,
        })
    }
}

fn aixodia_path() -> std::path::PathBuf {
    std::path::PathBuf::from(
        std::env::var("AIXODIA_STATE_DIR").unwrap_or_else(|_| "~/.aixodia".to_string()),
    )
}

/// Loads (or creates) this engine's identity, and the paired-device allowlist.
pub fn load_identity_and_allowlist(
    config: &Config,
) -> anyhow::Result<(Arc<Identity>, Arc<Allowlist>)> {
    let identity = match std::fs::read_to_string(&config.identity_path) {
        Ok(text) => Identity::from_base64(text.trim())?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let identity = Identity::generate();
            if let Some(parent) = std::path::Path::new(&config.identity_path).parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&config.identity_path, identity.to_base64())?;
            tracing::info!("generated a new P2P identity at {}", config.identity_path);
            identity
        }
        Err(err) => return Err(err.into()),
    };
    let allowlist = match std::fs::read_to_string(&config.allowlist_path) {
        Ok(text) => Allowlist::from_json(&text)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let list = Allowlist::new();
            if let Some(parent) = std::path::Path::new(&config.allowlist_path).parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&config.allowlist_path, list.to_json())?;
            list
        }
        Err(err) => return Err(err.into()),
    };
    Ok((Arc::new(identity), Arc::new(allowlist)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_requires_a_signaling_url() {
        std::env::remove_var("AIXODIA_P2P_SIGNAL_URL");
        assert!(Config::from_env().is_err());
    }

    #[test]
    fn ice_servers_parse_from_json() {
        let text = r#"[{"urls":["turn:turn.example:3478"],"username":"u","credential":"p"}]"#;
        let servers: Vec<IceServer> = serde_json::from_str(text).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].username, "u");
    }
}
