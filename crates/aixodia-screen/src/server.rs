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

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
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

/// How the picture is produced. Every field can change while the engine runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Width the screen is captured at. The display is read at this size, so a
    /// smaller number is less to encode as well as less to send.
    pub width: u32,
    /// Height the screen is captured at.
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

/// What the capture loop carries between frames.
///
/// The codecs need different things: the tile path a baseline to diff against,
/// the video path an encoder. Both live here so the loop owns them and they are
/// dropped when the capture stops.
struct FrameState {
    /// The previous frame, for the tile path.
    previous: Vec<u8>,
    /// The encoder, for the video path.
    h264: Option<H264Encoder>,
    /// True when the next video frame must be decodable on its own.
    h264_keyframe_due: bool,
    /// The serial of the cursor already announced to the clients.
    ///
    /// X hands back the whole cursor every read; the serial is what says it is
    /// still the same object. Only a change is worth a message: a link under a
    /// resting finger would otherwise repeat its bitmap eight times a second for
    /// as long as it was hovered.
    cursor_serial: Option<u64>,
    /// When the shape was last looked at.
    cursor_checked: Option<std::time::Instant>,
    /// The pixels the frames are being scaled to, so a cursor's place can be
    /// said in the same pixels as the picture the client is looking at.
    frame_width: u32,
    frame_height: u32,
    /// Frames encoded since the last keyframe.
    ///
    /// A client that joins mid-stream has no earlier frame to predict from, and
    /// a client that dropped one has the same problem, so a keyframe has to
    /// arrive on a clock of its own rather than only when asked. Without this a
    /// viewer waited for the next change big enough to force one.
    since_keyframe: u32,
}

impl FrameState {
    fn new() -> Self {
        Self {
            previous: Vec::new(),
            h264: None,
            h264_keyframe_due: true,
            cursor_serial: None,
            cursor_checked: None,
            frame_width: 0,
            frame_height: 0,
            since_keyframe: 0,
        }
    }
}

/// The count and the capture task's ownership change under the same lock.
/// A viewer arriving during the last tick reuses that task; two tasks would
/// interleave frames from different H.264 encoders on the same stream.
#[derive(Default)]
struct CaptureViewers {
    count: usize,
    running: bool,
}

impl CaptureViewers {
    fn join(&mut self) -> bool {
        self.count += 1;
        let start_capture = !self.running;
        self.running = true;
        start_capture
    }

    fn leave(&mut self) {
        self.count -= 1;
    }

    fn should_capture(&mut self) -> bool {
        if self.count == 0 {
            self.running = false;
        }
        self.running
    }
}

/// One video frame as it crosses the socket.
#[derive(Serialize)]
struct VideoHeader {
    #[serde(rename = "type")]
    kind: &'static str,
    width: u32,
    height: u32,
    seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<(i32, i32)>,
    /// True when this frame stands on its own, so a client may start here.
    keyframe: bool,
}

/// One frame as it crosses the socket: the tiles that changed, in one message.
#[derive(Serialize)]
struct FrameHeader {
    #[serde(rename = "type")]
    kind: &'static str,
    width: u32,
    height: u32,
    /// Monotonic counter, so a client can notice a frame it never saw.
    seq: u64,
    /// The grid the tiles sit on, in picture pixels.
    ///
    /// A tile at the right or bottom edge is clipped to what is left of the
    /// picture, so its bitmap is smaller than the grid cell it belongs to.
    /// Placing it by its bitmap size would pull it toward the origin and leave a
    /// gap at the edge, so the grid size travels with every frame rather than
    /// being remembered from connect: `settings` can change it mid-stream.
    tile: u32,
    /// Where the machine's pointer is, so the client can draw it. The pointer
    /// is not part of the captured pixels — X takes it out of the framebuffer —
    /// so a client that wants to show it has to be told where it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<(i32, i32)>,
}

/// What the client is told when it connects.
#[derive(Serialize)]
struct Hello {
    #[serde(rename = "type")]
    kind: &'static str,
    width: u32,
    height: u32,
    fps: u32,
    tile: u32,
    quality: u8,
    /// True when the capture path is the fast one, so a client can show it.
    shm: bool,
    /// Which compression the frames will use, so a client can pick a decoder
    /// before the first frame arrives rather than guessing from its shape.
    codec: &'static str,
}

/// Which way a wheel notch turns.
///
/// A phone drag is two numbers, so a drag that is mostly sideways has to say so
/// rather than be sent as a vertical notch and hope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scroll {
    #[default]
    Vertical,
    Horizontal,
}

/// What the client sends while it is connected.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    /// Pointer moved to an absolute position on the captured screen.
    Move {
        x: i32,
        y: i32,
    },
    /// Button pressed at a position, in one message: a tap is a move and a
    /// press with no gap for the machine to see the pointer jump.
    Down {
        x: i32,
        y: i32,
        button: String,
    },
    Up {
        x: i32,
        y: i32,
        button: String,
    },
    /// A drag, in one step: press, move, release in that order.
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: String,
        /// Milliseconds to spread the movement over. The machine's own drag and
        /// drop needs the pointer to pass over the drop target, so a single jump
        /// is not the same thing.
        #[serde(default)]
        duration_ms: u64,
    },
    /// One wheel notch; positive scrolls down, or right on the horizontal axis.
    ///
    /// The axis is a word rather than a sign because X has four wheel buttons,
    /// and a client that only knows about the vertical one keeps working: the
    /// field defaults to it.
    Wheel {
        x: i32,
        y: i32,
        delta: i32,
        #[serde(default)]
        axis: Scroll,
    },
    /// A key, by X keysym name, with modifiers held around it.
    Key {
        keysym: String,
        #[serde(default)]
        mods: Vec<String>,
    },
    /// New picture settings, applied from the next frame.
    Settings {
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        fps: Option<u32>,
        #[serde(default)]
        tile: Option<u32>,
        #[serde(default)]
        quality: Option<u8>,
        /// "jpeg" or "h264". Anything else leaves the setting alone rather than
        /// silently choosing something the client did not ask for.
        #[serde(default)]
        codec: Option<String>,
    },
    /// A string to type, in any language.
    ///
    /// Characters the machine's layout cannot produce — Thai, emoji, anything
    /// outside its keyboard — are typed by borrowing an unused keycode rather
    /// than silently dropped, which is what pressing keys by name would do.
    Text {
        text: String,
    },
    /// Asks for a frame that stands on its own.
    ///
    /// A client only needs this when it has lost its decoder's state — after a
    /// resize, or when it joined mid-stream — and it is cheaper than
    /// reconnecting.
    RequestKeyframe,
}

