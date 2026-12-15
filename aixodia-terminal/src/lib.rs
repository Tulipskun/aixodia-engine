//! The shell of the engine's machine over a WebSocket.
//!
//! Port of `io/terminal`. One master pty owns one shell; subscribers attach and
//! detach without ending it. Output is kept in a 4 MiB ring so a returning
//! client gets the tail and the modes the program left on.

mod holder;
mod modes;
mod pty;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(crate) type Logf = Arc<dyn Fn(String) + Send + Sync>;

use aixodia_wsock::{MessageReader, MessageWriter, OP_BINARY, OP_CLOSE, OP_PING, OP_PONG, OP_TEXT};

use modes::{strip_queries, trim_ring, ModeTracker};
use pty::{process_alive, process_start};

pub(crate) const DEFAULT_LIMIT: usize = 16;
pub(crate) const DEFAULT_PING_EVERY: Duration = Duration::from_secs(30);
pub(crate) const MIN_SIZE: u16 = 1;
/// The grid a shell is opened at before a phone has said what its screen is.
pub(crate) const DEFAULT_COLS: u16 = 80;
pub(crate) const DEFAULT_ROWS: u16 = 24;
pub(crate) const MAX_SIZE: u16 = 1000;
pub(crate) const MIN_WIRE_COLS: i64 = 10;
pub(crate) const MIN_WIRE_ROWS: i64 = 2;
pub(crate) const IDLE_REAP_AFTER: Duration = Duration::from_secs(30 * 60);
pub(crate) const RING_CAP: usize = 4 << 20;
pub(crate) const RIS_RESET: &[u8] = b"\x1bc";
/// How many lines of a plain shell's output a reattaching client is handed.
///
/// The screen only needs the last `rows` of them; the rest scroll into the
/// client's own scrollback, which is what a phone asks for when it reconnects
/// and pans history. One screenful was the whole replay, so a client that had
/// just attached had nothing above the viewport to pan and could not look back
/// at all until the shell wrote new lines.
pub(crate) const REPLAY_LINES: usize = 2000;
/// What that history may cost on the wire, whatever the session printed.
///
/// A line count is not a size: one line can carry a progress bar worth a
/// megabyte, and a session that printed no newline has no line to stop at. The
/// frame stays well under the socket's frame cap either way, because the phone
/// parses the replay before it paints anything.
pub(crate) const REPLAY_BYTES: usize = 256 << 10;

pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn clamp(value: i64) -> u16 {
    value.clamp(MIN_SIZE as i64, MAX_SIZE as i64) as u16
}

mod http;
mod replay;
mod server;
mod session;

pub use server::Server;
pub use session::Info;

use http::{greet, pump_writer, subscribe, wire_size};
use replay::{reattach_kick, replay_frame, replay_reset, resync_frame};
use session::{Frame, Session, Shell};

/// Runs a shell for the engine that started it, and for the ones that replace it.
///
/// This is the body of the `term-holder` subcommand. It never returns.
pub fn run_holder(id: &str, shell: &str, cols: u16, rows: u16, dir: Option<&str>) -> ! {
    let err = holder::run(id, shell, cols, rows, dir);
    eprintln!("term-holder: {err}");
    std::process::exit(1);
}

/// The id, columns and rows as the wire should see them: an empty id means a
/// new shell, and a size below the wire minimum means "whatever the shell had".

fn default_shell() -> String {
    if std::path::Path::new("/bin/bash").exists() {
        "/bin/bash".to_string()
    } else {
        "/bin/sh".to_string()
    }
}

fn new_id() -> String {
    format!("t-{}", uuid::Uuid::new_v4().simple())
}

fn percent_decode(value: &str) -> String {
    // On bytes, never by slicing the &str at byte offsets: `%` beside a
    // multibyte character sliced mid-char and panicked (abort in release).
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn wanted_size(query: &str) -> (i64, i64) {
    let mut cols = 80i64;
    let mut rows = 24i64;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let value = value.parse::<i64>().unwrap_or(0);
        match key {
            "cols" => cols = value,
            "rows" => rows = value,
            _ => {}
        }
    }
    if cols < MIN_WIRE_COLS {
        cols = 80;
    }
    if rows < MIN_WIRE_ROWS {
        rows = 24;
    }
    (clamp(cols) as i64, clamp(rows) as i64)
}

#[cfg(test)]
mod tests {
    use super::{reattach_kick, replay_frame};
    use crate::modes::ModeTracker;

    #[test]
    fn percent_decode_handles_multibyte_text() {
        assert_eq!(super::percent_decode("%E2%82%AC"), "\u{20ac}");
        assert_eq!(
            super::percent_decode("a+b"),
            "a+b",
            "plus is literal here, not a space"
        );
        let _ = super::percent_decode("%\u{20ac}"); // must not panic
    }

    #[test]
    fn a_plain_shell_reattaches_from_the_ring() {
        // Its replay carries the history tail, so the frame is already the screen.
        assert!(!reattach_kick(false));
    }

    #[test]
    fn a_full_screen_program_is_always_asked_to_paint() {
        // A program in the alternate screen gets a bare reset from the replay:
        // no body, no screen. Only a SIGWINCH makes it draw one, and it has to
        // be sent after the subscriber exists or the repaint goes to nobody.
        assert!(reattach_kick(true));
    }

    #[test]
    fn an_alternate_screen_replay_has_no_body_to_paint_from() {
        // The two facts behind always kicking: the alternate screen's frame is
        // the reset alone, and a resize at the same size raises no SIGWINCH.
        let replay = super::replay_reset(b"\x1b[?1049h");
        assert_eq!(replay, b"\x1bc\x1b[?1049h");
    }

