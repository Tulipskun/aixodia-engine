//! Device identity and pairing.
//!
//! With the Cloudflare Access layer gone, the engine is reached directly over
//! P2P. It holds a root-capable file API, so a phone must prove it is a device
//! the operator paired before any DataChannel is allowed to carry traffic.
//!
//! Both sides generate an Ed25519 keypair. Pairing shows a short SAS derived
//! from the two public keys: the operator compares it on the phone and the
//! engine, which binds the connection to the keys actually in the handshake.
//! An attacker who can rewrite SDP through the signaling server still cannot
//! substitute its own key without changing the SAS.

use std::collections::HashSet;
use std::sync::RwLock;

use base64::Engine as _;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The domain separator for pairing signatures. A signature over a bare public
/// key could be replayed in another protocol; this cannot.
const SIGNING_CONTEXT: &[u8] = b"aixodia-p2p-pairing-v1";

/// A device's long-term identity. Only the public half is ever sent over the
/// wire; the signing key stays in the engine's state dir (or the phone's
/// keystore).
#[derive(Clone)]
pub struct Identity {
    signing: SigningKey,
}

impl Identity {
    /// Generates a fresh identity. Call once on first boot and persist
    /// [`to_base64`] to disk.
    pub fn generate() -> Self {
        Self {
            signing: SigningKey::generate(&mut OsRng),
        }
    }

    /// Restores an identity from its base64 secret. The 32-byte seed is all
    /// that is needed; the public key is derived from it.
    pub fn from_base64(encoded: &str) -> anyhow::Result<Self> {
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)?;
        let seed: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("identity seed must be 32 bytes"))?;
        Ok(Self {
            signing: SigningKey::from_bytes(&seed),
        })
    }

    pub fn to_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.signing.to_bytes())
    }

    pub fn public(&self) -> VerifyingKey {
        self.signing.verifying_key()
    }

    pub fn public_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.public().to_bytes())
    }

    /// Signs a challenge, proving possession of the private half.
    pub fn sign(&self, challenge: &[u8]) -> Vec<u8> {
        let mut message = SIGNING_CONTEXT.to_vec();
        message.extend_from_slice(challenge);
        self.signing.sign(&message).to_bytes().to_vec()
    }
}

/// The allowlist of paired devices, keyed by their base64 public key.
#[derive(Default)]
pub struct Allowlist {
    keys: RwLock<HashSet<String>>,
}

impl Allowlist {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads the allowlist from a JSON array of base64 public keys.
    pub fn from_json(text: &str) -> anyhow::Result<Self> {
        let keys: Vec<String> = serde_json::from_str(text)?;
        Ok(Self {
            keys: RwLock::new(keys.into_iter().collect()),
        })
    }

    pub fn to_json(&self) -> String {
        let keys: Vec<String> = self
            .keys
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        serde_json::to_string(&keys).unwrap_or_else(|_| "[]".to_string())
    }

    pub fn add(&self, public_base64: &str) {
        self.keys
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(public_base64.to_string());
    }

    /// Removes a device. A revoked key stops working on the next connection —
    /// there is no token cache TTL to wait out.
    pub fn remove(&self, public_base64: &str) {
        self.keys
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(public_base64);
    }

    pub fn contains(&self, public_base64: &str) -> bool {
        self.keys
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(public_base64)
    }

    /// Verifies a device's proof of possession against the allowlist.
    pub fn verify(&self, public_base64: &str, challenge: &[u8], signature: &[u8]) -> bool {
        if !self.contains(public_base64) {
            return false;
        }
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(public_base64) else {
            return false;
        };
        let Ok(array) = <[u8; 32]>::try_from(bytes.as_slice()) else {
            return false;
        };
        let Ok(key) = VerifyingKey::from_bytes(&array) else {
            return false;
        };
        let Ok(sig_bytes) = <[u8; 64]>::try_from(signature) else {
            return false;
        };
        let mut message = SIGNING_CONTEXT.to_vec();
        message.extend_from_slice(challenge);
        key.verify(&message, &Signature::from_bytes(&sig_bytes))
            .is_ok()
    }
}

