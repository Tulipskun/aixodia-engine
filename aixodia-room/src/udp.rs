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

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Key, Nonce,
};
use rand::RngCore;
use sha2::{Digest, Sha256};
use tokio::net::UdpSocket;

use crate::hub::Routes;
use crate::link::Event;
use crate::stun::{discover_public, egress_public_fallback};
use crate::wire::Packet;

// One socket per engine process, bound to an ephemeral port whose
// STUN mapping is verified port-preserving (see bind()). Sessions
// are kicked one-at-a-time (see lib.rs), so the single learned peer
// always belongs to the live session and return traffic agrees with
// the published endpoint exactly.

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

const MAX_DATAGRAM: usize = 2048;

/// Endpoint guesses around a reported srflx: the phone's NAT can map
/// each destination flow to a nearby public port, so the exact reported
/// port may miss. ±32 covers the measured allocation jitter without
/// tripping the provider's scan heuristics (thousands did).
const PRIME_RADIUS: u16 = 32;

/// Plaintext header (before sealing): magic, type, sender counter,
/// fragment id/index/count. Every datagram carries a fresh counter so
/// the receiver's replay window can reject duplicates and replays
/// even though the AEAD nonce is random per packet.
const HEADER_LEN: usize = 1 + 1 + 8 + 4 + 2 + 2;
const CHUNK_MAX: usize = 1200;
const FRAG_EXPIRY: Duration = Duration::from_secs(5);
const MAX_ASSEMBLED: usize = 64 * 1024;

/// Key for the UDP sealing, derived from the shared session token.
///
/// Deliberately one unsalted SHA-256: the token itself is 256 bits from
/// /dev/urandom (see the engine's token generation), so the derived key has
/// full entropy, and the phone app implements this exact derivation — a KDF
/// swap is a coordinated app+engine change, not a drive-by.
pub(crate) fn derive_key(session_token: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(session_token.as_bytes());
    hasher.update(b"aixodia-udp-v1");
    hasher.finalize().into()
}

/// Sliding replay window over sender counters: accepts the newest
/// counter and any of the previous 64 not yet seen, rejects the rest.
#[derive(Clone, Default)]
struct ReplayWindow {
    max: u64,
    seen: u64,
    started: bool,
}

impl ReplayWindow {
    fn accept(&mut self, counter: u64) -> bool {
        if !self.started {
            self.started = true;
            self.max = counter;
            self.seen = 1;
            return true;
        }
        if counter > self.max {
            let delta = counter - self.max;
            if delta >= 64 {
                self.seen = 1;
            } else {
                self.seen = (self.seen << delta) | 1;
            }
            self.max = counter;
            return true;
        }
        let back = self.max - counter;
        if back >= 64 {
            return false;
        }
        let bit = 1u64 << back;
        if self.seen & bit != 0 {
            return false;
        }
        self.seen |= bit;
        true
    }
}

struct FragBuf {
    count: u16,
    chunks: BTreeMap<u16, Vec<u8>>,
    received_bytes: usize,
    expires: Instant,
}

/// Fragment reassembly for DATA payloads larger than one datagram.
#[derive(Default)]
struct Reassembler {
    partials: BTreeMap<u32, FragBuf>,
}

