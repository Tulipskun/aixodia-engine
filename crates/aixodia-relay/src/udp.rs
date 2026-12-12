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
use tokio::sync::mpsc;

use crate::link::Event;
use crate::wire::Packet;

/// One socket per engine process, bound to an ephemeral port whose
/// STUN mapping is verified port-preserving (see bind()). Sessions
/// are kicked one-at-a-time (see lib.rs), so the single learned peer
/// always belongs to the live session and return traffic agrees with
/// the published endpoint exactly.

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

/// Plaintext header (before sealing): magic, type, sender counter,
/// fragment id/index/count. Every datagram carries a fresh counter so
/// the receiver's replay window can reject duplicates and replays
/// even though the AEAD nonce is random per packet.
const HEADER_LEN: usize = 1 + 1 + 8 + 4 + 2 + 2;
const CHUNK_MAX: usize = 1200;
const FRAG_EXPIRY: Duration = Duration::from_secs(5);

/// Spray budget per candidate episode: at most this many HELLOs and
/// this long, then silence until a new candidate appears. The sweep
/// covers the whole port range from the base outward, so the budget
/// is what keeps a missing phone from being sprayed forever.
const PROBE_BUDGET: u32 = 60_000;
const PROBE_EPISODE: Duration = Duration::from_secs(30);

/// Key for the UDP sealing, derived from the shared session token.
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
}