fn button_from(name: &str) -> Button {
    match name {
        "right" => Button::Right,
        "middle" => Button::Middle,
        _ => Button::Left,
    }
}

struct ScreenInput {
    events: Events,
    /// The viewer that last pressed each button on the shared pointer.
    button_owners: HashMap<Button, u64>,
}

impl ScreenInput {
    fn new(pane: Arc<wayland::Pane>) -> Self {
        Self {
            events: Events::new(pane),
            button_owners: HashMap::new(),
        }
    }

    fn button(&mut self, viewer: u64, button: Button, pressed: bool) {
        if pressed {
            self.button_owners.insert(button, viewer);
        } else if self
            .button_owners
            .get(&button)
            .is_some_and(|&owner| owner != viewer)
        {
            return;
        } else {
            self.button_owners.remove(&button);
        }
        self.events.button(button, pressed);
    }

    fn release_buttons(&mut self, viewer: u64) {
        self.button_owners.retain(|&button, owner| {
            if *owner != viewer {
                return true;
            }
            self.events.button(button, false);
            false
        });
    }
}

/// Lives with the socket reader so a lost connection releases its own buttons
/// even if writing the last picture failed and the reader had to be cancelled.
struct ViewerInput {
    hub: Arc<ScreenHub>,
    id: u64,
}

impl Drop for ViewerInput {
    fn drop(&mut self) {
        let mut guard = self.hub.input.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(input) = guard.as_mut() {
            input.release_buttons(self.id);
        }
    }
}

/// The shared state behind the screen socket.
pub struct ScreenHub {
    /// The engine's master token, so the ticket endpoint can refuse a caller
    /// that has not signed in. The socket itself is opened with a ticket.
    token: String,
    tickets: aixodia_wsock::Tickets,
    settings: Mutex<Settings>,
    screen: Mutex<Option<Arc<wayland::Pane>>>,
    /// A separate connection, used only for input.
    ///
    /// Never held while a frame is being read, which is the whole point: an
    /// event that had to wait behind a grab arrived in jerks.
    input: Arc<Mutex<Option<ScreenInput>>>,
    next_viewer_id: AtomicU64,
    /// How many clients are watching.
    ///
    /// The capture loop must run exactly while somebody is looking and stop
    /// when nobody is, and a plain true/false flag cannot say that. It was
    /// false whenever the connection that happened to start the loop left —
    /// even with other clients still connected — which stopped the capture for
    /// everybody and left those clients with a frozen picture after two frames.
    viewers: Mutex<CaptureViewers>,
    /// Set when a client asks for a frame it can start from. The loop clears it
    /// after honouring it, so a request costs one keyframe however many clients
    /// made it at once.
    keyframe_wanted: AtomicBool,
    /// Broadcast so every connected client sees the same frame.
    frames: broadcast::Sender<Arc<Message>>,
    sequence: AtomicU32,
}

impl ScreenHub {
    /// Builds a hub guarded by the engine's master `token`.
    pub fn new(token: impl Into<String>) -> Arc<Self> {
        let (frames, _) = broadcast::channel(8);
        Arc::new(Self {
            token: token.into(),
            tickets: aixodia_wsock::Tickets::new(),
            settings: Mutex::new(Settings::default()),
            screen: Mutex::new(None),
            input: Arc::new(Mutex::new(None)),
            next_viewer_id: AtomicU64::new(0),
            viewers: Mutex::new(CaptureViewers::default()),
            keyframe_wanted: AtomicBool::new(false),
            frames,
            sequence: AtomicU32::new(0),
        })
    }

    /// Sets the capture ceiling from the engine's own configuration, before any
    /// client has asked for one.
    ///
    /// The value is clamped to the same 1–60 a client's is, so a typo in a
    /// settings file cannot stop the picture. A client that later sends its own
    /// rate still wins: this is the machine's default, not the phone's setting.
    pub fn set_fps(&self, fps: u32) {
        let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        settings.fps = fps.clamp(1, 60);
    }