impl Reassembler {
    fn push(
        &mut self,
        id: u32,
        index: u16,
        count: u16,
        payload: Vec<u8>,
        now: Instant,
    ) -> Option<Vec<u8>> {
        // Bounded memory: at most 64 partials, 64 chunks and 64 KiB each,
        // whatever the (authenticated but least-trusted) peer claims. A
        // fragment count is a request for memory, not a fact.
        const MAX_PARTIALS: usize = 64;
        const MAX_CHUNKS: u16 = 64;
        if count == 0 || count > MAX_CHUNKS || index >= count {
            return None;
        }
        if !self.partials.contains_key(&id) && self.partials.len() >= MAX_PARTIALS {
            return None;
        }
        let entry = self.partials.entry(id).or_insert_with(|| FragBuf {
            count,
            chunks: BTreeMap::new(),
            received_bytes: 0,
            expires: now + FRAG_EXPIRY,
        });
        if entry.count != count {
            self.partials.remove(&id);
            return None;
        }
        // Expiry is set at creation and only refreshed by a *new* chunk, so
        // a slow trickle of duplicates cannot keep a partial alive forever.
        if !entry.chunks.contains_key(&index) {
            if entry.received_bytes + payload.len() > MAX_ASSEMBLED {
                self.partials.remove(&id);
                return None;
            }
            entry.expires = now + FRAG_EXPIRY;
            entry.received_bytes += payload.len();
            entry.chunks.insert(index, payload);
        }
        if entry.chunks.len() < count as usize {
            return None;
        }
        let done = self.partials.remove(&id)?;
        let mut out = Vec::with_capacity(done.received_bytes);
        for idx in 0..done.count {
            out.extend_from_slice(&done.chunks[&idx]);
        }
        Some(out)
    }

    fn expire(&mut self, now: Instant) {
        self.partials.retain(|_, buf| buf.expires > now);
    }
}

#[derive(Clone)]
pub struct DirectUdp {
    socket: Arc<UdpSocket>,
    cipher: ChaCha20Poly1305,
    peer: Arc<Mutex<Option<SocketAddr>>>,
    last_rx: Arc<Mutex<Option<Instant>>>,
    send_counter: Arc<AtomicU64>,
    frag_seq: Arc<AtomicU32>,
    recv_window: Arc<Mutex<Option<ReplayWindow>>>,
    reassembler: Arc<Mutex<Reassembler>>,
    /// Bumped by clear_peer() on each new session; prime tasks capture
    /// it and exit when the session that reported their endpoint ends.
    prime_gen: Arc<AtomicU64>,
    priming: Arc<Mutex<Option<(SocketAddr, u64)>>>,
}

impl DirectUdp {
    /// Bind an ephemeral port and discover our public endpoint via STUN
    /// (from this very socket, so the published address is the mapping
    /// a peer actually reaches). Retries until the STUN-observed port
    /// equals the local port: on this shared provider pool a fixed
    /// port often collides with another tenant and the NAT substitutes
    /// a different public port per destination flow, and endpoint
    /// priming keyed to the published port then misses. Falls back to
    /// the egress address when STUN is unreachable (or to the first
    /// non-preserved mapping after several tries) -- direct then only
    /// works locally, and the WebSocket fallback covers the rest.
    pub(crate) async fn bind(key: [u8; 32]) -> Option<(Self, SocketAddr)> {
        let mut chosen: Option<(UdpSocket, SocketAddr)> = None;
        let mut fallback: Option<(UdpSocket, SocketAddr)> = None;
        for _ in 0..8 {
            let Ok(socket) = UdpSocket::bind(("0.0.0.0", 0)).await else {
                continue;
            };
            let Ok(local_port) = socket.local_addr().map(|addr| addr.port()) else {
                continue;
            };
            let Some(public) = discover_public(&socket)
                .await
                .or_else(|| egress_public_fallback(local_port))
            else {
                continue;
            };
            if public.port() == local_port {
                chosen = Some((socket, public));
                break;
            }
            if fallback.is_none() {
                fallback = Some((socket, public));
            }
        }
        let (socket, public) = match chosen.or(fallback) {
            Some(pair) => pair,
            None => {
                tracing::warn!("room udp: no public endpoint discoverable, direct disabled");
                return None;
            }
        };
        let mut seed = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut seed);
        let direct = Self {
            socket: Arc::new(socket),
            cipher: ChaCha20Poly1305::new(Key::from_slice(&key)),
            peer: Arc::new(Mutex::new(None)),
            last_rx: Arc::new(Mutex::new(None)),
            send_counter: Arc::new(AtomicU64::new(u64::from_be_bytes(seed))),
            frag_seq: Arc::new(AtomicU32::new(1)),
            recv_window: Arc::new(Mutex::new(None)),
            reassembler: Arc::new(Mutex::new(Reassembler::default())),
            prime_gen: Arc::new(AtomicU64::new(0)),
            priming: Arc::new(Mutex::new(None)),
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
        if let Ok(mut window) = self.recv_window.lock() {
            *window = None;
        }
        if let Ok(mut reassembler) = self.reassembler.lock() {
            *reassembler = Reassembler::default();
        }
        if let Ok(mut priming) = self.priming.lock() {
            *priming = None;
        }
        self.prime_gen.fetch_add(1, Ordering::Relaxed);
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
        if packet.len() > MAX_ASSEMBLED {
            tracing::warn!(
                len = packet.len(),
                max = MAX_ASSEMBLED,
                "room udp: packet exceeds MAX_ASSEMBLED"
            );
            return false;
        }
        let Some(peer) = self.peer.lock().ok().and_then(|peer| *peer) else {
            return false;
        };
        // Fragment at MTU-friendly chunk sizes; the receiver reassembles
        // by fragment id before the room packet is decoded.
        if packet.len() <= CHUNK_MAX {
            return self.seal_send(peer, T_DATA, packet, 0, 0, 1).await;
        }
        let frag_id = self.frag_seq.fetch_add(1, Ordering::Relaxed);
        let count = packet.len().div_ceil(CHUNK_MAX) as u16;
        for (index, chunk) in packet.chunks(CHUNK_MAX).enumerate() {
            if !self
                .seal_send(peer, T_DATA, chunk, frag_id, index as u16, count)
                .await
            {
                return false;
            }
        }
        true
    }

