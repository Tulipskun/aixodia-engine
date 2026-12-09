//! Rendezvous through the existing Workers.
//!
//! WebRTC needs one thing before it can connect: a way for two peers to
//! exchange SDP offers/answers and ICE candidates. This module uses the
//! existing Cloudflare Workers + D1 only as that mailbox. No application data
//! ever passes through it — once the DataChannel is open, the signaling
//! connection is idle.
//!
//! The wire format is deliberately small and JSON so the Worker is a dumb
//! relay. Each device has an inbox keyed by its public key hash; a peer writes
//! a message, the other polls. Short polling is fine: signaling happens once
//! per connection, not per frame.

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};

/// One signaling message, relayed verbatim by the Worker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Signal {
    /// The recipient's inbox (base64 public key hash).
    pub to: String,
    /// The sender's inbox, so replies know where to go.
    pub from: String,
    pub kind: SignalKind,
    /// SDP text or an ICE candidate JSON blob.
    pub payload: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    Offer,
    Answer,
    IceCandidate,
    /// The engine's challenge for a pairing handshake.
    Challenge,
    /// A device's signed proof of possession.
    Proof,
    /// Ends a rendezvous, so a stale inbox is not reused.
    Bye,
}

/// A client for the signaling Worker's inbox API.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    /// Bearer token minted by the auth Worker, if the deployment still gates
    /// the signaling endpoints. The endpoints themselves verify the pairing
    /// signature, so this is optional.
    token: String,
}

impl Client {
    pub fn new(base_url: &str, token: &str) -> anyhow::Result<Self> {
        let base = base_url.trim_end_matches('/').to_string();
        let parsed = url::Url::parse(&base)?;
        if parsed.scheme() != "https" && parsed.scheme() != "http" {
            anyhow::bail!("signaling URL must be http(s)");
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            base,
            token: token.to_string(),
        })
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if !self.token.is_empty() {
            if let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", self.token)) {
                headers.insert(AUTHORIZATION, value);
            }
        }
        headers
    }

    /// Posts a message into a peer's inbox.
    pub async fn send(&self, signal: &Signal) -> anyhow::Result<()> {
        let response = self
            .http
            .post(format!("{}/signal", self.base))
            .headers(self.headers())
            .json(signal)
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!("signaling send: HTTP {}", response.status());
        }
        Ok(())
    }

    /// Drains all messages addressed to `inbox`, oldest first.
    pub async fn poll(&self, inbox: &str) -> anyhow::Result<Vec<Signal>> {
        let response = self
            .http
            .get(format!("{}/signal", self.base))
            .headers(self.headers())
            .query(&[("to", inbox)])
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!("signaling poll: HTTP {}", response.status());
        }
        Ok(response.json().await?)
    }

    /// Waits for one message of a given kind, polling at `interval`. Used once
    /// per connection while negotiating; not on the data path.
    pub async fn await_kind(
        &self,
        inbox: &str,
        kind: SignalKind,
        interval: Duration,
        attempts: usize,
    ) -> anyhow::Result<Signal> {
        for _ in 0..attempts {
            for message in self.poll(inbox).await? {
                if message.kind == kind {
                    return Ok(message);
                }
            }
            tokio::time::sleep(interval).await;
        }
        anyhow::bail!("timed out waiting for {kind:?} in {inbox}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signal_round_trips_through_json() {
        let signal = Signal {
            to: "device-a".to_string(),
            from: "engine".to_string(),
            kind: SignalKind::Offer,
            payload: "v=0...".to_string(),
        };
        let json = serde_json::to_string(&signal).unwrap();
        let decoded: Signal = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, signal);
    }

    #[test]
    fn signal_kinds_use_snake_case_on_the_wire() {
        let json = serde_json::to_string(&SignalKind::IceCandidate).unwrap();
        assert_eq!(json, "\"ice_candidate\"");
    }

    #[test]
    fn a_bad_signaling_url_is_rejected() {
        assert!(Client::new("ftp://example.com", "").is_err());
    }
}