/// The short authentication string both sides derive from the exchange of
/// public keys. Six digits is 20 bits — enough that an operator comparing them
/// detects an interception, short enough to read aloud.
pub fn sas(local_public: &VerifyingKey, remote_public: &VerifyingKey, nonce: &[u8]) -> String {
    // Canonicalize the two keys so both sides derive the same code regardless
    // of which one considers itself "local". Without this, the phone and the
    // engine would display two different numbers and pairing could never work.
    let mut a = local_public.to_bytes();
    let mut b = remote_public.to_bytes();
    if a > b {
        std::mem::swap(&mut a, &mut b);
    }
    let mut hasher = Sha256::new();
    hasher.update(SIGNING_CONTEXT);
    hasher.update(a);
    hasher.update(b);
    hasher.update(nonce);
    let digest = hasher.finalize();
    let number = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{number:06}")
}

/// The handshake payload a device sends to prove it is the paired one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingProof {
    pub public_key: String,
    /// A random challenge the engine issued, echoed back signed.
    pub nonce: String,
    pub signature: String,
}

impl PairingProof {
    pub fn new(identity: &Identity, nonce: &str) -> Self {
        let signature = identity.sign(nonce.as_bytes());
        Self {
            public_key: identity.public_base64(),
            nonce: nonce.to_string(),
            signature: base64::engine::general_purpose::STANDARD.encode(signature),
        }
    }

    pub fn verify(&self, allowlist: &Allowlist, expected_nonce: &str) -> bool {
        if self.nonce != expected_nonce {
            return false;
        }
        let Ok(signature) = base64::engine::general_purpose::STANDARD.decode(&self.signature)
        else {
            return false;
        };
        allowlist.verify(&self.public_key, expected_nonce.as_bytes(), &signature)
    }
}

/// A fresh, unpredictable challenge for one handshake.
pub fn new_nonce() -> String {
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut OsRng, &mut bytes);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_survives_a_base64_round_trip() {
        let id = Identity::generate();
        let restored = Identity::from_base64(&id.to_base64()).unwrap();
        assert_eq!(id.public_base64(), restored.public_base64());
    }

    #[test]
    fn only_a_paired_device_can_prove_possession() {
        let engine = Identity::generate();
        let phone = Identity::generate();
        let stranger = Identity::generate();
        let allowlist = Allowlist::new();
        allowlist.add(&phone.public_base64());

        let nonce = new_nonce();
        let proof = PairingProof::new(&phone, &nonce);
        assert!(proof.verify(&allowlist, &nonce));

        let bad = PairingProof::new(&stranger, &nonce);
        assert!(!bad.verify(&allowlist, &nonce));
        assert!(!engine.public_base64().is_empty());
    }

    #[test]
    fn a_revoked_device_is_refused_immediately() {
        let phone = Identity::generate();
        let allowlist = Allowlist::new();
        allowlist.add(&phone.public_base64());
        let nonce = new_nonce();
        let proof = PairingProof::new(&phone, &nonce);
        assert!(proof.verify(&allowlist, &nonce));

        allowlist.remove(&phone.public_base64());
        assert!(!proof.verify(&allowlist, &nonce));
    }

    #[test]
    fn a_stale_nonce_is_refused() {
        let phone = Identity::generate();
        let allowlist = Allowlist::new();
        allowlist.add(&phone.public_base64());
        let proof = PairingProof::new(&phone, "original");
        assert!(!proof.verify(&allowlist, "different"));
    }

    #[test]
    fn sas_is_stable_and_order_independent() {
        let a = Identity::generate();
        let b = Identity::generate();
        let nonce = b"shared-nonce";
        let left = sas(&a.public(), &b.public(), nonce);
        let right = sas(&b.public(), &a.public(), nonce);
        assert_eq!(left, right, "both peers must see the same SAS");
        assert_eq!(left.len(), 6);
        assert!(left.bytes().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn pairing_state_survives_a_json_round_trip() {
        let phone = Identity::generate();
        let allowlist = Allowlist::new();
        allowlist.add(&phone.public_base64());
        let restored = Allowlist::from_json(&allowlist.to_json()).unwrap();
        assert!(restored.contains(&phone.public_base64()));
    }
}
