use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use bytes::BytesMut;
use tokio::sync::mpsc;
use tokio::time::{timeout, Instant};
use tokio_util::sync::{CancellationToken, DropGuard};

use aixodia_p2p::peer::{self, ChannelEvent, RTCDataChannelState, RTCIceCandidateInit};

use crate::link::Event;
use crate::wire::{Channel, Control, MAX_PAYLOAD};
use crate::WebSocketOut;

pub(crate) type DataChannel = Arc<dyn peer::DataChannelHandle>;

/// What a dial reports through: the socket it answers on, the events it sends
/// the pool when it gives up, and the stamp the pool polls to learn that ICE
/// connected. Grouped because all three are outputs, and a signature of eight
/// arguments stopped saying which was which.
struct Report<'a> {
    ws: WebSocketOut,
    events: &'a mpsc::Sender<Event>,
    ice_connected_at: Arc<std::sync::Mutex<Option<Instant>>>,
}

/// How long a never-proved attempt may dial. The sprayed set is fixed
/// per attempt and a correct pair validates about a second after it
/// registers, so a dial still checking after this has missed its window
/// — redial sooner (a fresh STUN binding rolls a fresh delta) instead
/// of sitting out a full minute per attempt.
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_EVERY: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);

/// How long a 'Disconnected' state is tolerated before the attempt is
/// torn down; the pair often recovers on its own within this window.
const DISCONNECT_GRACE: Duration = Duration::from_secs(5);
const SEND_TIMEOUT: Duration = Duration::from_millis(250);

/// Ports either side of a received srflx candidate to also try. A
/// symmetric NAT hands the peer a different external port per
/// destination, so the candidate learned via a public STUN server is
/// not the port this engine can actually reach — but allocations are
/// usually near-sequential, and checking the neighbourhood lands on
/// the live mapping often enough to matter.
///
/// The window is capped by the agent, not by taste: rtc-ice holds at
/// most 256 remote candidates and silently drops the rest, so a wider
/// spray never existed — it only filled the table with guesses. Worse,
/// a full table also rejects the peer-reflexive candidate the agent
/// creates from the source address of an inbound binding request,
/// which is the one path that needs no guessing at all. Keep the
/// guesses at 240 so the originals and a few peer-reflexive slots
/// always fit.
const PREDICT_RANGE: i32 = 120;

/// Most guesses one attempt may hold queued at a time. Guesses are
/// best-effort: keeping the queue bounded stops a burst of sprayed
/// candidates from growing it without limit while the ICE agent drains.
const SPRAY_LIMIT: usize = 768;

/// Whether a candidate is itself a sprayed guess (`candidate:<base>p<port>`,
/// the foundation both sides stamp on synthesised candidates). Guesses are
/// still added to the agent — one of them may be the live mapping — but they
/// are never expanded again: spraying a guess multiplies the guess set
/// instead of searching it, and the peer's own guesses arriving as candidates
/// turned 240 guesses into 240 more apiece.
fn is_guess(candidate: &RTCIceCandidateInit) -> bool {
    let tokens: Vec<&str> = candidate.candidate.split_whitespace().collect();
    if tokens.len() < 6 {
        return false;
    }
    let Ok(port) = tokens[5].parse::<i32>() else {
        return false;
    };
    let foundation = tokens[0].trim_start_matches("candidate:");
    let Some((_, guessed)) = foundation.rsplit_once('p') else {
        return false;
    };
    guessed.parse::<i32>().ok() == Some(port)
}

/// Guessed neighbours of a received srflx candidate: same address and
/// related address, ports shifted by the offsets for this sub-attempt.
///
/// Parallel sub-attempts partition the delta range instead of repeating
/// the same window: sub 0 covers ±PREDICT_RANGE (the likeliest deltas),
/// sub 1 covers the next band above (+121..=+360), sub 2 the band below
/// (-121..=-360). Each sub stays within the agent's 256-candidate table,
/// but the group covers ±360 ports of delta per dial round.
/// Which band of port deltas a sprayed sub-attempt checks. Wire ids encode
/// group*8+sub (see the app's RoomClient): sub 0 is the group's exact-pair
/// dial and never sprays, sub 1 is the group's sprayed retry and must take
/// the likeliest band (the measured pair, ±PREDICT_RANGE), and later subs
/// widen outwards. Measured on sg-sgp03: an exact dial needs ~7.4s of ICE
/// retransmissions when it lands at all, while a sprayed dial proves in
/// ~1.4s — so the sprayed sub is what actually punches.
fn spray_band(sub: u32) -> u32 {
    match sub {
        2 => 1, // +121..=+360
        3 => 2, // -121..=-360
        _ => 0, // the near band around the measured pair
    }
}

