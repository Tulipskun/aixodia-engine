//! The hub: settings, the shared capture state, and applying client input.

use super::*;

/// What the capture loop carries between frames.
///
/// The codecs need different things: the tile path a baseline to diff against,
/// the video path an encoder. Both live here so the loop owns them and they are
/// dropped when the capture stops.
pub(crate) struct FrameState {
    /// The previous frame, for the tile path.
    pub(crate) previous: Vec<u8>,
    /// The encoder, for the video path.
    pub(crate) h264: Option<H264Encoder>,
    /// True when the next video frame must be decodable on its own.
    pub(crate) h264_keyframe_due: bool,
    /// The serial of the cursor already announced to the clients.
    ///
    /// X hands back the whole cursor every read; the serial is what says it is
    /// still the same object. Only a change is worth a message: a link under a
    /// resting finger would otherwise repeat its bitmap eight times a second for
    /// as long as it was hovered.
    pub(crate) cursor_serial: Option<u64>,
    /// When the shape was last looked at.
    pub(crate) cursor_checked: Option<std::time::Instant>,
    /// Size of the last frame, so a size change invalidates the tile baseline.
    pub(crate) frame_width: u32,
    pub(crate) frame_height: u32,
    /// Frames encoded since the last keyframe.
    ///
    /// A client that joins mid-stream has no earlier frame to predict from, and
    /// a client that dropped one has the same problem, so a keyframe has to
    /// arrive on a clock of its own rather than only when asked. Without this a
    /// viewer waited for the next change big enough to force one.
    pub(crate) since_keyframe: u32,
}

