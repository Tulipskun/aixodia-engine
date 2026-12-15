//! Rebuilding a returning client's screen from ring + modes.

use super::*;

/// The bytes that put a client's screen where the shell already is.
///
/// The ring is the record, and it is replayed with the shell's own queries
/// stripped — an unanswered `DA`/`DSC` tail would have the client waiting on a
/// device that is not there.
pub(crate) fn replay_frame(
    history: Option<Vec<u8>>,
    modes: &[u8],
    ring: &[u8],
    rows: u16,
) -> Vec<u8> {
    let body = match history {
        Some(pane) => pane,
        None => history_tail(&strip_queries(ring), rows),
    };
    let mut out = replay_reset(modes);
    out.extend_from_slice(&body);
    out
}

/// What a client that fell behind is sent, and whether it has to be asked to
/// draw the screen it is on.
///
/// A subscriber's frames are dropped rather than queued without bound, so a slow
/// link sees a gap in the middle of the stream. Continuing from there left the
/// phone painting from a screen that no longer matched the shell, which read as
/// a terminal that had stopped: no new lines, and the cursor in the wrong place.
/// Only a resize — which asks for a repaint — put it right. The repair is the
/// frame an attach sends: clear, then the modes and the tail of the ring, or for
/// a full-screen program a clear and a kick.
pub(crate) fn resync_frame(modes: &ModeTracker, ring: &[u8], rows: u16) -> (Vec<u8>, bool) {
    let replay = modes.replay();
    if modes.alt_screen() {
        (replay_reset(&replay), true)
    } else {
        (replay_frame(None, &replay, ring, rows), false)
    }
}

/// The bytes that clear a client's screen and put it in the modes the program
/// left on, with no output of its own.
pub(crate) fn replay_reset(modes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RIS_RESET.len() + modes.len());
    out.extend_from_slice(RIS_RESET);
    out.extend_from_slice(modes);
    out
}

/// The history of a shell's output a client is given, cut on a line boundary.
///
/// A replay is painted by scrolling a fresh screen, not by restoring one: every
/// line fed in above the screen's height pushes the earlier ones up and away,
/// which is what a terminal is supposed to do. That is why the tail is what
/// goes on the wire — the last `rows` lines end up on the screen, and the ones
/// before them end up in the client's scrollback, where a reader can pan to
/// them. Feeding the whole ring instead is what made the phone parse the entire
/// history of the session before it painted anything.
///
/// So the window is bounded twice: by lines, so the frame stays a history and
/// not a transcript, and by bytes, so a session that printed one enormous line
/// cannot spend the whole frame on it. Both cuts land on a newline, so an escape
/// sequence is never split in half. The one case with no boundary to cut on — no
/// newline in the last [`REPLAY_BYTES`] — keeps the raw tail: the cap is there to
/// keep the frame small, and that matters more than a mid-sequence cut the client
/// recovers from at the next reset.
pub(crate) fn history_tail(ring: &[u8], rows: u16) -> Vec<u8> {
    let want = (rows as usize).max(REPLAY_LINES);
    let mut seen = 0usize;
    // Nothing is dropped unless the ring really holds more lines than the window
    // wants; a short ring is the whole history already.
    let mut start = 0usize;
    for i in (0..ring.len()).rev() {
        if ring[i] == b'\n' {
            seen += 1;
            if seen > want {
                start = i + 1;
                break;
            }
        }
    }
    if ring.len() - start > REPLAY_BYTES {
        // Applied second, and only forward, so the line cut still holds.
        let cut = ring.len() - REPLAY_BYTES;
        start = match ring[cut..].iter().position(|b| *b == b'\n') {
            Some(offset) => cut + offset + 1,
            None => cut,
        };
    }
    ring[start..].to_vec()
}

/// Whether a reattach must ask the client to paint the screen back.
///
/// The rule is the replay, not the resize. A plain shell's replay carries its
/// history tail, so the frame already paints everything the client needs. A
/// full-screen program's replay is a bare reset — `RIS` plus the modes, with no
/// body — because its ring is megabytes of cursor moves and not the screen it
/// is showing. So the program has to be asked to paint, always.
///
/// It used to be skipped when the attach resized the pane, on the reasoning
/// that TIOCSWINSZ had just signalled the program. It had — but that signal
/// fired inside `acquire`, before the new subscriber existed, so the repaint it
/// produced went to nobody and the ring that caught it is thrown away for the
/// alternate screen. The client then received a cleared screen and nothing
/// else: the black pane that only a resize *from the phone* seemed to fix, and
/// at an unchanged size even that raises no SIGWINCH at all.
pub(crate) fn reattach_kick(alt_screen: bool) -> bool {
    alt_screen
}