    #[test]
    fn the_ring_is_replayed_when_there_is_no_history() {
        // A holder keeps its own ring across an engine restart, so the engine's
        // replay is what the phone paints on reconnect.
        let ring_only = replay_frame(None, b"\x1b[?1h", b"ring tail\n", 24);
        assert!(ring_only.ends_with(b"ring tail\n"));
        assert!(
            ring_only.starts_with(b"\x1bc"),
            "the client must clear first"
        );
    }

    #[test]
    fn history_wins_over_the_ring_when_both_exist() {
        let replay = replay_frame(
            Some(b"old history".to_vec()),
            b"\x1b[?1h",
            b"ring tail\n",
            24,
        );
        assert_eq!(replay, b"\x1bc\x1b[?1hold history".to_vec());
    }

    #[test]
    fn a_replay_ends_on_the_last_screenful_and_keeps_history_above_it() {
        // Painting by scrolling means the tail of the replay is the screen and
        // everything before it is the client's scrollback, which is exactly what
        // a reader who just reattached wants to pan. A replay that stopped at one
        // screenful left that scrollback empty.
        let mut ring = Vec::new();
        for n in 0..100 {
            ring.extend_from_slice(format!("line {n}\n").as_bytes());
        }
        let replay = replay_frame(None, b"", &ring, 5);
        let body = &replay[super::RIS_RESET.len()..];
        assert_eq!(body, ring.as_slice(), "the ring is the history");
        let painted: Vec<&[u8]> = body.split(|b| *b == b'\n').collect();
        assert!(
            painted[painted.len() - 6..].starts_with(&[&b"line 95"[..]]),
            "the last screenful is what the screen ends on"
        );
    }

    #[test]
    fn a_long_history_is_bounded_by_lines_and_not_by_the_ring() {
        let mut ring = Vec::new();
        for n in 0..(super::REPLAY_LINES * 3) {
            ring.extend_from_slice(format!("{n}\n").as_bytes());
        }
        let replay = replay_frame(None, b"", &ring, 10);
        let body = &replay[super::RIS_RESET.len()..];
        assert_eq!(
            body.iter().filter(|b| **b == b'\n').count(),
            super::REPLAY_LINES,
            "the window is a history, not the transcript"
        );
        assert!(body.ends_with(format!("{}\n", super::REPLAY_LINES * 3 - 1).as_bytes()));
    }

    #[test]
    fn a_line_too_wide_for_the_frame_is_cut_by_bytes() {
        // One line can be worth more than the whole frame; the cap has to bite
        // even though there is no line boundary to cut on below it.
        let mut ring = b"first\n".to_vec();
        ring.extend(std::iter::repeat_n(b'x', super::REPLAY_BYTES * 2));
        let replay = replay_frame(None, b"", &ring, 10);
        let body = &replay[super::RIS_RESET.len()..];
        assert!(
            body.len() <= super::REPLAY_BYTES,
            "the frame was {} bytes",
            body.len()
        );
    }

    #[test]
    fn a_cut_never_lands_inside_an_escape_sequence() {
        // Splitting an escape leaves the client in a state no program asked for.
        let mut ring = Vec::new();
        for n in 0..10 {
            let colour = 30 + n;
            let line = format!("{}[{}mtext {}\n", '\u{1b}', colour, n);
            ring.extend_from_slice(line.as_bytes());
        }
        let replay = replay_frame(None, b"", &ring, 3);
        let body = &replay[super::RIS_RESET.len()..];
        assert!(
            body.starts_with(b"\x1b[3"),
            "the cut must fall on a line boundary, not mid-sequence"
        );
        // The byte cap cuts on a line boundary too.
        let mut wide = Vec::new();
        for n in 0..(super::REPLAY_BYTES / 8) {
            let colour = n % 8;
            wide.extend_from_slice(format!("\u{1b}[3{colour}mtext\n").as_bytes());
        }
        let replay = replay_frame(None, b"", &wide, 3);
        let body = &replay[super::RIS_RESET.len()..];
        assert!(body.starts_with(b"\x1b[3"), "a byte cut began mid-sequence");
    }

    /// A client that fell 256 frames behind lost a piece of the middle of the
    /// stream. Skipping the gap left it painting a screen that no longer matched
    /// the shell; the repair is the frame an attach sends, so the resize that
    /// used to be the only cure is no longer needed.
    #[test]
    fn a_client_that_fell_behind_is_given_the_screen_again() {
        let modes = ModeTracker::new();
        let (frame, alt) = super::resync_frame(&modes, b"last line\n", 24);
        assert!(!alt, "a plain shell is repainted from its ring");
        assert!(frame.starts_with(b"\x1bc"), "the client must clear first");
        assert!(frame.ends_with(b"last line\n"), "and then be caught up");

        let mut full_screen = ModeTracker::new();
        full_screen.scan(b"\x1b[?1049h");
        let (frame, alt) = super::resync_frame(&full_screen, b"cursor moves only", 24);
        assert!(alt, "a full-screen program draws itself when asked");
        assert_eq!(
            frame,
            b"\x1bc\x1b[?1049h".to_vec(),
            "and its ring is not a screen to replay"
        );
    }

    #[test]
    fn a_full_screen_session_replays_the_reset_and_not_the_ring() {
        // A program in the alternate screen draws with cursor moves, so its ring
        // is not a screen and has no line to cut on: replaying it shipped four
        // megabytes to the phone on every attach. The repaint is the kick's job.
        assert_eq!(
            super::replay_reset(b"\x1b[?1049h"),
            b"\x1bc\x1b[?1049h".to_vec()
        );
    }
}
