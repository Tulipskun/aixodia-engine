//! Direct UDP transport: a Tailscale-style magicsock-lite for the room.
//!
//! The engine binds a fixed UDP port. Its NAT has been measured to be
//! port-preserving, so the STUN-mapped address of that socket is a
//! stable public endpoint the phone can dial directly — no candidate
//! guessing on this side at all. The phone sends authenticated HELLO
//! packets to that endpoint; the engine learns the phone's real
//! address from the packet source (endpoint learning, exactly like a
//! mesh VPN's roaming) and replies to it. Once a HELLO is acked, every
//! channel's packets flow over this socket; the WebSocket remains the
//! fallback and the rendezvous that tells the phone where to dial.
//!
//! Every datagram is ChaCha20-Poly1305 sealed with a key derived from
//! the shared session token, so an address is only ever learned from a
//! packet that proves knowledge of the token.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Key, Nonce,
};
use rand::RngCore;
use sha2::{Digest, Sha256};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::link::Event;
use crate::wire::Packet;

/// Fixed port on purpose: one socket per engine process, with the
/// STUN-mapped address published to the phone. Sessions are kicked
/// one-at-a-time (see lib.rs), so the single learned peer always
/// belongs to the live session and return traffic agrees with the
/// published endpoint exactly.
pub(crate) const UDP_PORT: u16 = 40241;

const MAGIC: u8 = 0xA1;
const T_HELLO: u8 = 1;
const T_HELLO_ACK: u8 = 2;
const T_DATA: u8 = 3;
const T_PING: u8 = 4;
const T_PONG: u8 = 5;

/// How long the direct path counts as proved after the last valid
/// packet from the phone. Past this, sending falls back to the
/// WebSocket while HELLO/PING keep trying to reprove — the same
/// suspend-not-teardown semantics as the RTC attempts. Generous
/// versus the phone's 2s ping cadence: a single lost ping must not
/// flap the transport to the WebSocket.
const PROVED_WINDOW: Duration = Duration::from_secs(15);

const MAX_DATAGRAM: usize = 64 * 1024;

/// Key for the UDP sealing, derived from the shared session token.
pub(crate) fn derive_key(session_token: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(session_token.as_bytes());
    hasher.update(b"aixodia-udp-v1");
    hasher.finalize().into()
}

#[derive(Clone)]
pub struct DirectUdp {
    socket: Arc<UdpSocket>,
    cipher: ChaCha20Poly1305,
    peer: Arc<Mutex<Option<SocketAddr>>>,
    last_rx: Arc<Mutex<Option<Instant>>>,
    /// Phone's srflx base address from ICE trickle, sprayed with HELLOs
    /// until a packet from the phone lands: this NAT filters inbound by
    /// exact endpoint, so the engine must send first to open the door.
    /// Timestamped so the spray stops when the phone goes away.
    probe_base: Arc<Mutex<Option<(SocketAddr, Instant)>>>,
}