impl FrameState {
    pub(crate) fn new() -> Self {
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
pub(crate) struct CaptureViewers {
    pub(crate) count: usize,
    pub(crate) running: bool,
}

impl CaptureViewers {
    pub(crate) fn join(&mut self) -> bool {
        self.count += 1;
        let start_capture = !self.running;
        self.running = true;
        start_capture
    }

    pub(crate) fn leave(&mut self) {
        self.count -= 1;
    }

    pub(crate) fn should_capture(&mut self) -> bool {
        if self.count == 0 {
            self.running = false;
        }
        self.running
    }
}

/// One video frame as it crosses the socket.
#[derive(Serialize)]
pub(crate) struct VideoHeader {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cursor: Option<(i32, i32)>,
    /// True when this frame stands on its own, so a client may start here.
    pub(crate) keyframe: bool,
}

/// One frame as it crosses the socket: the tiles that changed, in one message.
#[derive(Serialize)]
pub(crate) struct FrameHeader {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Monotonic counter, so a client can notice a frame it never saw.
    pub(crate) seq: u64,
    /// The grid the tiles sit on, in picture pixels.
    ///
    /// A tile at the right or bottom edge is clipped to what is left of the
    /// picture, so its bitmap is smaller than the grid cell it belongs to.
    /// Placing it by its bitmap size would pull it toward the origin and leave a
    /// gap at the edge, so the grid size travels with every frame rather than
    /// being remembered from connect: `settings` can change it mid-stream.
    pub(crate) tile: u32,
    /// Where the machine's pointer is, so the client can draw it. The pointer
    /// is not part of the captured pixels — X takes it out of the framebuffer —
    /// so a client that wants to show it has to be told where it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cursor: Option<(i32, i32)>,
}

/// What the client is told when it connects.
#[derive(Serialize)]
pub(crate) struct Hello {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: u32,
    pub(crate) tile: u32,
    pub(crate) quality: u8,
    /// True when the capture path is the fast one, so a client can show it.
    pub(crate) shm: bool,
    /// Which compression the frames will use, so a client can pick a decoder
    /// before the first frame arrives rather than guessing from its shape.
    pub(crate) codec: &'static str,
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
pub(crate) enum ClientMessage {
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
    /// New encoder settings and the requested size if the pane has yet to open.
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

pub(crate) fn button_from(name: &str) -> Button {
    match name {
        "right" => Button::Right,
        "middle" => Button::Middle,
        _ => Button::Left,
    }
}

pub(crate) struct ScreenInput {
    pub(crate) events: Events,
    /// The viewer that last pressed each button on the shared pointer.
    pub(crate) button_owners: HashMap<Button, u64>,
}

impl ScreenInput {
    pub(crate) fn new(pane: crate::pane::Backend) -> Self {
        Self {
            events: Events::new(pane),
            button_owners: HashMap::new(),
        }
    }

    pub(crate) fn button(&mut self, viewer: u64, button: Button, pressed: bool) {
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

    pub(crate) fn release_buttons(&mut self, viewer: u64) {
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
pub(crate) struct ViewerInput {
    pub(crate) hub: Arc<ScreenHub>,
    pub(crate) id: u64,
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
    pub(crate) token: String,
    pub(crate) tickets: aixodia_wsock::Tickets,
    pub(crate) settings: Mutex<Settings>,
    pub(crate) screen: Mutex<Option<crate::pane::Backend>>,
    /// A separate connection, used only for input.
    ///
    /// Never held while a frame is being read, which is the whole point: an
    /// event that had to wait behind a grab arrived in jerks.
    pub(crate) input: Arc<Mutex<Option<ScreenInput>>>,
    pub(crate) next_viewer_id: AtomicU64,
    /// How many clients are watching.
    ///
    /// The capture loop must run exactly while somebody is looking and stop
    /// when nobody is, and a plain true/false flag cannot say that. It was
    /// false whenever the connection that happened to start the loop left —
    /// even with other clients still connected — which stopped the capture for
    /// everybody and left those clients with a frozen picture after two frames.
    pub(crate) viewers: Mutex<CaptureViewers>,
    /// Set when a client asks for a frame it can start from. The loop clears it
    /// after honouring it, so a request costs one keyframe however many clients
    /// made it at once.
    pub(crate) keyframe_wanted: AtomicBool,
    /// Broadcast so every connected client sees the same frame.
    pub(crate) frames: broadcast::Sender<Arc<Message>>,
    pub(crate) sequence: AtomicU32,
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
    pub(crate) fn describe(&self) -> (u32, u32, bool) {
        let settings = *self.settings.lock().unwrap_or_else(|e| e.into_inner());
        let screen = self.screen.lock().unwrap_or_else(|e| e.into_inner());
        match screen.as_ref() {
            Some(s) => (s.width(), s.height(), s.using_shm()),
            None => (settings.width, settings.height, false),
        }
    }

    /// The grid the tiles sit on, as the encoder is using it now.
    pub(crate) fn tile(&self) -> u32 {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .encode
            .tile
    }

    /// Applies a client's request, keeping what it did not mention.
    pub(crate) fn update(&self, message: &ClientMessage) {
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
    }

    /// The current settings, for the capture loop.
    pub(crate) fn settings_now(&self) -> Settings {
        *self.settings.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens the pane if it is not open yet, at the current settings.
    pub(crate) fn ensure_screen(&self) -> Result<(), String> {
        self.open_compositor()
    }

    /// Opens the compositor, and gives the input handle the same pane so a
    /// finger goes where the picture came from.
    pub(crate) fn open_compositor(&self) -> Result<(), String> {
        let pane = {
            let mut guard = self.screen.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some(pane) => pane.clone(),
                None => {
                    let settings = self.settings_now();
                    let pane =
                        pane::open(settings.width, settings.height).map(|panes| panes.source)?;
                    *guard = Some(pane.clone());
                    pane
                }
            }
        };
        // A client started by the engine finds the compositor through these two
        // variables, and nobody else's display through them.
        if let Some(dir) = pane.wayland_dir() {
            std::env::set_var("XDG_RUNTIME_DIR", dir);
        } else if let Some(display) = pane.x11_display() {
            std::env::set_var("DISPLAY", display);
        }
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
    pub(crate) fn publish(&self, state: &mut FrameState) -> Result<usize, String> {
        // The screen lock is held only while the pixels are read; encoding and
        // sending happen without it so a slow client cannot stall the capture.
        let (frame, width, height) = {
            let guard = self.screen.lock().unwrap_or_else(|e| e.into_inner());
            let screen = guard.as_ref().ok_or("display is not open")?;
            let frame = screen.frame().map_err(|e| e.to_string())?;
            (frame.pixels, frame.width, frame.height)
        };
        self.publish_frame(&frame, width, height, state)
    }

    pub(crate) fn publish_frame(
        &self,
        frame: &[u8],
        width: u32,
        height: u32,
        state: &mut FrameState,
    ) -> Result<usize, String> {
        let keyframe_wanted = self.keyframe_wanted.swap(false, Ordering::SeqCst);
        let resized = (state.frame_width, state.frame_height) != (width, height);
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
    pub(crate) fn send_h264(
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
        let cursor = self.cursor_position();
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

    pub(crate) fn send_tiles(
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
    pub(crate) fn full_frame(&self) -> Result<Message, String> {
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

    /// The pointer uses the compositor's pixels, just like the encoded frame.
    pub(crate) fn cursor_position(&self) -> Option<(i32, i32)> {
        let guard = self.input.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref()?.events.pointer_position()
    }

    /// The pointer's cursor at the machine, if it can be read at all.
    pub(crate) fn cursor_now(&self) -> Option<cursor::Now> {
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
    pub(crate) fn announce_cursor(&self, state: &mut FrameState) {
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
        let at = self.cursor_position();
        let message = cursor_message(&cursor, at);
        let _ = self
            .frames
            .send(Arc::new(Message::Text(message.to_string().into())));
    }

    /// Packs tiles into one message: a header, a count, then each tile.
    pub(crate) fn pack(&self, width: u32, height: u32, updates: &[encoder::TileUpdate]) -> Vec<u8> {
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed) as u64;
        let cursor = self.cursor_position();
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
    pub(crate) fn apply(&self, viewer: u64, message: ClientMessage) {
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
        // Viewers send coordinates from the actual frames. An existing pane
        // keeps its size when a viewer requests different dimensions.
        // A drag is the one message that takes time, because it walks the
        // pointer so hover states and drop targets see it pass over them.
        // Sleeping here would hold the socket task and stall every later event
        // behind it, so it gets a thread of its own and returns at once.
        if let ClientMessage::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            button,
            duration_ms,
        } = message
        {
            let input = Arc::clone(&self.input);
            let button = button_from(&button);
            let steps = (duration_ms / 16).clamp(1, 60);
            let dx = f64::from(to_x) - f64::from(from_x);
            let dy = f64::from(to_y) - f64::from(from_y);
            let planned: Vec<(i32, i32)> = (1..=steps)
                .map(|step| {
                    let ratio = step as f64 / steps as f64;
                    (
                        (f64::from(from_x) + (dx * ratio).round()) as i32,
                        (f64::from(from_y) + (dy * ratio).round()) as i32,
                    )
                })
                .collect();
            // Off the async runtime entirely: a blocking walk belongs on a
            // blocking thread, not one of the few that serve every socket.
            tokio::task::spawn_blocking(move || {
                let mut guard = input.lock().unwrap_or_else(|e| e.into_inner());
                let Some(input) = guard.as_mut() else { return };
                input.events.move_pointer(from_x, from_y);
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
        let Some(input) = guard.as_mut() else {
            tracing::warn!("screen input dropped: no display");
            return;
        };
        match message {
            ClientMessage::Move { x, y } => input.events.move_pointer(x, y),
            ClientMessage::Down { x, y, button } => {
                input.events.move_pointer(x, y);
                input.button(viewer, button_from(&button), true);
            }
            ClientMessage::Up { x, y, button } => {
                input.events.move_pointer(x, y);
                input.button(viewer, button_from(&button), false);
            }
            ClientMessage::Wheel { x, y, delta, axis } => {
                input.events.move_pointer(x, y);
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
            ClientMessage::Text { text } => {
                // Bounded: a pasted megabyte is one lock-held typing marathon
                // for every other viewer.
                let bounded: String = text.chars().take(4096).collect();
                input.events.type_text(&bounded)
            }
            // Handled above on its own thread; reaching here is impossible by
            // construction, and a no-op beats an abort if that drifts.
            ClientMessage::Drag { .. } => {}
            // Nothing to do to the display; the loop picks the request up.
            ClientMessage::Settings { .. } | ClientMessage::RequestKeyframe => {}
        }
    }
}

#[cfg(test)]
mod text_input {
    //! What a client's text message means.

    use super::*;

    #[test]
    pub(crate) fn a_text_message_arrives_whole() {
        let parsed: ClientMessage =
            serde_json::from_str(r#"{"type":"text","text":"hello"}"#).expect("a text message");
        match parsed {
            ClientMessage::Text { text } => assert_eq!(text, "hello"),
            _ => panic!("expected a text message"),
        }
    }

    #[test]
    pub(crate) fn text_in_another_language_is_carried_intact() {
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
    pub(crate) fn an_empty_text_message_is_harmless() {
        let parsed: ClientMessage =
            serde_json::from_str(r#"{"type":"text","text":""}"#).expect("empty text");
        match parsed {
            ClientMessage::Text { text } => assert!(text.is_empty()),
            _ => panic!("expected a text message"),
        }
    }
}
