//! The admission gate: a phone must prove it owns a paired Ed25519 key before
//! the engine will negotiate a WebRTC connection with it.
//!
//! The engine issues a fresh nonce, the phone signs it, and the engine checks
//! the signature against its on-disk allowlist. A device removed from the
//! allowlist fails on the very next handshake; nothing is cached. The SAS is
//! returned so the operator can compare it out of band (QR / read-aloud)
//! before confirming the pairing — that is what defeats an active MITM at the
//! signaling server.

use std::sync::Arc;
use std::time::Duration;

use crate::pairing::{new_nonce, sas, PairingProof};
use crate::signaling::{Client as SignalingClient, Signal, SignalKind};
use base64::Engine as _;

use super::{Allowlist, Identity};

/// Result of admitting one connection request.
#[derive(Debug)]
pub struct Admission {
    pub nonce: String,
    pub sas: String,
    pub public_key: String,
}

/// Errors from the admission handshake.
#[derive(Debug, thiserror::Error)]
pub enum GateError {
    #[error("signaling: {0}")]
    Signaling(String),
    #[error("timed out waiting for pairing proof")]
    Timeout,
    #[error("pairing proof is invalid or the device is not paired")]
    Rejected,
}

/// Issues a challenge to `phone_inbox` and waits for the signed proof. Only a
/// device whose public key is on `allowlist` and whose signature verifies is
/// admitted. The caller is expected to display `sas` for out-of-band approval.
pub async fn admit(
    signal: &SignalingClient,
    identity: &Identity,
    allowlist: &Arc<Allowlist>,
    phone_inbox: &str,
    engine_inbox: &str,
    poll_interval: Duration,
    attempts: usize,
) -> Result<Admission, GateError> {
    let nonce = new_nonce();
    let challenge = Signal {
        to: phone_inbox.to_string(),
        from: engine_inbox.to_string(),
        kind: SignalKind::Challenge,
        payload: nonce.clone(),
    };
    signal
        .send(&challenge)
        .await
        .map_err(|e| GateError::Signaling(e.to_string()))?;

    let proof_signal = signal
        .await_kind(engine_inbox, SignalKind::Proof, poll_interval, attempts)
        .await
        .map_err(|_| GateError::Timeout)?;
    let proof: PairingProof =
        serde_json::from_str(&proof_signal.payload).map_err(|_| GateError::Rejected)?;
    if !proof.verify(allowlist, &nonce) {
        return Err(GateError::Rejected);
    }

    // A valid signature already proves the key is well-formed, but parse it
    // again to derive the SAS from the actual keys in the handshake.
    let remote_bytes = base64::engine::general_purpose::STANDARD
        .decode(&proof.public_key)
        .map_err(|_| GateError::Rejected)?;
    let array: [u8; 32] = remote_bytes.try_into().map_err(|_| GateError::Rejected)?;
    let remote =
        ed25519_dalek::VerifyingKey::from_bytes(&array).map_err(|_| GateError::Rejected)?;
    let code = sas(&identity.public(), &remote, nonce.as_bytes());

    Ok(Admission {
        nonce,
        sas: code,
        public_key: proof.public_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::Identity;

    #[test]
    fn an_admitted_device_gets_the_same_sas_as_the_engine() {
        let engine = Identity::generate();
        let phone = Identity::generate();
        let nonce = new_nonce();
        let phone_code = crate::pairing::sas(&phone.public(), &engine.public(), nonce.as_bytes());
        let engine_code = crate::pairing::sas(&engine.public(), &phone.public(), nonce.as_bytes());
        assert_eq!(engine_code, phone_code);
    }

    #[test]
    fn revocation_removes_admission() {
        let phone = Identity::generate();
        let allowlist = Allowlist::new();
        allowlist.add(&phone.public_base64());
        let nonce = new_nonce();
        let proof = PairingProof::new(&phone, &nonce);
        assert!(proof.verify(&allowlist, &nonce));
        allowlist.remove(&phone.public_base64());
        assert!(!proof.verify(&allowlist, &nonce));
    }
}