impl ReplayWindow {
    fn accept(&mut self, counter: u64) -> bool {
        if self.max == 0 {
            self.max = counter;
            self.seen = 1;
            return true;
        }
        if counter > self.max {
            let shift = (counter - self.max).min(63) as u32;
            self.seen = (self.seen << shift) | 1;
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
        if count == 0 || index >= count {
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
        entry.expires = now + FRAG_EXPIRY;
        if !entry.chunks.contains_key(&index) {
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
    /// Phone's srflx base address from ICE trickle, sprayed with HELLOs
    /// until a packet from the phone lands: this NAT filters inbound by
    /// exact endpoint, so the engine must send first to open the door.
    /// Timestamped so the spray stops when the phone goes away.
    probe_base: Arc<Mutex<Option<(SocketAddr, Instant)>>>,
    send_counter: Arc<AtomicU64>,
    frag_seq: Arc<AtomicU32>,
    recv_window: Arc<Mutex<Option<(SocketAddr, ReplayWindow)>>>,
    reassembler: Arc<Mutex<Reassembler>>,
    /// Spray budget for the current session; reset by clear_peer() on
    /// each new session and never by candidate changes, so the sweep
    /// has a hard per-session cap (see spawn_probe).
    probe_sent: Arc<AtomicU32>,
    probe_window_start: Arc<Mutex<Instant>>,
    /// True once the phone reported its exact endpoint this session:
    /// priming owns the path then, and the spray stays silent (a
    /// full-range spray from this socket gets the socket blackholed
    /// by the provider -- measured: priming stopped arriving after
    /// spray-like traffic from the same socket).
    peer_exact: Arc<std::sync::atomic::AtomicBool>,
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
            probe_base: Arc::new(Mutex::new(None)),
            send_counter: Arc::new(AtomicU64::new(u64::from_be_bytes(seed))),
            frag_seq: Arc::new(AtomicU32::new(1)),
            recv_window: Arc::new(Mutex::new(None)),
            reassembler: Arc::new(Mutex::new(Reassembler::default())),
            probe_sent: Arc::new(AtomicU32::new(0)),
            probe_window_start: Arc::new(Mutex::new(Instant::now())),
            peer_exact: Arc::new(std::sync::atomic::AtomicBool::new(false)),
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
        self.probe_sent.store(0, Ordering::Relaxed);
        self.peer_exact.store(false, Ordering::Relaxed);
        if let Ok(mut start) = self.probe_window_start.lock() {
            *start = Instant::now();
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
        self.socket.send_to(&datagram, peer).await.is_ok()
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

    /// Replay check for one authenticated datagram from `src`.
    /// A new source address starts a fresh window (roaming/reconnect);
    /// a returning address must present counters the window accepts.
    fn accept_fresh(&self, src: SocketAddr, counter: u64) -> bool {
        let Ok(mut slot) = self.recv_window.lock() else {
            return false;
        };
        let reset = slot.as_ref().is_none_or(|(addr, _)| *addr != src);
        if reset {
            *slot = Some((src, ReplayWindow::default()));
        }
        let (_, window) = slot.as_mut().expect("just set");
        window.accept(counter)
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
                let Some((kind, counter, frag_id, frag_index, frag_count, payload)) =
                    self.open(&buf[..n])
                else {
                    tracing::debug!(%src, len = n, "room udp: undecryptable datagram dropped");
                    continue;
                };
                if !self.accept_fresh(src, counter) {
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
                                            .map(|(_, chans)| chans[channel as usize].clone())
                                    });
                                    if let Some(sender) = sender {
                                        let _ = sender.send(Event::Packet(seq, packet)).await;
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

    /// Remember the phone's exact direct-socket endpoint (reported by
    /// the phone from its own STUN query on its data socket) as the
    /// spray centre: with the exact mapped port known, priming below
    /// usually lands on the first try and the spray is only a fallback.
    pub(crate) fn note_peer_endpoint(&self, addr: SocketAddr) {
        self.peer_exact.store(true, Ordering::Relaxed);
        if let Ok(mut base) = self.probe_base.lock() {
            *base = Some((addr, Instant::now()));
        }
        tracing::debug!(%addr, "room udp: phone peer endpoint noted");
    }

    /// Prime the phone's exact endpoint with a few HELLOs so both NATs
    /// learn the flow; the phone's authenticated reply then teaches us
    /// its live address (learn()) and sets the proved window. Stops as
    /// soon as the path proves or a send fails.
    pub(crate) fn prime(&self, peer: SocketAddr) {
        let direct = self.clone();
        tokio::spawn(async move {
            for _ in 0..150 {
                if direct.is_proved() {
                    break;
                }
                if !direct.seal_send(peer, T_HELLO, b"probe", 0, 0, 1).await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }

    /// Spray HELLOs across the phone's predicted port range until a
    /// packet from the phone lands (which sets the learned peer and
    /// stops the spray). The sweep covers the whole port range from
    /// the latest candidate base outward (±32768 reaches every port):
    /// observed bases jump by thousands of ports between dials on this
    /// CGNAT, so any narrower window misses the direct socket's live
    /// mapping entirely. Sweeps stop when no candidate has been noted
    /// for two minutes (phone gone), once learned/proved, or when the
    /// per-session budget (PROBE_BUDGET within PROBE_EPISODE of session
    /// start, reset only by clear_peer()) is exhausted -- candidate
    /// changes never extend the budget.
    pub(crate) fn spawn_probe(self, shutdown: tokio_util::sync::CancellationToken) {
        tokio::spawn(async move {
            const RANGE: i32 = 32768;
            let mut offsets: Vec<i32> = vec![0];
            for radius in 1..=RANGE {
                offsets.push(radius);
                offsets.push(-radius);
            }
            // index is deliberately never reset: bases change every
            // dial (~20s), and restarting the sweep from offset 0 each
            // time meant far offsets were never reached. Continuing
            // the index across bases still walks the whole range, just
            // recentred on the newest base. The budget, by contrast,
            // is NOT reset by base changes (hard per-session cap,
            // reset only by clear_peer() at a new session).
            let mut index = 0usize;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
                if self.is_proved() || self.peer_exact.load(Ordering::Relaxed) {
                    continue;
                }
                let session_start = self
                    .probe_window_start
                    .lock()
                    .ok()
                    .map(|start| *start)
                    .unwrap_or_else(Instant::now);
                if session_start.elapsed() < Duration::from_secs(10) {
                    continue;
                }
                let noted = self.probe_base.lock().ok().and_then(|base| *base);
                let Some((base, noted_at)) = noted else {
                    continue;
                };
                if noted_at.elapsed() > Duration::from_secs(120) {
                    continue;
                }
                let window_start = self
                    .probe_window_start
                    .lock()
                    .ok()
                    .map(|start| *start)
                    .unwrap_or_else(Instant::now);
                if window_start.elapsed() > PROBE_EPISODE
                    || self.probe_sent.load(Ordering::Relaxed) >= PROBE_BUDGET
                {
                    continue;
                }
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
                    if self.seal_send(target, T_HELLO, b"probe", 0, 0, 1).await {
                        self.probe_sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if index % offsets.len() < 64 {
                    tracing::debug!(
                        %base,
                        sent = self.probe_sent.load(Ordering::Relaxed),
                        "room udp: probe sweep wrapped"
                    );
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

/// LAN fallback when STUN is unreachable: the egress address toward
/// the internet on a throwaway socket. Never an unspecified address —
/// publishing 0.0.0.0 would send the phone nowhere.
fn egress_public_fallback(local_port: u16) -> Option<SocketAddr> {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("8.8.8.8:80").ok()?;
    let local = probe.local_addr().ok()?;
    if local.ip().is_unspecified() {
        return None;
    }
    Some(SocketAddr::new(local.ip(), local_port))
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
            send_counter: Arc::new(AtomicU64::new(0)),
            frag_seq: Arc::new(AtomicU32::new(1)),
            recv_window: Arc::new(Mutex::new(None)),
            reassembler: Arc::new(Mutex::new(Reassembler::default())),
            probe_sent: Arc::new(AtomicU32::new(0)),
            probe_window_start: Arc::new(Mutex::new(Instant::now())),
            peer_exact: Arc::new(std::sync::atomic::AtomicBool::new(false)),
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
}