impl DirectUdp {
    /// Bind the fixed port and discover our public endpoint via STUN
    /// (from this very socket, so the published address is the mapping
    /// a peer actually reaches). Falls back to the local address when
    /// STUN is unreachable — direct then only works locally, and the
    /// WebSocket fallback covers the rest.
    pub(crate) async fn bind(key: [u8; 32]) -> Option<(Self, SocketAddr)> {
        let socket = match UdpSocket::bind(("0.0.0.0", UDP_PORT)).await {
            Ok(socket) => socket,
            Err(err) => {
                tracing::warn!(%err, "room udp: cannot bind port {UDP_PORT}, direct disabled");
                return None;
            }
        };
        let public = discover_public(&socket).await.unwrap_or_else(|| {
            socket
                .local_addr()
                .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], UDP_PORT)))
        });
        let direct = Self {
            socket: Arc::new(socket),
            cipher: ChaCha20Poly1305::new(Key::from_slice(&key)),
            peer: Arc::new(Mutex::new(None)),
            last_rx: Arc::new(Mutex::new(None)),
            probe_base: Arc::new(Mutex::new(None)),
        };
        tracing::info!(%public, "room udp: direct endpoint published");
        Some((direct, public))
    }

    /// Forget the learned peer. Called at each new session start: the
    /// socket is process-wide, so a previous phone's address must not
    /// suppress probing for the phone that just connected.
    pub(crate) fn clear_peer(&self) {
        if let Ok(mut peer) = self.peer.lock() {
            *peer = None;
        }
        if let Ok(mut last) = self.last_rx.lock() {
            *last = None;
        }
    }

    pub(crate) fn is_proved(&self) -> bool {
        let peer_ok = self.peer.lock().map(|peer| peer.is_some()).unwrap_or(false);
        let fresh = self
            .last_rx
            .lock()
            .ok()
            .and_then(|last| *last)
            .is_some_and(|at| at.elapsed() < PROVED_WINDOW);
        peer_ok && fresh
    }

    /// Seal and send one room packet (already wire-encoded) to the
    /// learned phone address. False when no peer is known yet or the
    /// socket refuses — the caller falls back to the WebSocket.
    pub(crate) async fn send_packet(&self, packet: &[u8]) -> bool {
        let Some(peer) = self.peer.lock().ok().and_then(|peer| *peer) else {
            return false;
        };
        self.seal_send(peer, T_DATA, packet).await
    }

    async fn seal_send(&self, peer: SocketAddr, kind: u8, payload: &[u8]) -> bool {
        let mut nonce = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce);
        let mut plain = Vec::with_capacity(2 + payload.len());
        plain.push(MAGIC);
        plain.push(kind);
        plain.extend_from_slice(payload);
        let Ok(sealed) = self
            .cipher
            .encrypt(&Nonce::from_slice(&nonce), Payload::from(plain.as_slice()))
        else {
            return false;
        };
        let mut datagram = Vec::with_capacity(12 + sealed.len());
        datagram.extend_from_slice(&nonce);
        datagram.extend_from_slice(&sealed);
        self.socket.send_to(&datagram, peer).await.is_ok()
    }

    fn open(&self, datagram: &[u8]) -> Option<(u8, Vec<u8>)> {
        if datagram.len() <= 12 + 16 {
            return None;
        }
        let (nonce, sealed) = datagram.split_at(12);
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(nonce), Payload::from(sealed))
            .ok()?;
        if plain.len() < 2 || plain[0] != MAGIC {
            return None;
        }
        Some((plain[1], plain[2..].to_vec()))
    }

    /// Receive loop: authenticates every datagram before trusting its
    /// source address, learns/refreshes the peer endpoint from valid
    /// HELLO/PING/DATA, answers probes, and routes DATA room packets
    /// into their channel links. Routes come from the live-session
    /// slot (set/cleared by serve()); with no live session, DATA is
    /// dropped but HELLO/PING still get answers.
    pub(crate) fn spawn_recv(
        self,
        routes: Arc<Mutex<Option<(u64, [mpsc::Sender<Event>; 4])>>>,
        shutdown: tokio_util::sync::CancellationToken,
    ) {
        tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_DATAGRAM];
            loop {
                let received = tokio::select! {
                    _ = shutdown.cancelled() => break,
                    result = self.socket.recv_from(&mut buf) => result,
                };
                let (n, src) = match received {
                    Ok(pair) => pair,
                    Err(_) => continue,
                };
                let Some((kind, payload)) = self.open(&buf[..n]) else {
                    tracing::debug!(%src, len = n, "room udp: undecryptable datagram dropped");
                    continue;
                };
                tracing::debug!(%src, kind, len = n, "room udp: datagram received");
                // Any authenticated datagram teaches us the peer's real
                // address (including HELLO_ACK replies to our spray).
                self.learn(src);
                match kind {
                    T_HELLO => {
                        self.seal_send(src, T_HELLO_ACK, &payload).await;
                    }
                    T_PING => {
                        self.seal_send(src, T_PONG, &payload).await;
                    }
                    T_DATA => match Packet::decode(payload.into()) {
                        Ok((channel, seq, packet)) => {
                            let sender = routes.lock().ok().and_then(|slot| {
                                slot.as_ref()
                                    .map(|(_, chans)| chans[channel as usize].clone())
                            });
                            if let Some(sender) = sender {
                                let _ = sender.send(Event::Packet(seq, packet)).await;
                            }
                        }
                        Err(err) => {
                            tracing::debug!(%err, "room udp: bad data packet");
                        }
                    },
                    _ => {}
                }
            }
        });
    }

    /// Remember the phone's srflx base address from an ICE-trickled
    /// candidate, so the probe spray below can sweep its port range.
    pub(crate) fn note_peer_candidate(&self, candidate: &str) {
        let tokens: Vec<&str> = candidate.split_whitespace().collect();
        if tokens.len() < 8 || tokens[6] != "typ" || tokens[7] != "srflx" {
            return;
        }
        let (Ok(ip), Ok(port)) = (
            tokens[4].parse::<std::net::Ipv4Addr>(),
            tokens[5].parse::<u16>(),
        ) else {
            return;
        };
        let addr = SocketAddr::from((ip, port));
        if let Ok(mut base) = self.probe_base.lock() {
            if base.map(|(seen, _)| seen) != Some(addr) {
                tracing::debug!(%addr, "room udp: probing toward phone candidate");
            }
            *base = Some((addr, Instant::now()));
        }
    }

    /// Spray HELLOs across the phone's predicted port range until a
    /// packet from the phone lands (which sets the learned peer and
    /// stops the spray). The sweep covers the whole port range from
    /// the latest candidate base outward (±32768 reaches every port):
    /// observed bases jump by thousands of ports between dials on this
    /// CGNAT, so any narrower window misses the direct socket's live
    /// mapping entirely. Sweeps stop when no candidate has been noted
    /// for two minutes (phone gone) or once learned.
    pub(crate) fn spawn_probe(self, shutdown: tokio_util::sync::CancellationToken) {
        tokio::spawn(async move {
            const RANGE: i32 = 32768;
            let mut offsets: Vec<i32> = vec![0];
            for radius in 1..=RANGE {
                offsets.push(radius);
                offsets.push(-radius);
            }
            let mut index = 0usize;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
                if self.is_proved() {
                    continue;
                }
                let noted = self.probe_base.lock().ok().and_then(|base| *base);
                let Some((base, noted_at)) = noted else {
                    continue;
                };
                if noted_at.elapsed() > Duration::from_secs(120) {
                    continue;
                }
                let mut sent = 0u32;
                for _ in 0..64 {
                    let delta = offsets[index % offsets.len()];
                    index += 1;
                    let Some(port) = base.port().checked_add_signed(delta as i16) else {
                        continue;
                    };
                    if port == 0 {
                        continue;
                    }
                    let mut target = base;
                    target.set_port(port);
                    if self.seal_send(target, T_HELLO, b"probe").await {
                        sent += 1;
                    }
                }
                if index % offsets.len() < 64 {
                    tracing::debug!(%base, sent, "room udp: probe sweep wrapped");
                }
            }
        });
    }

    fn learn(&self, src: SocketAddr) {
        if let Ok(mut peer) = self.peer.lock() {
            if *peer != Some(src) {
                tracing::info!(%src, "room udp: peer endpoint learned");
            }
            *peer = Some(src);
        }
        if let Ok(mut last) = self.last_rx.lock() {
            *last = Some(Instant::now());
        }
    }
}