    async fn seal_send(
        &self,
        peer: SocketAddr,
        kind: u8,
        payload: &[u8],
        frag_id: u32,
        frag_index: u16,
        frag_count: u16,
    ) -> bool {
        let mut nonce = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce);
        let counter = self.send_counter.fetch_add(1, Ordering::Relaxed);
        let mut plain = Vec::with_capacity(HEADER_LEN + payload.len());
        plain.push(MAGIC);
        plain.push(kind);
        plain.extend_from_slice(&counter.to_be_bytes());
        plain.extend_from_slice(&frag_id.to_be_bytes());
        plain.extend_from_slice(&frag_index.to_be_bytes());
        plain.extend_from_slice(&frag_count.to_be_bytes());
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
        match self.socket.send_to(&datagram, peer).await {
            Ok(_) => true,
            Err(err) => {
                tracing::error!(%err, %peer, "room udp: send_to failed");
                false
            }
        }
    }

    fn open(&self, datagram: &[u8]) -> Option<(u8, u64, u32, u16, u16, Vec<u8>)> {
        if datagram.len() <= 12 + 16 {
            return None;
        }
        let (nonce, sealed) = datagram.split_at(12);
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(nonce), Payload::from(sealed))
            .ok()?;
        if plain.len() < HEADER_LEN || plain[0] != MAGIC {
            return None;
        }
        let counter = u64::from_be_bytes(plain[2..10].try_into().ok()?);
        let frag_id = u32::from_be_bytes(plain[10..14].try_into().ok()?);
        let frag_index = u16::from_be_bytes(plain[14..16].try_into().ok()?);
        let frag_count = u16::from_be_bytes(plain[16..18].try_into().ok()?);
        Some((
            plain[1],
            counter,
            frag_id,
            frag_index,
            frag_count,
            plain[HEADER_LEN..].to_vec(),
        ))
    }

    /// Replay check for one authenticated datagram.
    ///
    /// The window is intentionally NOT reset when the source address changes:
    /// resetting let a captured datagram replayed from a new IP count as
    /// fresh, and `learn()` then repointed the peer at the replayer. Roaming
    /// still works because counters keep advancing.
    fn accept_fresh(&self, counter: u64) -> bool {
        let Ok(mut slot) = self.recv_window.lock() else {
            return false;
        };
        slot.get_or_insert_with(ReplayWindow::default)
            .accept(counter)
    }

    fn reassemble(
        &self,
        frag_id: u32,
        frag_index: u16,
        frag_count: u16,
        payload: Vec<u8>,
    ) -> Option<Vec<u8>> {
        if frag_count == 1 {
            return Some(payload);
        }
        let mut reassembler = self.reassembler.lock().ok()?;
        reassembler.expire(Instant::now());
        reassembler.push(frag_id, frag_index, frag_count, payload, Instant::now())
    }

    /// Receive loop: authenticates every datagram before trusting its
    /// source address, learns/refreshes the peer endpoint from valid
    /// HELLO/PING/DATA, answers probes, and routes DATA room packets
    /// into their channel links. Routes come from the live-session
    /// slot (set/cleared by serve()); with no live session, DATA is
    /// dropped but HELLO/PING still get answers.
    pub(crate) fn spawn_recv(
        self,
        routes: Routes,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_DATAGRAM];
            loop {
                let received = tokio::select! {
                    _ = shutdown.cancelled() => break,
                    result = self.socket.recv_from(&mut buf) => result,
                };
                let (n, src) = match received {
                    Ok(pair) => pair,
                    Err(err) => {
                        // A persistently failing socket must not spin the loop.
                        tracing::debug!(%err, "room udp: recv error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Some((kind, counter, frag_id, frag_index, frag_count, payload)) =
                    self.open(&buf[..n])
                else {
                    tracing::debug!(%src, len = n, "room udp: undecryptable datagram dropped");
                    continue;
                };
                if !self.accept_fresh(counter) {
                    tracing::debug!(%src, counter, "room udp: replay dropped");
                    continue;
                }
                tracing::debug!(%src, kind, len = n, "room udp: datagram received");
                // Any authenticated datagram teaches us the peer's real
                // address (including HELLO_ACK replies to our spray).
                self.learn(src);
                match kind {
                    T_HELLO => {
                        self.seal_send(src, T_HELLO_ACK, &payload, 0, 0, 1).await;
                    }
                    T_PING => {
                        self.seal_send(src, T_PONG, &payload, 0, 0, 1).await;
                    }
                    T_DATA => {
                        if let Some(whole) =
                            self.reassemble(frag_id, frag_index, frag_count, payload)
                        {
                            match Packet::decode(whole.into()) {
                                Ok((channel, seq, packet)) => {
                                    let sender = routes.lock().ok().and_then(|slot| {
                                        slot.as_ref()
                                            .map(|active| active.channels[channel as usize].clone())
                                    });
                                    if let Some(sender) = sender {
                                        if let Err(err) =
                                            sender.try_send(Event::Packet(seq, packet))
                                        {
                                            tracing::warn!(%err, ?channel, seq, "room udp: dropping packet because channel is full or closed");
                                        }
                                    }
                                }
                                Err(err) => {
                                    tracing::debug!(%err, "room udp: bad data packet");
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
    }

    /// Keep this socket's NAT mapping alive: a short fire-and-forget
    /// STUN binding request every 5s. Measured: after ~180s idle the
    /// preserved public port mapping expires and the next flow is
    /// allocated a different external port, so priming from the stale
    /// published port never reaches the phone (its filtering is keyed
    /// to that exact endpoint). The STUN response is ignored by the
    /// recv loop (undecryptable debug line); only the outbound packet
    /// matters -- it refreshes the endpoint-independent mapping.
    pub(crate) fn spawn_keepalive(
        self,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tick.tick() => {}
                }
                let mut txn = [0u8; 12];
                rand::thread_rng().fill_bytes(&mut txn);
                let mut request = Vec::with_capacity(20);
                request.extend_from_slice(&0x0001u16.to_be_bytes());
                request.extend_from_slice(&0u16.to_be_bytes());
                request.extend_from_slice(&0x2112A442u32.to_be_bytes());
                request.extend_from_slice(&txn);
                let _ = self
                    .socket
                    .send_to(&request, ("stun.l.google.com", 19302))
                    .await;
            }
        })
    }

    /// Probe the phone's advertised endpoint and a small neighbourhood
    /// of it with HELLOs, the way a mesh VPN punches through a NAT that
    /// hands out a different public port per destination: the srflx the
    /// phone reports is only correct for the flow it measured, so the
    /// flow to this engine can sit a few ports away. Bounded to
    /// PRIME_RADIUS ports (nearest first) — spraying thousands is
    /// measured to make the provider blackhole the socket. The first
    /// authenticated reply teaches us the real address (learn()) and
    /// every later UdpPeer report restarts this with a fresh endpoint.
    pub(crate) fn prime(&self, peer: SocketAddr) {
        let direct = self.clone();
        let gen = self.prime_gen.load(Ordering::Relaxed);
        // One spray loop per (session, peer): repeated UdpPeer reports used
        // to stack up immortal loops, each spraying every 250ms.
        {
            let Ok(mut slot) = self.priming.lock() else {
                return;
            };
            if *slot == Some((peer, gen)) {
                return;
            }
            *slot = Some((peer, gen));
        }
        tokio::spawn(async move {
            let mut sent = 0u32;
            loop {
                if direct.is_proved() || direct.prime_gen.load(Ordering::Relaxed) != gen {
                    let _ = direct.priming.lock().map(|mut slot| {
                        if *slot == Some((peer, gen)) {
                            *slot = None;
                        }
                    });
                    break;
                }
                for target in neighbourhood(peer, PRIME_RADIUS) {
                    if !direct.seal_send(target, T_HELLO, b"probe", 0, 0, 1).await {
                        let _ = direct.priming.lock().map(|mut slot| {
                            if *slot == Some((peer, gen)) {
                                *slot = None;
                            }
                        });
                        return;
                    }
                }
                sent += 1;
                let delay = if sent < 30 {
                    Duration::from_millis(250)
                } else {
                    Duration::from_secs(2)
                };
                tokio::time::sleep(delay).await;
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

/// The reported endpoint and its nearest port neighbours, nearest first.
fn neighbourhood(peer: SocketAddr, radius: u16) -> impl Iterator<Item = SocketAddr> {
    let base = peer.port() as i32;
    std::iter::once(0)
        .chain((1..=radius as i32).flat_map(|d| [d, -d]))
        .filter_map(move |d| {
            let port = base + d;
            u16::try_from(port)
                .ok()
                .filter(|&p| p != 0)
                .map(|p| SocketAddr::new(peer.ip(), p))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_window_rejects_a_replayed_counter_zero() {
        let mut window = ReplayWindow::default();
        assert!(window.accept(0), "the first counter, even zero, is fresh");
        assert!(!window.accept(0), "the same counter again is a replay");
        assert!(window.accept(1));
    }

    #[test]
    fn the_reassembler_bounds_its_memory() {
        let mut reassembler = Reassembler::default();
        let now = Instant::now();
        // An absurd fragment count is refused outright.
        assert!(reassembler.push(1, 0, 1000, vec![0u8; 8], now).is_none());
        assert!(reassembler.partials.is_empty());
        // More partials than the cap: the 65th new id is refused.
        for id in 0..64u32 {
            assert!(reassembler.push(id, 0, 2, vec![0u8; 4], now).is_none());
        }
        assert_eq!(reassembler.partials.len(), 64);
        assert!(reassembler.push(999, 0, 2, vec![0u8; 4], now).is_none());
        assert_eq!(reassembler.partials.len(), 64, "no 65th partial is kept");
    }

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
            send_counter: Arc::new(AtomicU64::new(0)),
            frag_seq: Arc::new(AtomicU32::new(1)),
            recv_window: Arc::new(Mutex::new(None)),
            reassembler: Arc::new(Mutex::new(Reassembler::default())),
            prime_gen: Arc::new(AtomicU64::new(0)),
            priming: Arc::new(Mutex::new(None)),
        };
        // Build a datagram the way seal_send does, then open it back.
        let payload = b"hello-room";
        let nonce = [7u8; 12];
        let mut plain = vec![MAGIC, T_DATA];
        plain.extend_from_slice(&42u64.to_be_bytes());
        plain.extend_from_slice(&0u32.to_be_bytes());
        plain.extend_from_slice(&0u16.to_be_bytes());
        plain.extend_from_slice(&1u16.to_be_bytes());
        plain.extend_from_slice(payload);
        let sealed = direct
            .cipher
            .encrypt(&Nonce::from_slice(&nonce), Payload::from(plain.as_slice()))
            .unwrap();
        let mut datagram = nonce.to_vec();
        datagram.extend_from_slice(&sealed);
        let (kind, counter, frag_id, frag_index, frag_count, opened) =
            direct.open(&datagram).expect("opens");
        assert_eq!(kind, T_DATA);
        assert_eq!(counter, 42);
        assert_eq!((frag_id, frag_index, frag_count), (0, 0, 1));
        assert_eq!(opened, payload);
        let mut tampered = datagram.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        assert!(direct.open(&tampered).is_none());
    }

    #[test]
    fn replay_window_accepts_fresh_and_rejects_replays() {
        let mut window = ReplayWindow::default();
        assert!(window.accept(100));
        assert!(!window.accept(100), "exact replay");
        assert!(window.accept(102));
        assert!(window.accept(101), "out of order inside the window");
        assert!(!window.accept(101), "second delivery inside the window");
        assert!(!window.accept(30), "far behind the window");
        assert!(window.accept(200));
        assert!(!window.accept(136), "64 behind the newest max falls off");
        assert!(
            window.accept(150),
            "unseen counter inside the window still accepts"
        );
        assert!(!window.accept(150), "second delivery inside the window");
    }

    #[test]
    fn reassembler_completes_out_of_order_and_dedupes() {
        let mut reassembler = Reassembler::default();
        let now = Instant::now();
        assert!(reassembler.push(9, 1, 3, b"BB".to_vec(), now).is_none());
        assert!(
            reassembler.push(9, 1, 3, b"BB".to_vec(), now).is_none(),
            "duplicate chunk does not advance completion"
        );
        assert!(reassembler.push(9, 0, 3, b"AA".to_vec(), now).is_none());
        let whole = reassembler
            .push(9, 2, 3, b"CC".to_vec(), now)
            .expect("completes");
        assert_eq!(whole, b"AABBCC");
        assert!(
            reassembler.push(10, 0, 0, b"X".to_vec(), now).is_none(),
            "zero count is invalid"
        );
    }

    #[test]
    fn replay_window_gap_at_least_64_resets_without_false_reject() {
        let mut window = ReplayWindow::default();
        assert!(window.accept(0));
        assert!(window.accept(1));
        assert!(window.accept(65));
        assert!(!window.accept(65));
        assert!(!window.accept(1));
        assert!(window.accept(2));
        assert!(window.accept(130));
        assert!(window.accept(67));
    }

    #[tokio::test]
    async fn send_packet_rejects_oversized_payload() {
        let (udp, _) = DirectUdp::bind([7u8; 32]).await.expect("bind");
        let peer: SocketAddr = "127.0.0.1:9".parse().expect("addr");
        *udp.peer.lock().expect("peer") = Some(peer);
        let payload = vec![0u8; MAX_ASSEMBLED + 1];
        assert!(!udp.send_packet(&payload).await);
    }

    #[tokio::test]
    async fn clear_peer_clears_window_reassembler_and_priming() {
        let (udp, _) = DirectUdp::bind([9u8; 32]).await.expect("bind");
        let peer: SocketAddr = "127.0.0.1:9".parse().expect("addr");
        *udp.peer.lock().expect("peer") = Some(peer);
        *udp.last_rx.lock().expect("last_rx") = Some(Instant::now());
        *udp.recv_window.lock().expect("window") = Some(ReplayWindow::default());
        let _ =
            udp.reassembler
                .lock()
                .expect("reasm")
                .push(42, 0, 2, b"part".to_vec(), Instant::now());
        *udp.priming.lock().expect("priming") = Some((peer, 1));
        udp.clear_peer();
        assert!(udp.peer.lock().expect("peer").is_none());
        assert!(udp.last_rx.lock().expect("last_rx").is_none());
        assert!(udp.recv_window.lock().expect("window").is_none());
        assert!(udp.reassembler.lock().expect("reasm").partials.is_empty());
        assert!(udp.priming.lock().expect("priming").is_none());
    }
}