fn predicted_candidates(candidate: &RTCIceCandidateInit, sub: u32) -> Vec<RTCIceCandidateInit> {
    let tokens: Vec<&str> = candidate.candidate.split_whitespace().collect();
    if tokens.len() < 8 || tokens[6] != "typ" || tokens[7] != "srflx" {
        return Vec::new();
    }
    let Ok(port) = tokens[5].parse::<i32>() else {
        return Vec::new();
    };
    let priority: u32 = tokens[3].parse().unwrap_or(1);
    // Near ports first within each band, priority tapering with distance,
    // so the likeliest mapping is checked early in the dial window.
    let mut deltas: Vec<i32> = Vec::new();
    match sub {
        1 => deltas.extend((PREDICT_RANGE + 1)..=(3 * PREDICT_RANGE)),
        2 => deltas.extend((-(3 * PREDICT_RANGE))..=-(PREDICT_RANGE + 1)),
        _ => {
            for radius in 1..=PREDICT_RANGE {
                deltas.push(radius);
                deltas.push(-radius);
            }
        }
    }
    if sub == 2 {
        deltas.reverse();
    }
    let mut out = Vec::new();
    for delta in deltas {
        let guessed = port + delta;
        if !(1..=65535).contains(&guessed) {
            continue;
        }
        let mut parts: Vec<String> = tokens.iter().map(|token| token.to_string()).collect();
        parts[0] = format!("{}p{}", tokens[0], guessed);
        parts[3] = priority
            .saturating_sub(delta.unsigned_abs() * 100_000)
            .max(1)
            .to_string();
        parts[5] = guessed.to_string();
        let mut guess = candidate.clone();
        guess.candidate = parts.join(" ");
        out.push(guess);
    }
    out
}

pub(crate) struct Attempt {
    pub id: u32,
    pub candidates: mpsc::Sender<RTCIceCandidateInit>,
    pub channel: Option<DataChannel>,
    /// When ICE first connected (set by the run task). The dial deadline
    /// counts from here when present: DTLS/SCTP/probe still have to
    /// complete after ICE, and killing a connected attempt at a flat
    /// 15s from dial start aborted handshakes that were seconds away.
    pub ice_connected_at: Arc<std::sync::Mutex<Option<Instant>>>,
    pub proved: bool,
    /// Whether this attempt has ever proved. A proved attempt that stalls
    /// is suspended (traffic goes back to the WebSocket) but kept alive
    /// to reprove on its own, exactly like a mesh VPN's persistent path —
    /// only a never-proved attempt is dialed out after DIAL_TIMEOUT.
    pub ever_proved: bool,
    pub echoed: bool,
    started: Instant,
    last_probe: Instant,
    nonce: u64,
    awaiting_echo: bool,
    _close: DropGuard,
}

impl Attempt {
    /// Stop sending over the direct path without giving up on it: the
    /// WebSocket carries traffic while probes keep trying to reprove.
    pub fn suspend(&mut self) {
        self.proved = false;
    }

    pub async fn heartbeat(&mut self) -> bool {
        if !self.ever_proved {
            let deadline_start = self
                .ice_connected_at
                .lock()
                .ok()
                .and_then(|slot| *slot)
                .unwrap_or(self.started);
            if deadline_start.elapsed() >= DIAL_TIMEOUT {
                return false;
            }
        }
        let Some(channel) = &self.channel else {
            return true;
        };
        if self.awaiting_echo {
            if self.last_probe.elapsed() < PROBE_TIMEOUT {
                return true;
            }
            // The echo is overdue. If this attempt once proved, suspend
            // direct sending and keep probing on the next cycles rather
            // than tearing the peer down — the ICE agent recovers the
            // pair on its own once the path does, and throwing the
            // punched mapping away is what made recovery start from
            // zero every hiccup.
            self.proved = false;
            self.awaiting_echo = false;
            if !self.ever_proved {
                return false;
            }
        }
        if self.nonce != 0 && self.last_probe.elapsed() < PROBE_EVERY {
            return true;
        }
        self.nonce += 1;
        self.last_probe = Instant::now();
        self.awaiting_echo = true;
        let sent = send_text(channel, &format!("probe:{}", self.nonce)).await;
        if !sent {
            self.awaiting_echo = false;
            self.proved = false;
        }
        sent || self.ever_proved
    }

