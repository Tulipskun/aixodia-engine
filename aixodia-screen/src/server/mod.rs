//! The socket: frames out, fingers in.
//!
//! One connection carries both directions. The server sends a small JSON hello
//! and then binary frames, each a batch of changed tiles preceded by a four-byte
//! count — a batch rather than a frame per tile, so a redraw does not cost one
//! write syscall per square. The client sends JSON in the other direction:
//! pointer moves, button presses, wheel notches, key presses, and settings.
//!
//! The display is opened once per hub, not once per connection: two clients
//! watching the same screen share one capture, and a second phone does not pay
//! for the first one's setup. Only one capture runs at a time — see
//! [`ScreenHub::capture`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine as _;
use futures_util::SinkExt;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::cursor;
use crate::encoder::{self, EncodeSettings, H264Encoder};
use crate::frame::Button;
use crate::pane::{self, Events};
use crate::wayland;

/// How the picture is produced and the preferred size for a new pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Requested width when the compositor is first opened.
    pub width: u32,
    /// Requested height when the compositor is first opened.
    pub height: u32,
    /// Frames per second ceiling. The capture loop sleeps between frames.
    pub fps: u32,
    pub encode: EncodeSettings,
    /// How the picture is compressed. JPEG tiles are the default and the
    /// fallback: they need nothing of the client but a decoder for a format
    /// every platform has. H.264 costs a fraction of the bandwidth for the same
    /// picture — measured at 3.7 KB against 237 KB for a scrolled screen here —
    /// so it is worth having where the client can decode it.
    pub codec: Codec,
}

/// How often the pointer's cursor is looked at, in milliseconds.
///
/// Reading it is a round trip to the X server and it changes at the pace of a
/// hand crossing into another window, not at the pace of a frame.
const CURSOR_POLL_MS: u128 = 120;

/// How many encoded frames may pass before a keyframe is forced.
///
/// A fallback for viewers that miss a requested keyframe, without spending
/// most of the bitrate on full pictures.
const KEYFRAME_EVERY: u32 = 30;

/// How the picture is compressed on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// One JPEG per changed tile.
    Jpeg,
    /// One H.264 access unit per frame.
    H264,
}

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::Jpeg => "jpeg",
            Codec::H264 => "h264",
        }
    }

    /// Reads a codec name, refusing anything unknown rather than guessing.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "jpeg" => Some(Codec::Jpeg),
            "h264" => Some(Codec::H264),
            _ => None,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            // 1280x720 is two thirds of a 1080p page in each direction and a
            // quarter of the pixels: readable at a phone's size, and small
            // enough that a full-page change still fits a slow link.
            width: 1280,
            height: 720,
            fps: 15,
            encode: EncodeSettings::default(),
            codec: Codec::Jpeg,
        }
    }
}

impl Settings {
    fn sanitized(self) -> Self {
        Self {
            width: self.width.clamp(320, 3840),
            height: self.height.clamp(240, 2160),
            fps: self.fps.clamp(1, 60),
            encode: self.encode.sanitized(),
            codec: self.codec,
        }
    }
}

mod attach;
mod capture;
mod handlers;
mod hub;

pub use attach::attach;
pub use handlers::router;
#[allow(unused_imports)]
pub(crate) use handlers::{cursor_message, query_param};
#[allow(unused_imports)]
use hub::FrameState;
pub use hub::ScreenHub;
#[allow(unused_imports)]
pub(crate) use hub::{ClientMessage, Scroll};

#[cfg(test)]
mod codec_choice {
    //! Which compression is used, and what happens to a name nobody knows.

    use super::*;

    #[test]
    fn jpeg_is_the_default_so_an_old_client_still_works() {
        assert_eq!(Settings::default().codec, Codec::Jpeg);
    }

    #[test]
    fn the_names_round_trip() {
        assert_eq!(Codec::parse("jpeg"), Some(Codec::Jpeg));
        assert_eq!(Codec::parse("h264"), Some(Codec::H264));
        assert_eq!(Codec::Jpeg.as_str(), "jpeg");
        assert_eq!(Codec::H264.as_str(), "h264");
    }

    #[test]
    fn an_unknown_codec_is_refused_rather_than_guessed() {
        // Choosing something the client did not ask for would send it frames it
        // cannot decode, which looks exactly like a broken screen.
        assert_eq!(Codec::parse("h265"), None);
        assert_eq!(Codec::parse(""), None);
        assert_eq!(Codec::parse("H264"), None);
    }