    /// The rate the capture loop is using now, for the log line that says where
    /// a configured value came from.
    pub fn fps(&self) -> u32 {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).fps
    }

    /// The platform facts the client is told once: the real captured size and
    /// whether the fast path is in use.
    fn describe(&self) -> (u32, u32, bool) {
        let settings = *self.settings.lock().unwrap_or_else(|e| e.into_inner());
        let screen = self.screen.lock().unwrap_or_else(|e| e.into_inner());
        match screen.as_ref() {
            Some(s) => (s.width(), s.height(), s.using_shm()),
            None => (settings.width, settings.height, false),
        }
    }

    /// The grid the tiles sit on, as the encoder is using it now.
    fn tile(&self) -> u32 {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .encode
            .tile
    }

    /// Applies a client's request, keeping what it did not mention.
    fn update(&self, message: &ClientMessage) {
        let ClientMessage::Settings {
            width,
            height,
            fps,
            tile,
            quality,
            codec,
        } = message
        else {
            return;
        };
        let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = width {
            settings.width = *value;
        }
        if let Some(value) = height {
            settings.height = *value;
        }
        if let Some(value) = fps {
            settings.fps = *value;
        }
        if let Some(value) = tile {
            settings.encode.tile = *value;
        }
        if let Some(value) = quality {
            settings.encode.quality = *value;
        }
        // An unknown codec name leaves the setting alone. Guessing would hand
        // the client frames in a shape it cannot decode.
        if let Some(value) = codec.as_ref().and_then(|name| Codec::parse(name)) {
            settings.codec = value;
        }
        *settings = settings.sanitized();
        // The next frame is read at the new size, so the captured image has to
        // be rebuilt; dropping it makes the next `frame()` reopen at the size.
        if width.is_some() || height.is_some() {
            let mut screen = self.screen.lock().unwrap_or_else(|e| e.into_inner());
            *screen = None;
        }
    }

    /// The current settings, for the capture loop.
    fn settings_now(&self) -> Settings {
        *self.settings.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens the pane if it is not open yet, at the current settings.
    fn ensure_screen(&self) -> Result<(), String> {
        self.open_compositor()
    }

    /// Opens the compositor, and gives the input handle the same pane so a
    /// finger goes where the picture came from.
    fn open_compositor(&self) -> Result<(), String> {
        let pane = {
            let mut guard = self.screen.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some(pane) => Arc::clone(pane),
                None => {
                    let settings = self.settings_now();
                    let pane =
                        pane::open(settings.width, settings.height).map(|panes| panes.source)?;
                    *guard = Some(Arc::clone(&pane));
                    pane
                }
            }
        };
        // A client started by the engine finds the compositor through these two
        // variables, and nobody else's display through them.
        std::env::set_var("XDG_RUNTIME_DIR", pane.dir());
        std::env::set_var("WAYLAND_DISPLAY", crate::wayland::SOCKET);
        let mut input = self.input.lock().unwrap_or_else(|e| e.into_inner());
        if input.is_none() {
            *input = Some(ScreenInput::new(pane));
        }
        Ok(())
    }

    /// Captures a frame and sends it in whichever compression is set.
    ///
    /// JPEG keeps a baseline to diff against; H.264 keeps an encoder, because
    /// the compression of a frame depends on the frames before it. Both are held
    /// by the loop rather than the hub, so they die with the capture.
    fn publish(&self, state: &mut FrameState) -> Result<usize, String> {
        // The screen lock is held only while the pixels are read; encoding and
        // sending happen without it so a slow client cannot stall the capture.
        let (frame, width, height) = {
            let mut guard = self.screen.lock().unwrap_or_else(|e| e.into_inner());
            // A size change drops the captured image so it is rebuilt at the new
            // size. Nothing else would rebuild it: the capture loop only used to
            // start on a viewer arriving, so the first frame after a Settings
            // change ended the loop with "display is not open" and the picture
            // froze while the client kept watching. Reopening here keeps the
            // stream running across the change.
            if guard.is_none() {
                let settings = self.settings_now();
                let pane = pane::open(settings.width, settings.height).map(|panes| panes.source)?;
                let mut input = self.input.lock().unwrap_or_else(|e| e.into_inner());
                if input.is_none() {
                    *input = Some(ScreenInput::new(Arc::clone(&pane)));
                }
                *guard = Some(pane);
            }
            let screen = guard.as_ref().ok_or("display is not open")?;
            let frame = screen.frame().map_err(|e| e.to_string())?;
            (frame.pixels, frame.width, frame.height)
        };
        self.publish_frame(&frame, width, height, state)
    }

    fn publish_frame(
        &self,
        frame: &[u8],
        width: u32,
        height: u32,
        state: &mut FrameState,
    ) -> Result<usize, String> {
        let keyframe_wanted = self.keyframe_wanted.swap(false, Ordering::SeqCst);
        let resized = (state.frame_width, state.frame_height) != (width, height);
        // Remembered so the cursor's own message can be said in the same pixels
        // as the picture this client is looking at.
        state.frame_width = width;
        state.frame_height = height;
        if self.settings_now().codec == Codec::H264 {
            state.h264_keyframe_due |= keyframe_wanted;
            return self.send_h264(frame, width, height, state);
        }

        // Clients discarded their tile bitmaps while watching H.264. Even an
        // unchanged desktop needs a full JPEG frame when switching back.
        let switched_to_jpeg = state.h264.take().is_some();
        let force_all = keyframe_wanted || resized || switched_to_jpeg;
        state.previous.resize(frame.len(), 0);
        self.send_tiles(frame, width, height, force_all, &mut state.previous)
    }

    /// Sends one frame as an H.264 access unit.
    ///
    /// A separate message shape, not a variant of the tile message: the client
    /// either has a video decoder or it does not, and a frame it cannot read is
    /// worse than no frame.
    fn send_h264(
        &self,
        frame: &[u8],
        width: u32,
        height: u32,
        state: &mut FrameState,
    ) -> Result<usize, String> {
        // A change of size or codec invalidates the encoder, which is tied to
        // both. Rebuilding it means the next frame is a keyframe.
        let needs_encoder = match &state.h264 {
            Some(existing) => existing.size() != (width, height),
            None => true,
        };
        if needs_encoder {
            state.h264 = Some(H264Encoder::new(width, height)?);
            state.h264_keyframe_due = true;
        }
        let encoder = state.h264.as_mut().expect("an encoder was just built");
        let force_keyframe = state.h264_keyframe_due || state.since_keyframe >= KEYFRAME_EVERY - 1;
        let encoder::H264AccessUnit { payload, keyframe } =
            encoder.encode_frame(frame, force_keyframe)?;
        if payload.is_empty() {
            return Ok(0);
        }

        if keyframe {
            state.h264_keyframe_due = false;
            state.since_keyframe = 0;
        } else {
            state.since_keyframe = state.since_keyframe.saturating_add(1);
        }

        let seq = self.sequence.fetch_add(1, Ordering::Relaxed) as u64;
        let cursor = self.cursor_in(width, height);
        let header = serde_json::to_vec(&VideoHeader {
            kind: "video",
            width,
            height,
            seq,
            cursor,
            keyframe,
        })
        .unwrap_or_else(|_| b"{\"type\":\"video\"}".to_vec());

        let mut buffer = Vec::with_capacity(4 + header.len() + payload.len());
        buffer.extend_from_slice(&(header.len() as u32).to_le_bytes());
        buffer.extend_from_slice(&header);
        buffer.extend_from_slice(&payload);
        let _ = self.frames.send(Arc::new(Message::Binary(buffer.into())));
        Ok(1)
    }

    fn send_tiles(
        &self,
        frame: &[u8],
        width: u32,
        height: u32,
        force_all: bool,
        previous: &mut [u8],
    ) -> Result<usize, String> {
        let settings = self.settings_now();
        let updates =
            encoder::diff_and_encode(frame, width, height, previous, force_all, settings.encode);
        if updates.is_empty() {
            return Ok(0);
        }
        // One message per frame: a header, the tile count, then each tile's
        // geometry and JPEG. Lengths are fixed-width so the client can walk the
        // buffer without a parser.
        let _ = self.frames.send(Arc::new(Message::Binary(
            self.pack(width, height, &updates).into(),
        )));
        Ok(updates.len())
    }

    /// The whole screen, for a client that has just connected.
    ///
    /// The shared stream only carries what changed since the previous frame, so
    /// a client that joins mid-stream would be handed the differences against a
    /// picture it never received — which on screen is a half-drawn, or blank,
    /// display. A newcomer therefore gets one complete frame first, and the
    /// diffs make sense from there.
    fn full_frame(&self) -> Result<Message, String> {
        let (frame, width, height) = {
            let mut guard = self.screen.lock().unwrap_or_else(|e| e.into_inner());
            let screen = guard.as_mut().ok_or("display is not open")?;
            let captured = screen.frame().map_err(|e| e.to_string())?;
            (captured.pixels, captured.width, captured.height)
        };
        let settings = self.settings_now();
        let updates = encoder::diff_and_encode(
            &frame,
            width,
            height,
            &mut vec![0u8; frame.len()],
            true,
            settings.encode,
        );
        Ok(Message::Binary(self.pack(width, height, &updates).into()))
    }

    /// Packs tiles into one message: a header, a count, then each tile.
    /// Where the pointer is, in the pixels of a frame of this size.
    ///
    /// The pointer is reported in the display's own pixels; a frame has been
    /// scaled to the size the client asked for, so it is scaled the same way.
    /// Without this the arrow lands somewhere the pointer never was on any
    /// display that is not exactly the capture size.
    fn cursor_in(&self, width: u32, height: u32) -> Option<(i32, i32)> {
        // Read through the input handle, not the capture one. The capture handle
        // is held for the whole of a grab, so asking it where the pointer is on
        // every frame made the frame wait for the previous frame.
        let guard = self.input.lock().unwrap_or_else(|e| e.into_inner());
        let input = &guard.as_ref()?.events;
        let (x, y) = input.pointer_position()?;
        let (full_w, full_h) = input.display_size();
        if full_w == 0 || full_h == 0 {
            return Some((x, y));
        }
        let scale_x = width as f64 / full_w as f64;
        let scale_y = height as f64 / full_h as f64;
        Some((
            (x as f64 * scale_x).round() as i32,
            (y as f64 * scale_y).round() as i32,
        ))
    }

    /// The pointer's cursor at the machine, if it can be read at all.
    fn cursor_now(&self) -> Option<cursor::Now> {
        // Read through the input handle for the same reason the position is: the
        // capture handle is held for the whole of a grab, and a cursor is not
        // worth waiting thirteen milliseconds for.
        let guard = self.input.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref()?.events.cursor_shape()
    }

    /// Tells the clients when the pointer's cursor changes.
    ///
    /// A pointer over a link is a hand, over text an I-beam, over something
    /// loading a watch — the phone has no pointer of its own to learn that from,
    /// so the cursor itself is sent: its bitmap, its hot spot and its size. It is
    /// polled on a slow clock and sent on a change of serial, so a resting finger
    /// costs one message, not eight a second.
    fn announce_cursor(&self, state: &mut FrameState) {
        let now = std::time::Instant::now();
        if let Some(at) = state.cursor_checked {
            if now.duration_since(at).as_millis() < CURSOR_POLL_MS {
                return;
            }
        }
        state.cursor_checked = Some(now);
        let Some(cursor) = self.cursor_now() else {
            return;
        };
        if state.cursor_serial == Some(cursor.serial) {
            return;
        }
        state.cursor_serial = Some(cursor.serial);
        // The shape and its place travel together. A client that draws the shape
        // at a place of its own making puts an I-beam over a tab strip: the shape
        // is the machine's, the place was the client's, and the two were read at
        // different moments.
        let at = self.cursor_in(state.frame_width, state.frame_height);
        let message = cursor_message(&cursor, at);
        let _ = self
            .frames
            .send(Arc::new(Message::Text(message.to_string().into())));
    }

    fn pack(&self, width: u32, height: u32, updates: &[encoder::TileUpdate]) -> Vec<u8> {
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed) as u64;
        // The pointer is reported in the display's own pixels; the frame has
        // been scaled to the size the client asked for, so it is scaled the same
        // way. Without this the arrow lands somewhere the pointer never was on
        // any display that is not exactly the capture size.
        let cursor = self.cursor_in(width, height);
        let mut buffer =
            Vec::with_capacity(64 + updates.iter().map(|t| t.jpeg.len() + 16).sum::<usize>());
        let header = serde_json::to_vec(&FrameHeader {
            kind: "frame",
            width,
            height,
            tile: self.tile(),
            seq,
            cursor,
        })
        .unwrap_or_else(|_| b"{\"type\":\"frame\"}".to_vec());
        buffer.extend_from_slice(&(header.len() as u32).to_le_bytes());
        buffer.extend_from_slice(&header);
        buffer.extend_from_slice(&(updates.len() as u32).to_le_bytes());
        for update in updates {
            buffer.extend_from_slice(&(update.col as u16).to_le_bytes());
            buffer.extend_from_slice(&(update.row as u16).to_le_bytes());
            buffer.extend_from_slice(&(update.width as u16).to_le_bytes());
            buffer.extend_from_slice(&(update.height as u16).to_le_bytes());
            buffer.extend_from_slice(&(update.jpeg.len() as u32).to_le_bytes());
            buffer.extend_from_slice(&update.jpeg);
        }
        buffer
    }

    /// Applies one client message to the display.
    fn apply(&self, viewer: u64, message: ClientMessage) {
        if matches!(message, ClientMessage::Settings { .. }) {
            self.update(&message);
            return;
        }
        // A keyframe request touches no display: it asks the loop to send a
        // frame that stands on its own, and the loop answers it.
        if matches!(message, ClientMessage::RequestKeyframe) {
            self.keyframe_wanted.store(true, Ordering::SeqCst);
            return;
        }
        // The size the client's coordinates are in, read from the input handle
        // so a grab already in progress cannot hold this event up.
        let (captured_w, captured_h) = match self.input.lock() {
            Ok(guard) => match guard.as_ref() {
                Some(input) => input.events.display_size(),
                None => (0, 0),
            },
            Err(_) => (0, 0),
        };
        if captured_w == 0 || captured_h == 0 {
            tracing::warn!("screen input dropped: no display");
            return;
        }
        let settings = self.settings_now();
        let scale_x = if settings.width == 0 {
            1.0
        } else {
            captured_w as f64 / settings.width as f64
        };
        let scale_y = if settings.height == 0 {
            1.0
        } else {
            captured_h as f64 / settings.height as f64
        };
        let to_x = |x: i32| (x as f64 * scale_x).round() as i32;
        let to_y = |y: i32| (y as f64 * scale_y).round() as i32;

        // A drag is the one message that takes time, because it walks the
        // pointer so hover states and drop targets see it pass over them.
        // Sleeping here would hold the socket task and stall every later event
        // behind it, so it gets a thread of its own and returns at once.
        if let ClientMessage::Drag {
            from_x,
            from_y,
            to_x: dest_x,
            to_y: dest_y,
            button,
            duration_ms,
        } = message
        {
            let input = Arc::clone(&self.input);
            let button = button_from(&button);
            let steps = (duration_ms / 16).clamp(1, 60);
            let (sx, sy) = (to_x(from_x), to_y(from_y));
            let (dx, dy) = (to_x(dest_x), to_y(dest_y));
            let planned: Vec<(i32, i32)> = (1..=steps)
                .map(|step| {
                    let ratio = step as f64 / steps as f64;
                    (
                        sx + ((dx - sx) as f64 * ratio).round() as i32,
                        sy + ((dy - sy) as f64 * ratio).round() as i32,
                    )
                })
                .collect();
            // Off the async runtime entirely: a blocking walk belongs on a
            // blocking thread, not one of the few that serve every socket.
            tokio::task::spawn_blocking(move || {
                let mut guard = input.lock().unwrap_or_else(|e| e.into_inner());
                let Some(input) = guard.as_mut() else { return };
                input.events.move_pointer(sx, sy);
                input.button(viewer, button, true);
                for (x, y) in planned {
                    input.events.move_pointer(x, y);
                    std::thread::sleep(Duration::from_millis(16));
                }
                input.button(viewer, button, false);
            });
            return;
        }

        let mut guard = self.input.lock().unwrap_or_else(|e| e.into_inner());
        let Some(input) = guard.as_mut() else { return };
        match message {
            ClientMessage::Move { x, y } => input.events.move_pointer(to_x(x), to_y(y)),
            ClientMessage::Down { x, y, button } => {
                input.events.move_pointer(to_x(x), to_y(y));
                input.button(viewer, button_from(&button), true);
            }
            ClientMessage::Up { x, y, button } => {
                input.events.move_pointer(to_x(x), to_y(y));
                input.button(viewer, button_from(&button), false);
            }
            ClientMessage::Wheel { x, y, delta, axis } => {
                input.events.move_pointer(to_x(x), to_y(y));
                let button = match (axis, delta > 0) {
                    (Scroll::Vertical, true) => Button::WheelDown,
                    (Scroll::Vertical, false) => Button::WheelUp,
                    (Scroll::Horizontal, true) => Button::WheelRight,
                    (Scroll::Horizontal, false) => Button::WheelLeft,
                };
                for _ in 0..delta.unsigned_abs().min(10) {
                    input.events.button(button, true);
                    input.events.button(button, false);
                }
            }
            ClientMessage::Key { keysym, mods } => input.events.key(&keysym, &mods),
            // A screen of text is not a keystroke race: the whole string is
            // typed here, one character at a time, and a character the keymap
            // cannot name is dropped rather than guessed at.
            ClientMessage::Text { text } => input.events.type_text(&text),
            ClientMessage::Drag { .. } => unreachable!("handled above, on its own thread"),
            // Nothing to do to the display; the loop picks the request up.
            ClientMessage::Settings { .. } | ClientMessage::RequestKeyframe => {}
        }
    }
}