    pub async fn probe_message(&mut self, message: &[u8]) -> bool {
        let Some(channel) = &self.channel else {
            return false;
        };
        let Ok(text) = std::str::from_utf8(message) else {
            return false;
        };
        if let Some(nonce) = text
            .strip_prefix("probe:")
            .and_then(|value| value.parse::<u64>().ok())
        {
            self.echoed = send_text(channel, &format!("echo:{nonce}")).await;
            if !self.echoed {
                // Congested or stalled direct path: suspend sending on
                // it, but a once-proved attempt stays alive to reprove.
                self.proved = false;
                return self.ever_proved;
            }
            return true;
        }
        if text
            .strip_prefix("echo:")
            .and_then(|value| value.parse::<u64>().ok())
            == Some(self.nonce)
            && self.awaiting_echo
        {
            self.awaiting_echo = false;
            self.proved = true;
            self.ever_proved = true;
        }
        true
    }

    pub async fn send_binary(&self, bytes: &[u8]) -> bool {
        let Some(channel) = &self.channel else {
            return false;
        };
        matches!(
            timeout(SEND_TIMEOUT, channel.try_send(BytesMut::from(bytes))).await,
            Ok(Ok(()))
        )
    }
}

async fn send_text(channel: &DataChannel, text: &str) -> bool {
    matches!(
        timeout(SEND_TIMEOUT, channel.try_send_text(text)).await,
        Ok(Ok(()))
    )
}

/// `key` identifies this attempt inside the pool and is unique even though
/// `attempt` — the number the phone counts for its own label — is not: the
/// phone numbers its attempts per channel, so two slots can both be attempt
/// 8. Everything spoken to the phone uses `attempt`; everything the pool
/// routes uses `key`.
pub(crate) fn start(
    ch: Channel,
    key: u32,
    attempt: u32,
    sdp: String,
    ws: WebSocketOut,
    events: mpsc::Sender<Event>,
) -> Attempt {
    // Deep enough to hold the phone's whole near-band spray (240 guesses)
    // plus its originals without the link having to drop candidates while
    // the ICE agent works through them.
    let (candidates, remote) = mpsc::channel(512);
    let cancel = CancellationToken::new();
    let close = cancel.clone().drop_guard();
    let ice_connected_at = Arc::new(std::sync::Mutex::new(None));
    let ice_connected_run = ice_connected_at.clone();
    tokio::spawn(async move {
        let result = run(
            Report {
                ws,
                events: &events,
                ice_connected_at: ice_connected_run,
            },
            ch,
            attempt,
            sdp,
            remote,
            &cancel,
        )
        .await;
        if !cancel.is_cancelled() {
            if let Err(err) = result {
                tracing::debug!(%err, channel = ch.label(), "room data channel unavailable");
            }
        }
    });
    Attempt {
        id: key,
        candidates,
        channel: None,
        ice_connected_at,
        proved: false,
        ever_proved: false,
        echoed: false,
        started: Instant::now(),
        last_probe: Instant::now(),
        nonce: 0,
        awaiting_echo: false,
        _close: close,
    }
}

/// The streams a connected peer exposes, grouped so that the exchange loop
/// takes one argument instead of six.
struct Streams {
    remote: mpsc::Receiver<RTCIceCandidateInit>,
    local: mpsc::UnboundedReceiver<RTCIceCandidateInit>,
    channels: mpsc::UnboundedReceiver<DataChannel>,
    disconnected: tokio::sync::watch::Receiver<bool>,
    states: tokio::sync::watch::Receiver<peer::RTCPeerConnectionState>,
}