    #[test]
    fn a_client_can_switch_codec_and_keep_everything_else() {
        let hub = ScreenHub::new("test-token");
        hub.update(&ClientMessage::Settings {
            codec: Some("h264".to_string()),
            width: None,
            height: None,
            fps: None,
            tile: None,
            quality: None,
        });
        let settings = hub.settings_now();
        assert_eq!(settings.codec, Codec::H264);
        // Nothing else moved.
        assert_eq!(settings.width, Settings::default().width);
        assert_eq!(settings.fps, Settings::default().fps);
    }

    #[test]
    fn an_unknown_codec_leaves_the_setting_alone() {
        let hub = ScreenHub::new("test-token");
        hub.update(&ClientMessage::Settings {
            codec: Some("mpeg2".to_string()),
            width: None,
            height: None,
            fps: None,
            tile: None,
            quality: None,
        });
        assert_eq!(hub.settings_now().codec, Codec::Jpeg);
    }

    #[test]
    fn a_keyframe_request_is_counted_once_however_often_asked() {
        let hub = ScreenHub::new("test-token");
        assert!(!hub.keyframe_wanted.load(Ordering::SeqCst));
        hub.apply(0, ClientMessage::RequestKeyframe);
        hub.apply(0, ClientMessage::RequestKeyframe);
        hub.apply(0, ClientMessage::RequestKeyframe);
        // The loop takes the flag; three requests are still one keyframe.
        assert!(hub.keyframe_wanted.swap(false, Ordering::SeqCst));
        assert!(!hub.keyframe_wanted.load(Ordering::SeqCst));
    }

    fn received_frame(
        frames: &mut broadcast::Receiver<Arc<Message>>,
    ) -> (serde_json::Value, Vec<u8>) {
        let message = frames.try_recv().expect("a frame was sent");
        let Message::Binary(bytes) = message.as_ref() else {
            panic!("screen frames should be binary");
        };
        let header_len = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let end = 4 + header_len;
        (
            serde_json::from_slice(&bytes[4..end]).unwrap(),
            bytes[end..].to_vec(),
        )
    }

    #[test]
    fn h264_recovery_sends_a_frame_a_fresh_decoder_can_read() {
        let hub = ScreenHub::new("test-token");
        hub.settings.lock().unwrap().codec = Codec::H264;
        let mut frames = hub.frames.subscribe();
        let mut state = FrameState::new();
        let (width, height) = (320, 240);
        let pixels = vec![80; (width * height * 4) as usize];

        hub.publish_frame(&pixels, width, height, &mut state)
            .unwrap();
        assert_eq!(received_frame(&mut frames).0["keyframe"], true);
        hub.publish_frame(&pixels, width, height, &mut state)
            .unwrap();
        assert_eq!(received_frame(&mut frames).0["keyframe"], false);

        hub.apply(0, ClientMessage::RequestKeyframe);
        hub.publish_frame(&pixels, width, height, &mut state)
            .unwrap();
        let (header, unit) = received_frame(&mut frames);
        assert_eq!(header["keyframe"], true);
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        assert!(decoder.decode(&unit).unwrap().is_some());

        state.since_keyframe = KEYFRAME_EVERY - 1;
        hub.publish_frame(&pixels, width, height, &mut state)
            .unwrap();
        let (header, unit) = received_frame(&mut frames);
        assert_eq!(header["keyframe"], true);
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        assert!(decoder.decode(&unit).unwrap().is_some());
    }

    #[test]
    fn switching_back_to_jpeg_sends_the_whole_unchanged_desktop() {
        let hub = ScreenHub::new("test-token");
        let mut frames = hub.frames.subscribe();
        let mut state = FrameState::new();
        let (width, height) = (320, 240);
        let pixels = vec![80; (width * height * 4) as usize];

        let tiles = hub
            .publish_frame(&pixels, width, height, &mut state)
            .unwrap();
        assert!(tiles > 0);
        received_frame(&mut frames);
        hub.settings.lock().unwrap().codec = Codec::H264;
        hub.publish_frame(&pixels, width, height, &mut state)
            .unwrap();
        assert_eq!(received_frame(&mut frames).0["keyframe"], true);

        hub.settings.lock().unwrap().codec = Codec::Jpeg;
        assert_eq!(
            hub.publish_frame(&pixels, width, height, &mut state)
                .unwrap(),
            tiles
        );
        assert_eq!(received_frame(&mut frames).0["type"], "frame");
    }
}