/// The screen socket, and the one endpoint that says whether it will work.
pub fn router(hub: Arc<ScreenHub>) -> Router {
    Router::new()
        .route("/api/screen", get(socket))
        .route("/api/screen/info", get(info))
        .route("/api/screen/ticket", axum::routing::post(ticket))
        .with_state(hub)
}

/// Issues a ticket for a socket dial. A WebSocket upgrade cannot carry a header
/// from the clients this serves, so the signed-in request happens here and the
/// dial carries only the ticket.
async fn ticket(State(hub): State<Arc<ScreenHub>>, headers: axum::http::HeaderMap) -> Response {
    if !aixodia_wsock::bearer_ok(&headers, &hub.token) {
        return (axum::http::StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    let (ticket, expires_at) = hub.tickets.issue();
    axum::Json(serde_json::json!({ "ticket": ticket, "expires_at": expires_at })).into_response()
}

#[derive(Serialize)]
struct Info {
    available: bool,
    width: u32,
    height: u32,
    fps: u32,
    tile: u32,
    quality: u8,
    shm: bool,
    /// Why the screen cannot be shown, when it cannot.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// Answers whether this machine has a display the app can look at, without
/// opening a socket. The app asks once so it can hide the feature instead of
/// showing a screen that will never fill.
async fn info(State(hub): State<Arc<ScreenHub>>) -> axum::Json<Info> {
    let settings = hub.settings_now();
    match hub.ensure_screen() {
        Ok(()) => {
            let (width, height, shm) = hub.describe();
            axum::Json(Info {
                available: true,
                width,
                height,
                fps: settings.fps,
                tile: settings.encode.tile,
                quality: settings.encode.quality,
                shm,
                reason: None,
            })
        }
        Err(reason) => axum::Json(Info {
            available: false,
            width: settings.width,
            height: settings.height,
            fps: settings.fps,
            tile: settings.encode.tile,
            quality: settings.encode.quality,
            shm: false,
            reason: Some(reason),
        }),
    }
}

async fn socket(
    ws: WebSocketUpgrade,
    State(hub): State<Arc<ScreenHub>>,
    request: axum::extract::Request,
) -> Response {
    // Either a bearer (a browser or the CLI) or the single-use ticket the app
    // fetched a moment ago. The middleware in front of this has already let a
    // ticket-bearing dial through, so this is where it is actually spent.
    if !hub.tickets.admits(&request, &hub.token) {
        return (axum::http::StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    // The size and rate a client asks for on the dial. The app puts them in the
    // query string, and until now nothing read them: choosing a lower quality
    // changed the client's request and not the stream, so a phone on a bad link
    // kept receiving full-rate frames. They are applied through the same clamped
    // path a Settings message takes, so a value out of range cannot resize the
    // capture to something absurd.
    let query = request.uri().query().unwrap_or_default();
    let asked = ClientMessage::Settings {
        width: query_param(query, "width"),
        height: query_param(query, "height"),
        fps: query_param(query, "fps"),
        tile: query_param(query, "tile"),
        quality: query_param::<u32>(query, "quality").map(|v| v as u8),
        codec: query_param(query, "codec"),
    };
    hub.update(&asked);
    ws.on_upgrade(move |socket| connection(socket, hub))
}

/// The cursor, as a viewer reads it: its pixels, its hot spot, and what it says
/// about the thing under the pointer.
///
/// One builder for both the first message of a connection and every change
/// afterwards, so a viewer can never be told two different things about the
/// same shape.
fn cursor_message(cursor: &cursor::Now, at: Option<(i32, i32)>) -> serde_json::Value {
    serde_json::json!({
        "type": "cursor",
        "width": cursor.width,
        "height": cursor.height,
        "hot_x": cursor.hot_x,
        "hot_y": cursor.hot_y,
        // Where the pointer was when this shape was read, in the picture's own
        // pixels. Without it the shape is an answer with no question.
        "x": at.map(|(x, _)| x),
        "y": at.map(|(_, y)| y),
        // Whether a tap here lands in something text can be typed into, which
        // is what brings a phone's keyboard up — and puts it away again.
        "role": cursor.role().as_str(),
        "rgba": base64::engine::general_purpose::STANDARD.encode(&cursor.rgba),
    })
}

/// One query parameter, or `None` when it is missing or cannot be parsed.
fn query_param<T: std::str::FromStr>(query: &str, name: &str) -> Option<T> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| value.parse().ok())
}

async fn connection(mut socket: WebSocket, hub: Arc<ScreenHub>) {
    if let Err(reason) = hub.ensure_screen() {
        // Nothing to show. Say why once and stop, rather than streaming a black
        // rectangle the client cannot tell from a broken socket.
        let message = serde_json::json!({ "type": "error", "reason": reason });
        let _ = socket.send(Message::Text(message.to_string().into())).await;
        return;
    }

    let (width, height, shm) = hub.describe();
    let settings = hub.settings_now();
    let hello = Hello {
        kind: "hello",
        width,
        height,
        fps: settings.fps,
        tile: settings.encode.tile,
        quality: settings.encode.quality,
        shm,
        codec: settings.codec.as_str(),
    };
    if socket
        .send(Message::Text(
            serde_json::to_string(&hello).unwrap_or_default().into(),
        ))
        .await
        .is_err()
    {
        return;
    }

    // The pointer's cursor, before the picture: a newcomer would otherwise show
    // an arrow until the cursor happened to change, and a hand over a link can
    // stand still for a minute.
    if let Some(cursor) = hub.cursor_now() {
        // The greeting's width and height are the picture this client is about to
        // be shown, so the shape arrives with a place in those same pixels.
        let message = cursor_message(&cursor, hub.cursor_in(width, height));
        if socket
            .send(Message::Text(message.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }

    // Input is read by a task of its own, not by the loop that sends pictures.
    //
    // One loop served both at first, and the pointer then arrived at the speed
    // the pictures left: measured from the phone, a 200-pixel drag went on
    // moving the desktop's pointer for five seconds after the finger had left,
    // because sixty small messages sat behind a few hundred kilobytes of frames
    // in the same task. A mouse cannot be slower than the picture it moves on.
    let (mut sink, mut source) = socket.split();
    let viewer = ViewerInput {
        hub: Arc::clone(&hub),
        id: hub.next_viewer_id.fetch_add(1, Ordering::Relaxed),
    };
    let mut input_task = tokio::spawn(async move {
        while let Some(message) = source.next().await {
            let Ok(message) = message else { break };
            match message {
                Message::Text(text) => match serde_json::from_str::<ClientMessage>(&text) {
                    Ok(parsed) => viewer.hub.apply(viewer.id, parsed),
                    Err(err) => tracing::debug!(%err, "screen: unreadable input"),
                },
                Message::Binary(_) => {}
                Message::Close(_) => break,
                // Ping and pong are answered by the transport.
                _ => {}
            }
        }
    });

    // Subscribe before the first frame, not after it.
    //
    // The capture loop publishes a diff against the previous frame and moves its
    // baseline on in the same step. A diff published between the full frame and
    // the subscribe would never reach this client, while the loop had already
    // moved on — so that tile stayed stale until it happened to change again,
    // which is a ghost of an old window on the phone. Joined first, every diff
    // is either in this receiver or already covered by the full frame that
    // follows it.
    let mut frames = hub.frames.subscribe();

    // The whole screen once: everything after this is a diff, and a diff means
    // nothing to a client with no picture yet.
    //
    // In video mode there is nothing to send: a tile frame is not a frame that
    // client can read, and the encoder's next keyframe carries the whole picture
    // anyway. Sending one would hand it a message it must throw away.
    if settings.codec == Codec::Jpeg {
        if let Ok(first) = hub.full_frame() {
            if sink.send(first).await.is_err() {
                input_task.abort();
                return;
            }
        }
    } else {
        // A video viewer that joins mid-stream has nothing to predict from, so
        // the next access unit is forced to stand on its own. This is what makes
        // a second viewer see a picture instead of waiting for a keyframe the
        // encoder had no reason to send.
        hub.keyframe_wanted.store(true, Ordering::SeqCst);
    }

    // The loop runs while anybody is watching and stops when the last viewer
    // goes, so an idle engine is not encoding a screen nobody sees. Counting
    // viewers rather than letting the first connection own the loop is what
    // keeps it alive for the others when that first connection leaves.
    let start_capture = hub.viewers.lock().unwrap_or_else(|e| e.into_inner()).join();
    if start_capture {
        let capture_hub = Arc::clone(&hub);
        tokio::task::spawn_blocking(move || run_capture(capture_hub));
    }

    loop {
        tokio::select! {
            _ = &mut input_task => break,
            // Frames to the client.
            frame = frames.recv() => {
                match frame {
                    Ok(message) => {
                        if sink.send((*message).clone()).await.is_err() {
                            break;
                        }
                    }
                    // Drop the backlog and let the capture loop send a whole
                    // frame in whichever codec it is currently publishing.
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "screen: client lagged, requesting a whole frame");
                        frames = frames.resubscribe();
                        hub.keyframe_wanted.store(true, Ordering::SeqCst);
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    input_task.abort();
    hub.viewers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .leave();
}

/// The capture loop: one frame every `1000 / fps` milliseconds while at least
/// one client is connected.
fn run_capture(hub: Arc<ScreenHub>) {
    let mut state = FrameState::new();
    loop {
        let watched = hub
            .viewers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .should_capture();
        if !watched {
            break;
        }
        let settings = hub.settings_now();
        let period = Duration::from_millis((1000 / settings.fps.max(1) as u64).max(1));
        let started = std::time::Instant::now();

        hub.announce_cursor(&mut state);

        if let Err(err) = hub.publish(&mut state) {
            // The display went away (the machine's session ended). Stop
            // rather than spinning on a dead handle.
            tracing::warn!(%err, "screen capture stopped");
            hub.viewers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .running = false;
            break;
        }

        let spent = started.elapsed();
        if spent < period {
            std::thread::sleep(period - spent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_shape_says_where_it_was_read() {
        // The phone drew an I-beam over a tab strip because the shape arrived
        // without the place it belonged to, and the client put it wherever its
        // own arrow happened to be. The two numbers are what stop that.
        let shape = cursor::Now {
            serial: 7,
            width: 9,
            height: 16,
            hot_x: 4,
            hot_y: 8,
            rgba: vec![0; 9 * 16 * 4],
        };
        let message = cursor_message(&shape, Some((120, 40)));
        assert_eq!(message["x"], serde_json::json!(120));
        assert_eq!(message["y"], serde_json::json!(40));
        // An unreadable pointer is not a place of zero zero: a client that read
        // that would draw every cursor in the corner.
        let unknown = cursor_message(&shape, None);
        assert!(unknown["x"].is_null());
        assert!(unknown["y"].is_null());
    }

    #[test]
    fn a_wheel_notch_says_which_way_it_turns() {
        // Two fingers moving sideways must arrive as a horizontal notch: X
        // reports it on buttons 6 and 7, and a vertical button there would
        // scroll the wrong list.
        let sideways: ClientMessage =
            serde_json::from_str(r#"{"type":"wheel","x":1,"y":2,"delta":-1,"axis":"horizontal"}"#)
                .expect("a horizontal notch parses");
        match sideways {
            ClientMessage::Wheel { axis, delta, .. } => {
                assert_eq!(axis, Scroll::Horizontal);
                assert_eq!(delta, -1);
            }
            other => panic!("expected a wheel message, got {other:?}"),
        }
    }

    #[test]
    fn a_wheel_notch_without_an_axis_is_vertical() {
        // An older client sends no axis at all, and must keep scrolling pages.
        let plain: ClientMessage =
            serde_json::from_str(r#"{"type":"wheel","x":1,"y":2,"delta":3}"#)
                .expect("a plain notch parses");
        match plain {
            ClientMessage::Wheel { axis, .. } => assert_eq!(axis, Scroll::Vertical),
            other => panic!("expected a wheel message, got {other:?}"),
        }
    }

    #[test]
    fn settings_from_a_client_are_clamped_not_trusted() {
        let hub = ScreenHub::new("test-token");
        hub.update(&ClientMessage::Settings {
            codec: None,
            width: Some(99_999),
            height: Some(1),
            fps: Some(1000),
            tile: Some(4),
            quality: Some(0),
        });
        let settings = hub.settings_now();
        assert_eq!(settings.width, 3840);
        assert_eq!(settings.height, 240);
        assert_eq!(settings.fps, 60);
        assert_eq!(settings.encode.tile, 16);
        assert_eq!(settings.encode.quality, 10);
    }

    #[test]
    fn a_configured_rate_is_clamped_like_a_client_rate() {
        let hub = ScreenHub::new("test-token");
        hub.set_fps(1000);
        assert_eq!(hub.fps(), 60);
        hub.set_fps(0);
        assert_eq!(hub.fps(), 1);
        hub.set_fps(8);
        assert_eq!(hub.fps(), 8);
    }

    #[test]
    fn settings_keep_what_the_client_did_not_mention() {
        let hub = ScreenHub::new("test-token");
        hub.update(&ClientMessage::Settings {
            codec: None,
            width: None,
            height: None,
            fps: Some(30),
            tile: None,
            quality: Some(80),
        });
        let settings = hub.settings_now();
        assert_eq!(settings.fps, 30);
        assert_eq!(settings.encode.quality, 80);
        // Untouched fields keep their defaults.
        assert_eq!(settings.width, Settings::default().width);
        assert_eq!(settings.encode.tile, EncodeSettings::default().tile);
    }

    #[test]
    fn a_button_name_that_is_not_known_is_the_left_button() {
        assert_eq!(button_from("left"), Button::Left);
        assert_eq!(button_from(""), Button::Left);
        assert_eq!(button_from("nonsense"), Button::Left);
        assert_eq!(button_from("right"), Button::Right);
        assert_eq!(button_from("middle"), Button::Middle);
    }
}

#[cfg(test)]
mod loop_probe {
    //! Why does a 15 fps loop deliver two frames?
    //!
    //! The capture loop and the per-connection sender are separate pieces of
    //! code with a broadcast channel between them, and a slow or absent reader
    //! changes what the loop appears to do. This drives the encoder and a real
    //! broadcast channel with the loop's own timing, so the answer is measured
    //! rather than guessed.

    use super::*;

    #[test]
    fn a_static_screen_sends_one_frame_then_nothing() {
        let width = 128u32;
        let height = 128u32;
        let mut previous = vec![0u8; (width * height * 4) as usize];
        let mut frame = vec![0u8; (width * height * 4) as usize];
        for (index, byte) in frame.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }

        // The first tick sees an empty baseline and must send everything.
        let first = encoder::diff_and_encode(
            &frame,
            width,
            height,
            &mut previous,
            true,
            EncodeSettings::default(),
        );
        assert!(!first.is_empty(), "the first frame establishes the picture");

        // Every tick after it must send nothing while the screen holds still.
        for tick in 0..15 {
            let again = encoder::diff_and_encode(
                &frame,
                width,
                height,
                &mut previous,
                false,
                EncodeSettings::default(),
            );
            assert!(again.is_empty(), "tick {tick} resent an unchanged screen");
        }
    }

    #[test]
    fn a_broadcast_with_no_reader_does_not_stop_the_loop() {
        // The loop sends into a channel that nobody may be reading. Sending must
        // stay cheap and must not block, or the capture stalls and the whole
        // picture goes stale with it.
        let (frames, _) = broadcast::channel::<u32>(8);
        let started = std::time::Instant::now();
        for tick in 0..200u32 {
            let _ = frames.send(tick);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "200 sends took {:?}, which would stall the capture loop",
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod viewer_lifetime {
    //! How long the capture loop lives.
    //!
    //! This is the bug that made the app show a still picture: the loop was
    //! started by whichever client connected first and stopped when that client
    //! left, even while others were still watching. Counting viewers is the fix,
    //! and these hold it in place.

    use super::*;

    #[test]
    fn one_viewer_keeps_the_capture_running() {
        let mut viewers = CaptureViewers::default();
        viewers.join();
        assert!(viewers.should_capture());
    }

    #[test]
    fn no_viewers_stops_the_capture() {
        let mut viewers = CaptureViewers::default();
        viewers.join();
        viewers.leave();
        assert!(
            !viewers.should_capture(),
            "an engine nobody watches must not encode"
        );
    }

    #[test]
    fn a_second_viewer_does_not_stop_the_first() {
        // The count is what decides. Two viewers are two viewers whatever order
        // they arrived in, and the one that leaves first must not take the
        // loop away from the one that stays.
        let mut viewers = CaptureViewers::default();
        assert_eq!(viewers.count, 0);
        viewers.join(); // first client
        viewers.join(); // second client
        assert!(viewers.should_capture());

        // The first client leaves; the second is still watching.
        viewers.leave();
        assert_eq!(viewers.count, 1);
        assert!(
            viewers.should_capture(),
            "the loop must keep running for the client that stayed"
        );

        // And when the last one leaves, it stops.
        viewers.leave();
        assert_eq!(viewers.count, 0);
        assert!(!viewers.should_capture());
    }

    #[test]
    fn only_the_first_viewer_starts_the_loop() {
        let mut viewers = CaptureViewers::default();
        assert!(viewers.join(), "the first viewer starts the loop");
        assert!(!viewers.join(), "a later viewer reuses the same loop");
        viewers.leave();
        viewers.leave();
        assert!(!viewers.join(), "a quick reopen reuses the loop too");
        viewers.leave();
        assert!(!viewers.should_capture());
        assert!(
            viewers.join(),
            "the next viewer starts a loop after it stopped"
        );
    }
}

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

#[cfg(test)]
mod text_input {
    //! What a client's text message means.

    use super::*;

    #[test]
    fn a_text_message_arrives_whole() {
        let parsed: ClientMessage =
            serde_json::from_str(r#"{"type":"text","text":"hello"}"#).expect("a text message");
        match parsed {
            ClientMessage::Text { text } => assert_eq!(text, "hello"),
            _ => panic!("expected a text message"),
        }
    }

    #[test]
    fn text_in_another_language_is_carried_intact() {
        // The point of the message: a phone can type what the machine's own
        // keyboard cannot produce, and nothing is lost on the way.
        let thai = "สวัสดี ๑๒๓ 🎉";
        let message = format!(
            r#"{{"type":"text","text":{}}}"#,
            serde_json::to_string(thai).unwrap()
        );
        let parsed: ClientMessage = serde_json::from_str(&message).expect("thai text");
        match parsed {
            ClientMessage::Text { text } => assert_eq!(text, thai),
            _ => panic!("expected a text message"),
        }
    }

    #[test]
    fn an_empty_text_message_is_harmless() {
        let parsed: ClientMessage =
            serde_json::from_str(r#"{"type":"text","text":""}"#).expect("empty text");
        match parsed {
            ClientMessage::Text { text } => assert!(text.is_empty()),
            _ => panic!("expected a text message"),
        }
    }
}