/// How long ICE has been proven, in milliseconds, for the debug lines.
fn since_ice_ms(report: &Report<'_>) -> u128 {
    report
        .ice_connected_at
        .lock()
        .ok()
        .and_then(|slot| *slot)
        .map(|at| at.elapsed().as_millis())
        .unwrap_or(0)
}

async fn run(
    report: Report<'_>,
    ch: Channel,
    attempt: u32,
    sdp: String,
    remote: mpsc::Receiver<RTCIceCandidateInit>,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut peer = match negotiate(&report, ch, attempt, &sdp, cancel).await {
        Ok(Some(peer)) => peer,
        Ok(None) => return Ok(()),
        Err(err) => {
            let _ = report.events.send(Event::Closed(attempt)).await;
            return Err(err);
        }
    };
    let disconnected = peer.disconnects();
    let states = peer.connection_state();
    let (local, channels) = peer.take_event_streams();
    let streams = Streams {
        remote,
        local,
        channels,
        disconnected,
        states,
    };
    let result = tokio::select! {
        _ = cancel.cancelled() => Ok(()),
        result = exchange(&report, ch, attempt, &mut peer, streams) => result,
    };
    // Notify the link before waiting for peer teardown. The WebSocket can
    // start replay immediately, even if the RTC driver is stuck.
    if !cancel.is_cancelled() {
        let _ = report.events.send(Event::Closed(attempt)).await;
    }
    if let Err(err) = &result {
        tracing::debug!(
            channel = ch.label(),
            attempt,
            since_ice_ms = since_ice_ms(&report),
            %err,
            "room attempt: ended before probe proof"
        );
    }
    let _ = timeout(Duration::from_secs(2), peer.close()).await;
    result
}

/// Answer the phone's offer and send our side back.
///
/// `Ok(None)` means this attempt was abandoned before it said anything: the
/// session was cancelled while the peer was being built.
async fn negotiate(
    report: &Report<'_>,
    ch: Channel,
    attempt: u32,
    sdp: &str,
    cancel: &CancellationToken,
) -> Result<Option<peer::Peer<impl peer::PeerConnection>>> {
    let answer = tokio::select! {
        _ = cancel.cancelled() => return Ok(None),
        result = peer::answer(peer::default_ice_servers()) => result,
    };
    let peer = answer?;
    let sdp = peer.accept_offer(sdp).await?;
    tracing::debug!(
        channel = ch.label(),
        attempt,
        "room attempt: offer accepted"
    );
    report
        .ws
        .control(Control::Answer { ch, attempt, sdp })
        .await?;
    Ok(Some(peer))
}

