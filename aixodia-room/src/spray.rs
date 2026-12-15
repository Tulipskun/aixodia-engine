//! ICE candidate spraying: guessed neighbours of a received srflx
//! candidate, partitioned into bands per sub-attempt. Pure functions.

use aixodia_p2p::peer::RTCIceCandidateInit;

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
pub(crate) const PREDICT_RANGE: i32 = 120;

/// Most guesses one attempt may hold queued at a time. Guesses are
/// best-effort: keeping the queue bounded stops a burst of sprayed
/// candidates from growing it without limit while the ICE agent drains.
pub(crate) const SPRAY_LIMIT: usize = 768;

/// Whether a candidate is itself a sprayed guess (`candidate:<base>p<port>`,
/// the foundation both sides stamp on synthesised candidates). Guesses are
/// still added to the agent — one of them may be the live mapping — but they
/// are never expanded again: spraying a guess multiplies the guess set
/// instead of searching it, and the peer's own guesses arriving as candidates
/// turned 240 guesses into 240 more apiece.
pub(crate) fn is_guess(candidate: &RTCIceCandidateInit) -> bool {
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
pub(crate) fn spray_band(sub: u32) -> u32 {
    match sub {
        2 => 1, // +121..=+360
        3 => 2, // -121..=-360
        _ => 0, // the near band around the measured pair
    }
}

pub(crate) fn predicted_candidates(
    candidate: &RTCIceCandidateInit,
    sub: u32,
) -> Vec<RTCIceCandidateInit> {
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