async fn discover_public(socket: &UdpSocket) -> Option<SocketAddr> {
    let mut txn = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut txn);
    let mut request = Vec::with_capacity(20);
    request.extend_from_slice(&0x0001u16.to_be_bytes());
    request.extend_from_slice(&0u16.to_be_bytes());
    request.extend_from_slice(&0x2112A442u32.to_be_bytes());
    request.extend_from_slice(&txn);
    socket
        .send_to(&request, ("stun.l.google.com", 19302))
        .await
        .ok()?;
    let mut buf = [0u8; 1024];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buf))
        .await
        .ok()?
        .ok()?;
    parse_xor_mapped(&buf[..n])
}

fn parse_xor_mapped(message: &[u8]) -> Option<SocketAddr> {
    let mut off = 20;
    while off + 4 <= message.len() {
        let typ = u16::from_be_bytes([message[off], message[off + 1]]);
        let len = u16::from_be_bytes([message[off + 2], message[off + 3]]) as usize;
        off += 4;
        if typ == 0x0020 && len >= 8 && off + 8 <= message.len() {
            let xport = u16::from_be_bytes([message[off + 2], message[off + 3]]) ^ 0x2112;
            let xip = u32::from_be_bytes([
                message[off + 4],
                message[off + 5],
                message[off + 6],
                message[off + 7],
            ]) ^ 0x2112A442;
            return Some(SocketAddr::from((std::net::Ipv4Addr::from(xip), xport)));
        }
        off += len + ((4 - len % 4) % 4);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_key_is_stable_and_token_bound() {
        let a = derive_key("00".repeat(32).as_str());
        let b = derive_key("00".repeat(32).as_str());
        let c = derive_key("11".repeat(32).as_str());
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[tokio::test]
    async fn seal_open_roundtrip_rejects_tamper() {
        let key = derive_key("test-token-material-for-udp-unit-test");
        let direct = DirectUdp {
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            cipher: ChaCha20Poly1305::new(Key::from_slice(&key)),
            peer: Arc::new(Mutex::new(None)),
            last_rx: Arc::new(Mutex::new(None)),
            probe_base: Arc::new(Mutex::new(None)),
        };
        // Build a datagram the way seal_send does, then open it back.
        let payload = b"hello-room";
        let nonce = [7u8; 12];
        let mut plain = vec![MAGIC, T_DATA];
        plain.extend_from_slice(payload);
        let sealed = direct
            .cipher
            .encrypt(&Nonce::from_slice(&nonce), Payload::from(plain.as_slice()))
            .unwrap();
        let mut datagram = nonce.to_vec();
        datagram.extend_from_slice(&sealed);
        let (kind, opened) = direct.open(&datagram).expect("opens");
        assert_eq!(kind, T_DATA);
        assert_eq!(opened, payload);
        let mut tampered = datagram.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        assert!(direct.open(&tampered).is_none());
    }
}