/// Signal, dial and pump until the path proves itself or gives up.
async fn exchange(
    report: &Report<'_>,
    ch: Channel,
    attempt: u32,
    peer: &mut peer::Peer<impl peer::PeerConnection>,
    streams: Streams,
) -> Result<()> {
    let Streams {
        mut remote,
        mut local,
        mut channels,
        mut disconnected,
        mut states,
    } = streams;
    let mut pump = tokio::task::JoinSet::new();
    // Spray guesses queue here and register in small batches between
    // other signaling work. Adding them all inline blocked this loop
    // — including forwarding our own srflx candidates to the peer —
    // behind hundreds of adds. The peer's first checks (and the NAT
    // mapping they create) were delayed by seconds, inflating the
    // port delta the spray then had to hit.
    let mut spray: VecDeque<RTCIceCandidateInit> = VecDeque::new();
    loop {
        tokio::select! {
            Some(candidate) = remote.recv() => {
                tracing::debug!(
                    channel = ch.label(),
                    attempt,
                    candidate = %candidate.candidate,
                    "room attempt: remote candidate"
                );
                // The first group's exact sub (id 8) is the plain
                // measured pair: spraying there only keeps the ICE agent
                // busy while DTLS builds. Everything else — the group's
                // sprayed sub and every later group — carries guesses,
                // and a guess is never expanded again.
                let predicted = if attempt > 8 && !is_guess(&candidate) {
                    predicted_candidates(&candidate, spray_band(attempt % 8))
                } else {
                    Vec::new()
                };
                if let Err(err) = peer.add_candidate(candidate).await {
                    tracing::debug!(%err, "room ICE candidate unavailable");
                }
                spray.extend(predicted);
                if spray.len() > SPRAY_LIMIT {
                    spray.truncate(SPRAY_LIMIT);
                }
            }
            Some(candidate) = local.recv() => {
                tracing::debug!(
                    channel = ch.label(),
                    attempt,
                    candidate = %candidate.candidate,
                    "room attempt: local candidate"
                );
                report.ws.control(Control::Ice { ch, attempt, candidate }).await?;
            }
            Some(dc) = channels.recv() => {
                if !pump.is_empty() || dc.label().await? != ch.label() || !dc.ordered().await?
                    || dc.max_retransmits().await?.is_some() || dc.max_packet_life_time().await?.is_some() {
                    bail!("unexpected room data channel");
                }
                tracing::debug!(
                    channel = ch.label(),
                    attempt,
                    since_ice_ms = since_ice_ms(report),
                    "room attempt: data channel open"
                );
                pump.spawn(read(dc, attempt, report.events.clone()));
            }
            Some(result) = pump.join_next() => return result?,
            // 'Disconnected' is transient by spec: the pair usually
            // recovers within seconds (NAT rebinding, radio handover).
            // Cutting the attempt on the first one killed handshakes
            // that were about to prove. Give it a grace window; a
            // genuinely dead path is caught by the probe echo timeout.
            _ = async {
                let _ = disconnected.wait_for(|down| *down).await;
                tokio::time::sleep(DISCONNECT_GRACE).await;
            } => {
                if *disconnected.borrow() {
                    bail!("peer disconnected");
                }
            }
            _ = states.changed() => {
                let state = *states.borrow();
                tracing::debug!(
                    channel = ch.label(),
                    attempt,
                    since_ice_ms = since_ice_ms(report),
                    ?state,
                    "room attempt: connection state"
                );
                if state == peer::RTCPeerConnectionState::Connected {
                    if let Ok(mut slot) = report.ice_connected_at.lock() {
                        if slot.is_none() {
                            *slot = Some(Instant::now());
                        }
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(1)), if !spray.is_empty() => {
                for _ in 0..16 {
                    let Some(guess) = spray.pop_front() else { break };
                    if let Err(err) = peer.add_candidate(guess).await {
                        tracing::debug!(%err, "room ICE candidate unavailable");
                    }
                }
            }
        }
    }
}

async fn read(dc: DataChannel, attempt: u32, events: mpsc::Sender<Event>) -> Result<()> {
    let mut reported_open = dc.ready_state().await? == RTCDataChannelState::Open;
    if reported_open {
        events.send(Event::Open(attempt, dc.clone())).await?;
    }
    while let Some(event) = dc.poll().await {
        match event {
            ChannelEvent::OnOpen if !reported_open => {
                reported_open = true;
                events.send(Event::Open(attempt, dc.clone())).await?;
            }
            ChannelEvent::OnMessage(message) if message.data.len() <= MAX_PAYLOAD + 14 => {
                events
                    .send(Event::Direct(
                        attempt,
                        message.is_string,
                        message.data.freeze(),
                    ))
                    .await?;
            }
            ChannelEvent::OnMessage(_) | ChannelEvent::OnClose | ChannelEvent::OnError => break,
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(text: &str) -> RTCIceCandidateInit {
        RTCIceCandidateInit {
            candidate: text.to_string(),
            sdp_mid: None,
            sdp_mline_index: None,
            username_fragment: None,
            url: None,
        }
    }

    #[test]
    fn predicted_neighbours_shift_only_the_port() {
        let srflx = candidate(
            "candidate:1 1 udp 2122260223 1.20.154.87 53489 typ srflx raddr 192.168.0.100 rport 53489",
        );
        let guesses = predicted_candidates(&srflx, 0);
        assert_eq!(guesses.len(), 240);
        assert!(guesses
            .iter()
            .any(|g| g.candidate.contains(" 1.20.154.87 53490 ")));
        assert!(guesses
            .iter()
            .any(|g| g.candidate.contains(" 1.20.154.87 53377 ")));
        // Every guess keeps the related address and gets its own foundation.
        assert!(guesses
            .iter()
            .all(|g| g.candidate.contains("raddr 192.168.0.100 rport 53489")));
        assert!(guesses
            .iter()
            .all(|g| g.candidate.starts_with("candidate:1p")));
        // Near ports come first, with priority tapering by distance.
        assert!(guesses[0].candidate.contains(" 1.20.154.87 53490 "));
        assert!(guesses[1].candidate.contains(" 1.20.154.87 53488 "));
        let near_priority: u32 = guesses[0]
            .candidate
            .split_whitespace()
            .nth(3)
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(near_priority, 2122260223 - 100_000);
    }

    #[test]
    fn sub_attempts_spray_disjoint_bands() {
        let srflx = candidate(
            "candidate:1 1 udp 2122260223 1.20.154.87 53489 typ srflx raddr 192.168.0.100 rport 53489",
        );
        let port_of =
            |text: &str| -> i32 { text.split_whitespace().nth(5).unwrap().parse().unwrap() };
        let above = predicted_candidates(&srflx, 1);
        assert_eq!(above.len(), 240);
        assert!(above
            .iter()
            .all(|g| (121..=360).contains(&(port_of(&g.candidate) - 53489))));
        assert_eq!(port_of(&above[0].candidate) - 53489, 121);
        let below = predicted_candidates(&srflx, 2);
        assert_eq!(below.len(), 240);
        assert!(below
            .iter()
            .all(|g| (-360..=-121).contains(&(port_of(&g.candidate) - 53489))));
        assert_eq!(port_of(&below[0].candidate) - 53489, -121);
    }

    #[test]
    fn non_srflx_and_garbage_yield_no_guesses() {
        let host = candidate("candidate:1 1 udp 2122260223 192.168.0.100 53489 typ host");
        assert!(predicted_candidates(&host, 0).is_empty());
        assert!(predicted_candidates(&candidate("not a candidate"), 0).is_empty());
        assert!(predicted_candidates(&candidate(""), 0).is_empty());
    }

    #[test]
    fn the_sprayed_sub_takes_the_likeliest_band() {
        // The app's group sub-1 dial (wire id 9) must not skip the near band
        // for +121..+360: it is the retry that actually punches.
        assert_eq!(spray_band(1), 0);
        // A later group's exact sub still sprays its near band.
        assert_eq!(spray_band(0), 0);
        assert_eq!(spray_band(2), 1);
        assert_eq!(spray_band(3), 2);
        let srflx = candidate(
            "candidate:1 1 udp 2122260223 1.20.154.87 53489 typ srflx raddr 192.168.0.100 rport 53489",
        );
        let near = predicted_candidates(&srflx, spray_band(1));
        let shifts: Vec<i32> = near
            .iter()
            .map(|g| {
                g.candidate
                    .split_whitespace()
                    .nth(5)
                    .unwrap()
                    .parse::<i32>()
                    .unwrap()
                    - 53489
            })
            .collect();
        assert_eq!(shifts[0], 1);
        assert_eq!(shifts[1], -1);
        assert!(shifts.iter().all(|d| d.abs() <= PREDICT_RANGE));
    }

    #[test]
    fn a_guess_is_never_sprayed_again() {
        let srflx = candidate(
            "candidate:1 1 udp 2122260223 1.20.154.87 53489 typ srflx raddr 192.168.0.100 rport 53489",
        );
        assert!(!is_guess(&srflx));
        let guess = predicted_candidates(&srflx, 0).remove(0);
        assert!(is_guess(&guess));
        let host = candidate("candidate:2 1 udp 2122260223 192.168.0.100 53489 typ host");
        assert!(!is_guess(&host));
        assert!(!is_guess(&candidate("garbage")));
        // A foundation that merely contains a 'p' without the port tail is
        // an ordinary candidate, not one of ours.
        assert!(!is_guess(&candidate(
            "candidate:portable 1 udp 1 10.0.0.1 53489 typ srflx raddr 10.0.0.1 rport 1"
        )));
    }

    #[test]
    fn guesses_stay_inside_the_port_range() {
        let edge = candidate("candidate:1 1 udp 1 10.0.0.1 10 typ srflx raddr 10.0.0.1 rport 10");
        let guesses = predicted_candidates(&edge, 0);
        assert!(guesses.iter().all(|g| {
            let port: i32 = g
                .candidate
                .split_whitespace()
                .nth(5)
                .unwrap()
                .parse()
                .unwrap();
            (1..=65535).contains(&port)
        }));
        assert_eq!(guesses.len(), 129);
    }
}
