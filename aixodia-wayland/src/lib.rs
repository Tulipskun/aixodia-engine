//! A Wayland compositor written from the protocol up.
//!
//! X11 is the older arrangement and it shows: a separate display server, a window
//! manager that is a second program talking to it, a client library linked into
//! every program that wants a picture, and a capture path that copies the
//! server's framebuffer back out across a socket. Wayland folds the display
//! server and the window manager into one program — the compositor — and hands
//! each client's pixels over shared memory, so the compositor owns the only copy
//! of the picture it already has to encode.
//!
//! `wlroots` would bring that with eleven shared libraries and a GPU its renderer
//! needs; this host has no `/dev/dri` at all. So the compositor is written from
//! the protocol, the way the RFB server was: this crate depends on `libc` and
//! `tracing`, and nothing in it needs a Wayland package installed.
//!
//! * `protocol` — the wire format, eight argument types and all.
//! * `sys` — the sendmsg/recvmsg that carries a file descriptor beside the bytes.
//! * `server` — connections, the message pump, and the globals on offer.
//! * `state` — the object model, what each opcode does, and compositing.
//! * `shm` — the client's shared-memory pool, mapped and blitted.
//! * `keymap` — the xkb keymap a keyboard is sent, so typing produces text.

pub mod desktop;
pub mod keymap;
pub mod protocol;
pub mod server;
pub mod shm;
pub mod state;
pub mod sys;

use std::io;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;

pub use server::{Global, GLOBALS};
pub use state::{State, Window};

/// A compositor: the socket clients connect to, and the picture they draw into.
pub struct Compositor {
    server: server::Server,
    pub state: State,
    /// What was last written to the log, so a change is logged once and an idle
    /// pane is silent.
    reported: Option<(usize, usize, bool)>,
}

impl Compositor {
    /// Binds `dir/name` and gives the output a size. Clients find it through
    /// `WAYLAND_DISPLAY=name` and `XDG_RUNTIME_DIR=dir`, which is what a
    /// launcher unsets and sets before starting a program.
    pub fn new(dir: &Path, name: &str, width: u32, height: u32) -> io::Result<Self> {
        let server = server::Server::bind(dir, name)?;
        Ok(Self {
            server,
            state: State::new(width, height),
            reported: None,
        })
    }

    pub fn path(&self) -> &Path {
        self.server.path()
    }

    /// Where a click on one of the desktop's app tiles is announced, with the
    /// app that was clicked. The tiles are drawn
    /// here; the program it opens is started by the pane that owns the display.
    pub fn set_launcher(&mut self, launcher: std::sync::mpsc::Sender<crate::desktop::App>) {
        self.state.launcher = Some(launcher);
    }

    pub fn size(&self) -> (u32, u32) {
        (self.state.width, self.state.height)
    }

    /// The picture, as ARGB.
    pub fn frame(&self) -> &[u32] {
        &self.state.frame
    }

    /// Takes a connection the caller already has, which is what a test does and
    /// what a program launched with an inherited socket would need.
    pub fn adopt(&mut self, stream: UnixStream) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        self.state.add_client(server::Client::new(stream)?);
        Ok(())
    }

    /// Waits up to `timeout_ms` for something to happen and then does it.
    ///
    /// Returns true when the picture changed, which is the only thing a caller
    /// that encodes frames cares about.
    pub fn poll(&mut self, timeout_ms: i32) -> io::Result<bool> {
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(self.state.clients.len() + 1);
        fds.push(libc::pollfd {
            fd: self.server.listener().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for client in &self.state.clients {
            fds.push(libc::pollfd {
                fd: client.client.fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // SAFETY: the array is valid for its length and poll does not keep it.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }
        self.pump(!fds.is_empty() && fds[0].revents != 0)
    }

    /// Handles whatever is already waiting, without blocking.
    pub fn pump_ready(&mut self) -> io::Result<bool> {
        self.pump(true)
    }

    fn pump(&mut self, accept: bool) -> io::Result<bool> {
        let arrangement = self.state.arrangement();
        if accept {
            while let Some(client) = self.server.accept()? {
                self.state.add_client(client);
            }
        }
        // Read and handle per client; a client that has gone is dropped with its
        // windows.
        let mut gone = Vec::new();
        for index in 0..self.state.clients.len() {
            match self.state.clients[index].client.fill() {
                Ok(true) => {}
                Ok(false) => {
                    gone.push(index);
                    continue;
                }
                Err(err) => {
                    tracing::info!("wayland: dropping a client after a read error: {err}");
                    gone.push(index);
                    continue;
                }
            }
            if let Err(err) = self.state.handle_client(index) {
                tracing::info!("wayland: dropping a client: {err}");
                gone.push(index);
            }
        }
        for index in gone.into_iter().rev() {
            self.remove_client(index);
        }
        // Whatever a client could not take last turn is offered again now. A
        // composer that keeps this inside the write path is a composer that stalls
        // the whole display behind one slow reader.
        for index in 0..self.state.clients.len() {
            if let Err(err) = self.state.clients[index].client.flush() {
                tracing::info!("wayland: a client stopped reading: {err}");
                self.remove_client(index);
                break;
            }
        }
        self.state.release_buffers()?;
        self.state.reconcile();
        // A window that appears under a pointer that has not moved still takes the
        // pointer, and with it the keyboard. Without this, a viewer that points at
        // the middle of an empty screen before the browser has drawn has to point
        // again — and a viewer that only then sends keys (ctrl+L, a URL) has
        // typed into nothing.
        if arrangement != self.state.arrangement() {
            let (x, y) = (self.state.pointer.x, self.state.pointer.y);
            self.state.pointer_motion(x, y)?;
        }
        let report = (
            self.state.clients.len(),
            self.state.windows.len(),
            self.state.dirty,
        );
        if self.reported != Some(report) {
            self.reported = Some(report);
            tracing::debug!(
                "wayland: {} clients, {} windows, dirty={}",
                report.0,
                report.1,
                report.2
            );
        }
        if self.state.dirty {
            self.state.compose();
            return Ok(true);
        }
        Ok(false)
    }

    /// Forgets a client, and every window that belonged to it.
    ///
    /// Window indices are positions in a vector that other objects point at, so
    /// the survivors are rebuilt and the ids that pointed at them are corrected
    /// rather than left dangling.
    fn remove_client(&mut self, index: usize) {
        self.state.clients.remove(index);
        // Windows are positions in a vector that objects point at, so the
        // survivors are rebuilt and every pointer to a window is rewritten from
        // what each surface now is, rather than shifted by arithmetic.
        let mut kept = Vec::with_capacity(self.state.windows.len());
        for window in self.state.windows.drain(..) {
            if window.client == index {
                continue;
            }
            let client = if window.client > index {
                window.client - 1
            } else {
                window.client
            };
            kept.push(Window { client, ..window });
        }
        self.state.windows = kept;
        // A popup belongs to a client the same way a window does, including the
        // indices of the clients that are left.
        self.state.popups.retain(|popup| popup.client != index);
        for popup in &mut self.state.popups {
            if popup.client > index {
                popup.client -= 1;
            }
        }
        self.state.fix_window_indices();
        if let Some((client, surface)) = self.state.pointer.button_grab {
            if client == index {
                self.state.pointer.button_grab = None;
                self.state.pointer.buttons_down = 0;
                self.state.pointer.drag_source = None;
            } else if client > index {
                self.state.pointer.button_grab = Some((client - 1, surface));
            }
        }
        if let Some((client, surface)) = self.state.pointer.over {
            if client == index {
                self.state.pointer.over = None;
            } else if client > index {
                self.state.pointer.over = Some((client - 1, surface));
            }
        }
        if let Some((client, focus)) = self.state.keyboard_focus {
            if client == index {
                self.state.keyboard_focus = None;
            } else if client > index {
                self.state.keyboard_focus = Some((client - 1, focus));
            }
        }
        self.state.dirty = true;
    }

    /// Moves the pointer, as a phone's finger would.
    pub fn pointer_motion(&mut self, x: f64, y: f64) -> io::Result<()> {
        self.state.pointer_motion(x, y)
    }

    /// A pointer button. Wayland's numbers are evdev's: 1 left, 2 middle, 3 right.
    pub fn pointer_button(&mut self, button: u32, pressed: bool) -> io::Result<()> {
        self.state.pointer_button(button, pressed)
    }

    /// A scroll, in notches.
    pub fn pointer_axis(&mut self, notches: f64) -> io::Result<()> {
        self.state.pointer_axis(notches)
    }

    /// A scroll sideways, in notches.
    pub fn pointer_axis_across(&mut self, notches: f64) -> io::Result<()> {
        self.state.pointer_axis_along(notches, false)
    }

    /// The cursor on screen: its pixels, its hot spot and the serial that says
    /// whether it is the same one as last time.
    pub fn cursor(&self) -> Option<(u32, u32, u32, u32, u64, Vec<u32>)> {
        let image = self.state.cursor_image.as_ref()?;
        Some((
            image.width,
            image.height,
            image.hot_x,
            image.hot_y,
            image.serial,
            image.argb.clone(),
        ))
    }

    /// Where the pointer is, in the frame's coordinates.
    pub fn pointer_position(&self) -> (f64, f64) {
        (self.state.pointer.x, self.state.pointer.y)
    }

    /// A key, by evdev code.
    pub fn key(&mut self, evdev: u32, pressed: bool) -> io::Result<()> {
        self.state.key(evdev, pressed)
    }

    /// A window's title, for a taskbar the engine draws itself.
    pub fn windows(&self) -> &[Window] {
        &self.state.windows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Args, Writer};
    use crate::sys;
    use std::io::Read;
    use std::os::unix::io::AsRawFd;

    /// Reads one event from the client end of the connection.
    fn next_event(theirs: &UnixStream) -> (u32, u16, Vec<u8>) {
        let mut reader = theirs;
        let mut header = [0u8; 8];
        reader.read_exact(&mut header).unwrap();
        let object = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let opcode = u16::from_le_bytes([header[4], header[5]]);
        let size = u16::from_le_bytes([header[6], header[7]]) as usize;
        let mut body = vec![0u8; size - 8];
        if !body.is_empty() {
            reader.read_exact(&mut body).unwrap();
        }
        (object, opcode, body)
    }

    /// Reads one event if one is waiting, and gives up rather than blocking.
    fn next_message(theirs: &UnixStream) -> Option<(u32, u16, Vec<u8>)> {
        use std::io::Read;
        theirs.set_nonblocking(true).ok()?;
        let mut header = [0u8; 8];
        let mut reader = theirs;
        match reader.read_exact(&mut header) {
            Ok(()) => {}
            Err(_) => {
                theirs.set_nonblocking(false).ok()?;
                return None;
            }
        }
        let object = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let opcode = u16::from_le_bytes([header[4], header[5]]);
        let size = u16::from_le_bytes([header[6], header[7]]) as usize;
        let mut body = vec![0u8; size - 8];
        if !body.is_empty() {
            reader.read_exact(&mut body).ok()?;
        }
        theirs.set_nonblocking(false).ok()?;
        Some((object, opcode, body))
    }

    /// Sends one request with an optional fd beside it.
    fn request(theirs: &UnixStream, writer: Writer) {
        let bytes = writer.bytes();
        sys::send(theirs.as_raw_fd(), bytes, &writer.fds).unwrap();
    }

    /// A compositor and a client on the two ends of one socket.
    fn setup(size: u32) -> (Compositor, UnixStream) {
        // A socket of its own per call: tests run in parallel, and two of them
        // binding one path is `Address already in use`.
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("aixodia-wl-{}-{size}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut compositor = Compositor::new(&dir, "wayland-0", size, size).unwrap();
        let (ours, theirs) = UnixStream::pair().unwrap();
        compositor.adopt(ours).unwrap();
        (compositor, theirs)
    }

    /// Pumps the compositor until it has handled what the test sent.
    fn settle(compositor: &mut Compositor) {
        compositor.pump_ready().unwrap();
    }

    #[test]
    fn a_client_that_does_the_whole_handshake_gets_its_pixels_into_the_frame() {
        let (mut compositor, theirs) = setup(8);
        // wl_display.get_registry(2), and read the globals it answers with.
        request(&theirs, Writer::new(1, 1).uint(2).finish());
        settle(&mut compositor);
        let mut globals = Vec::new();
        loop {
            let (object, opcode, body) = next_event(&theirs);
            assert_eq!((object, opcode), (2, 0));
            let mut args = Args::new(&body);
            let _name = args.uint();
            globals.push(args.string().unwrap_or_default());
            if globals.len() == server::GLOBALS.len() {
                break;
            }
        }
        assert!(globals.iter().any(|name| name == "wl_shm"));

        // Bind compositor, shm, seat and xdg_wm_base.
        for (name, interface, id) in [
            (1u32, "wl_compositor", 3u32),
            (2, "wl_shm", 4),
            (3, "wl_seat", 5),
            (6, "xdg_wm_base", 6),
        ] {
            request(
                &theirs,
                Writer::new(2, 0)
                    .uint(name)
                    .string(Some(interface))
                    .uint(4)
                    .uint(id)
                    .finish(),
            );
        }
        settle(&mut compositor);

        // A surface, an xdg_surface and a toplevel on it.
        request(&theirs, Writer::new(3, 0).uint(7).finish());
        request(&theirs, Writer::new(6, 2).uint(8).object(7).finish());
        request(&theirs, Writer::new(8, 1).uint(9).finish());
        settle(&mut compositor);
        // The commit that asks to be configured.
        request(&theirs, Writer::new(7, 6).finish());
        settle(&mut compositor);

        // A pool holding an 8x8 picture, and a buffer into it.
        let pool = tempfile_pool(8, 8, 0xff00_ff00);
        let message = Writer::new(4, 0)
            .uint(10)
            .int(8 * 8 * 4)
            .fd(pool.as_raw_fd())
            .finish();
        request(&theirs, message);
        request(
            &theirs,
            Writer::new(10, 0)
                .uint(11)
                .int(0)
                .int(8)
                .int(8)
                .int(8 * 4)
                .uint(0)
                .finish(),
        );
        settle(&mut compositor);
        // Attach it and commit: this is the frame the client wants shown.
        request(&theirs, Writer::new(7, 1).object(11).int(0).int(0).finish());
        request(&theirs, Writer::new(7, 6).finish());
        settle(&mut compositor);

        assert_eq!(compositor.state.windows.len(), 1);
        let window = &compositor.state.windows[0];
        assert!(window.mapped, "the window has a buffer and is mapped");
        assert_eq!((window.width, window.height), (8, 8));
        // A lone window is the display: it is placed at the origin and told the
        // output's size, because a window inset by forty pixels leaves a strip of
        // desktop down two sides of a small screen and a browser with its right
        // edge cut off on a large one.
        assert_eq!((window.x, window.y), (0, 0));
        assert_eq!(compositor.state.frame[0], 0xff00_ff00);

        // A second window is placed off from the first, so two windows are two
        // windows and not one, and it is the first one that owns the origin.
        request(&theirs, Writer::new(3, 0).uint(12).finish());
        request(&theirs, Writer::new(6, 2).uint(13).object(12).finish());
        request(&theirs, Writer::new(13, 1).uint(14).finish());
        request(&theirs, Writer::new(12, 6).finish());
        settle(&mut compositor);
        assert_eq!(compositor.state.windows.len(), 2);
        let second = &compositor.state.windows[1];
        // Forty from the edge, and one step of the twenty-four-pixel cascade.
        assert_eq!((second.x, second.y), (64, 64));
    }

    #[test]
    fn a_client_s_geometry_sizes_the_window_and_the_shadow_stays_outside() {
        // A client that draws its own decorations keeps a shadow margin in its
        // buffer and names the window's real bounds with set_window_geometry.
        // Sizing the window from the buffer pushed a maximized browser's window
        // controls past the screen's right edge: the margin travelled with it.
        let (mut compositor, theirs) = setup(8);
        request(&theirs, Writer::new(1, 1).uint(2).finish());
        settle(&mut compositor);
        for _ in 0..server::GLOBALS.len() {
            let _ = next_event(&theirs);
        }
        for (name, interface, id) in [
            (1u32, "wl_compositor", 3u32),
            (2, "wl_shm", 4),
            (3, "wl_seat", 5),
            (6, "xdg_wm_base", 6),
        ] {
            request(
                &theirs,
                Writer::new(2, 0)
                    .uint(name)
                    .string(Some(interface))
                    .uint(4)
                    .uint(id)
                    .finish(),
            );
        }
        settle(&mut compositor);
        request(&theirs, Writer::new(3, 0).uint(7).finish());
        request(&theirs, Writer::new(6, 2).uint(8).object(7).finish());
        request(&theirs, Writer::new(8, 1).uint(9).finish());
        settle(&mut compositor);

        // The window's real bounds are 6x6 at (2, 2) in the surface: a 2-pixel
        // shadow margin all round, which is what a self-decorating client keeps.
        // A client says this before its first commit, while no window record
        // exists, so the geometry has to wait on the toplevel object.
        request(
            &theirs,
            Writer::new(8, 3).int(2).int(2).int(6).int(6).finish(),
        );
        settle(&mut compositor);
        request(&theirs, Writer::new(7, 6).finish());
        settle(&mut compositor);
        assert_eq!(compositor.state.windows.len(), 1);

        // A 10x10 buffer: the margin is blue, the window itself is green.
        use std::io::Write;
        let margin = 0xff00_00ffu32;
        let body = 0xff00_ff00u32;
        let name = c"aixodia-margin-pool";
        // SAFETY: a C string literal and the documented memfd flags.
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let mut file = unsafe { <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(fd) };
        let mut bytes = Vec::new();
        for y in 0..10 {
            for x in 0..10 {
                let colour = if x < 2 || y < 2 { margin } else { body };
                bytes.extend_from_slice(&colour.to_le_bytes());
            }
        }
        file.write_all(&bytes).unwrap();
        let message = Writer::new(4, 0)
            .uint(10)
            .int(10 * 10 * 4)
            .fd(file.as_raw_fd())
            .finish();
        request(&theirs, message);
        request(
            &theirs,
            Writer::new(10, 0)
                .uint(11)
                .int(0)
                .int(10)
                .int(10)
                .int(10 * 4)
                .uint(0)
                .finish(),
        );
        settle(&mut compositor);
        request(&theirs, Writer::new(7, 1).object(11).int(0).int(0).finish());
        request(&theirs, Writer::new(7, 6).finish());
        settle(&mut compositor);

        // The geometry decides the window's size, not the buffer's.
        let window = &compositor.state.windows[0];
        assert_eq!((window.width, window.height), (6, 6));
        // The margin hung off the window's top-left: the pixel at the origin is
        // the window's own, not the margin's, and the visible window covers it
        // for hit testing.
        assert_eq!(compositor.state.frame[0], body);
        assert_eq!(compositor.state.window_under(0.0, 0.0), Some((0, 7)));
    }

    /// A shared-memory pool with every pixel one colour.
    fn tempfile_pool(width: u32, height: u32, colour: u32) -> std::fs::File {
        use std::io::Write;
        let name = c"aixodia-test-pool";
        // SAFETY: a C string literal and the documented memfd flags.
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: the fd is fresh and ownership moves into the File.
        let mut file = unsafe { <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(fd) };
        let mut bytes = Vec::new();
        for _ in 0..width * height {
            bytes.extend_from_slice(&colour.to_le_bytes());
        }
        file.write_all(&bytes).unwrap();
        file
    }

    #[test]
    fn a_sync_is_answered_and_a_surface_can_be_created() {
        let (mut compositor, theirs) = setup(4);
        // The registry first: a callback has no bind, and a bind on a callback
        // is the protocol error this test exists to not make.
        request(&theirs, Writer::new(1, 1).uint(2).finish());
        settle(&mut compositor);
        for _ in 0..server::GLOBALS.len() {
            let (object, opcode, _) = next_event(&theirs);
            assert_eq!((object, opcode), (2, 0));
        }
        request(
            &theirs,
            Writer::new(2, 0)
                .uint(1)
                .string(Some("wl_compositor"))
                .uint(4)
                .uint(3)
                .finish(),
        );
        settle(&mut compositor);
        request(&theirs, Writer::new(3, 0).uint(4).finish());
        settle(&mut compositor);
        assert!(matches!(
            compositor.state.clients[0].objects.get(&4),
            Some(state::Object::Surface(_))
        ));

        // And a sync after all that is answered with its own serial.
        request(&theirs, Writer::new(1, 0).uint(5).finish());
        settle(&mut compositor);
        let (object, opcode, body) = next_event(&theirs);
        assert_eq!((object, opcode), (5, 0));
        assert!(Args::new(&body).uint() >= 1);
    }

    /// A compositor with one client that already has a pointer and a keyboard,
    /// and one window under (0,0)-(64,64), so input can be pointed at it.
    fn with_input(size: u32) -> (Compositor, UnixStream) {
        let (mut compositor, theirs) = setup(size);
        compositor.state.clients[0]
            .objects
            .insert(20, state::Object::Pointer);
        compositor.state.clients[0]
            .objects
            .insert(21, state::Object::Keyboard);
        compositor.state.windows.push(Window {
            client: 0,
            surface: 7,
            x: 0,
            y: 0,
            width: 64,
            height: 64,
            title: "test".into(),
            app_id: "test".into(),
            mapped: true,
            geometry: None,
        });
        (compositor, theirs)
    }

    #[test]
    fn a_keyboard_says_when_it_enters_a_window_and_when_it_leaves() {
        let (mut compositor, theirs) = with_input(128);
        compositor.pointer_motion(10.0, 10.0).unwrap();
        // wl_pointer enter is opcode 0 on the pointer; wl_keyboard enter is opcode
        // 1 on the keyboard. Both are sent, and the keyboard's names a surface —
        // a null one is a protocol error.
        let mut keyboard_entered = None;
        while let Some((object, opcode, body)) = next_message(&theirs) {
            if object == 21 && opcode == 1 {
                let mut args = Args::new(&body);
                let _serial = args.uint();
                keyboard_entered = Some(args.object());
            }
        }
        assert_eq!(keyboard_entered, Some(7), "the keyboard entered our window");

        // Leaving for the desktop tells the keyboard too.
        compositor.pointer_motion(120.0, 120.0).unwrap();
        let mut left = false;
        while let Some((object, opcode, _body)) = next_message(&theirs) {
            if object == 21 && opcode == 2 {
                left = true;
            }
        }
        assert!(left, "the keyboard was told the pointer left the window");
    }

    #[test]
    fn a_pointer_event_is_spoken_in_the_window_s_own_coordinates() {
        // Measured on the engine's desktop: Chrome sat at (40, 40) and the app
        // drew an I-beam over the tab strip while Chrome highlighted the omnibox
        // and every click landed 40 pixels down and right. `wl_pointer.motion`
        // names a point inside the surface the pointer is over, not a point on
        // the screen, so a window that is not at the origin must be told its own
        // coordinates.
        let (mut compositor, theirs) = with_input(128);
        let window = compositor.state.windows.first_mut().unwrap();
        window.x = 16;
        window.y = 24;
        compositor.pointer_motion(40.0, 60.0).unwrap();
        let mut motion = None;
        while let Some((object, opcode, body)) = next_message(&theirs) {
            if object == 20 && opcode == 2 {
                let mut args = Args::new(&body);
                let _serial = args.uint();
                motion = Some((args.fixed(), args.fixed()));
            }
        }
        let (x, y) = motion.expect("the pointer said it moved");
        assert!(
            (x - 24.0).abs() < 0.01 && (y - 36.0).abs() < 0.01,
            "a window at (16, 24) was told {x}, {y} for a desktop point at 40, 60"
        );
    }

    /// A browser window keeps its own frame on this pane. Chrome draws its title
    /// bar, its tab strip and its address bar when no decoration global is
    /// offered; offering one would let the compositor answer
    /// `server_side_decoration`, and a client told that fills its window with
    /// its bare surface — which is how the browser's chrome went missing.
    #[test]
    fn no_decoration_global_is_offered_so_the_browser_keeps_its_chrome() {
        let (mut compositor, theirs) = setup(64);
        request(&theirs, Writer::new(1, 1).uint(2).finish());
        settle(&mut compositor);
        let mut globals = Vec::new();
        for _ in 0..server::GLOBALS.len() {
            let (object, opcode, body) = next_event(&theirs);
            assert_eq!((object, opcode), (2, 0));
            let mut args = Args::new(&body);
            let _name = args.uint();
            globals.push(args.string().unwrap_or_default());
        }
        assert!(
            !globals
                .iter()
                .any(|name| name == "zxdg_decoration_manager_v1"),
            "the decoration global must not be offered: a client bound to it is \
             told the compositor owns the frame and stops drawing its own chrome"
        );
    }

    #[test]
    fn a_held_button_drags_the_surface_it_pressed_even_off_its_edges() {
        // Wayland's implicit grab: the press, every motion and the release go
        // to the surface that received the press. Following the pointer's new
        // surface instead made a drag stop with the first pixel outside the
        // window — and left the button down on the client that never got the
        // press.
        let (mut compositor, theirs) = with_input(128);
        compositor.pointer_motion(10.0, 10.0).unwrap();
        compositor.pointer_button(0x110, true).unwrap();
        // Move past the window onto the bare desktop. The grab keeps the target.
        compositor.pointer_motion(100.0, 100.0).unwrap();
        compositor.pointer_button(0x110, false).unwrap();
        let mut motions = Vec::new();
        let mut buttons = Vec::new();
        while let Some((object, opcode, body)) = next_message(&theirs) {
            if object != 20 {
                continue;
            }
            let mut args = Args::new(&body);
            match opcode {
                // Motion is (time, x, y); button is (serial, time, button, state).
                2 => {
                    let _time = args.uint();
                    motions.push((args.fixed(), args.fixed()))
                }
                3 => {
                    let _serial = args.uint();
                    let _time = args.uint();
                    buttons.push(args.uint())
                }
                _ => {}
            }
        }
        assert_eq!(
            buttons,
            vec![0x110, 0x110],
            "press and release reach the window"
        );
        assert!(
            motions.iter().any(|&(x, y)| x > 50.0 && y > 50.0),
            "the motion outside the window still goes to the window: {motions:?}"
        );
        assert_eq!(
            compositor.state.pointer.button_grab, None,
            "the grab was released"
        );
    }

    #[test]
    fn a_native_drag_without_a_drop_target_ends_at_button_release() {
        let (mut compositor, theirs) = with_input(128);
        compositor.state.clients[0]
            .objects
            .insert(40, state::Object::DataDeviceManager(3));
        request(&theirs, Writer::new(40, 0).uint(41).finish());
        request(&theirs, Writer::new(40, 1).uint(42).object(5).finish());
        settle(&mut compositor);

        compositor.pointer_motion(10.0, 10.0).unwrap();
        compositor.pointer_button(0x110, true).unwrap();
        let mut press_serial = None;
        while let Some((object, opcode, body)) = next_message(&theirs) {
            if (object, opcode) == (20, 3) {
                press_serial = Some(Args::new(&body).uint());
            }
        }
        request(
            &theirs,
            Writer::new(42, 0)
                .object(41)
                .object(7)
                .object(0)
                .uint(press_serial.expect("the pointer button was pressed"))
                .finish(),
        );
        settle(&mut compositor);
        assert!(next_message(&theirs).is_none(), "the drag is still held");

        compositor.pointer_button(0x110, false).unwrap();
        assert_eq!(next_message(&theirs), Some((41, 2, Vec::new())));
        let (pointer, opcode, release) = next_message(&theirs).expect("button release");
        assert_eq!((pointer, opcode), (20, 3));
        assert_eq!(release[12..], 0u32.to_le_bytes());
        assert_eq!(next_message(&theirs), Some((20, 5, Vec::new())));

        request(&theirs, Writer::new(41, 1).finish());
        settle(&mut compositor);
        assert_eq!(
            next_message(&theirs),
            Some((1, 1, 41u32.to_le_bytes().to_vec()))
        );
    }

    #[test]
    fn a_client_can_bind_a_subcompositor_and_create_a_subsurface() {
        // Chrome creates its omnibox dropdown and its bubbles as subsurfaces
        // of the browser window. Without the global the client cannot make
        // them at all, and its surface creation path ends in a null pointer.
        let (mut compositor, theirs) = setup(64);
        request(&theirs, Writer::new(1, 1).uint(2).finish());
        settle(&mut compositor);
        let globals = {
            let mut found = Vec::new();
            for _ in 0..server::GLOBALS.len() {
                let (_object, opcode, body) = next_event(&theirs);
                assert_eq!(opcode, 0);
                let mut args = Args::new(&body);
                let name = args.uint();
                found.push((name, args.string().unwrap_or_default()));
            }
            found
        };
        let (name, _) = globals
            .iter()
            .find(|(_, iface)| iface == "wl_subcompositor")
            .expect("the compositor offers wl_subcompositor");
        request(
            &theirs,
            Writer::new(2, 0)
                .uint(*name)
                .string(Some("wl_subcompositor"))
                .uint(1)
                .uint(40)
                .finish(),
        );
        settle(&mut compositor);
        // get_subsurface(new id=41, surface=17, parent=7).
        request(
            &theirs,
            Writer::new(40, 1).uint(41).object(17).object(7).finish(),
        );
        settle(&mut compositor);
        assert!(
            compositor.state.clients[0].objects.contains_key(&41),
            "the subsurface exists"
        );
    }

    #[test]
    fn a_popup_grab_is_dismissed_by_a_press_outside_it() {
        // The protocol's rule: a press outside a grabbing popup dismisses it, and
        // the client is told with `popup_done`. A compositor that ignores the
        // grab leaves a browser's address-bar suggestions believing they still
        // own the input, so the next keystroke arrives in a state that never
        // settled.
        let (mut compositor, theirs) = with_input(128);
        compositor.state.popups.push(state::Popup {
            client: 0,
            object: 40,
            surface: 41,
            xdg_surface: 42,
            parent: 7,
            positioner: 43,
            x: 0,
            y: 30,
            width: 40,
            height: 10,
            mapped: true,
        });
        compositor.state.clients[0]
            .objects
            .insert(40, state::Object::XdgPopup { xdg_surface: 42 });
        compositor.state.pointer.grab = Some(40);

        // A press inside the popup is not a dismissal, and not a popup_done.
        compositor.pointer_motion(10.0, 34.0).unwrap();
        compositor.pointer_button(0x110, true).unwrap();
        compositor.pointer_button(0x110, false).unwrap();
        let mut done = false;
        while let Some((object, opcode, _body)) = next_message(&theirs) {
            if object == 40 && opcode == 1 {
                done = true;
            }
        }
        assert!(!done, "a press inside the popup must not dismiss it");
        assert_eq!(compositor.state.pointer.grab, Some(40), "the grab is held");

        // A press outside it dismisses the popup and clears the grab.
        compositor.pointer_motion(100.0, 100.0).unwrap();
        compositor.pointer_button(0x110, true).unwrap();
        let mut done = false;
        while let Some((object, opcode, _body)) = next_message(&theirs) {
            if object == 40 && opcode == 1 {
                done = true;
            }
        }
        assert!(done, "the popup that lost its grab was told popup_done");
        assert_eq!(compositor.state.pointer.grab, None, "the grab was cleared");
    }

    #[test]
    fn a_popup_grab_is_dismissed_by_a_key_as_well_as_a_press() {
        // The protocol names a key press as a dismissal of an explicit grab.
        // If the compositor never answers the grab, the browser's suggestions
        // stay live while its own state has moved on to the typed character.
        let (mut compositor, theirs) = with_input(128);
        compositor.state.popups.push(state::Popup {
            client: 0,
            object: 40,
            surface: 41,
            xdg_surface: 42,
            parent: 7,
            positioner: 43,
            x: 0,
            y: 30,
            width: 40,
            height: 10,
            mapped: true,
        });
        compositor.state.clients[0]
            .objects
            .insert(40, state::Object::XdgPopup { xdg_surface: 42 });
        compositor.state.pointer.grab = Some(40);
        compositor.pointer_motion(10.0, 34.0).unwrap();

        compositor.key(30, true).unwrap();
        let mut done = false;
        while let Some((object, opcode, _body)) = next_message(&theirs) {
            if object == 40 && opcode == 1 {
                done = true;
            }
        }
        assert!(done, "the grabbing popup was told popup_done on the key");
        assert_eq!(compositor.state.pointer.grab, None, "the grab was cleared");
    }

    #[test]
    fn a_popup_never_takes_the_keyboard_from_its_window() {
        // Keyboard focus belongs to a toplevel, never to a transient popup. A
        // compositor that moved the keyboard onto a popup took the focus off the
        // browser window the moment its address-bar suggestions appeared, and
        // that is the state chromium was in when the next keystroke killed it.
        let (mut compositor, theirs) = with_input(128);
        compositor.state.popups.push(state::Popup {
            client: 0,
            object: 40,
            surface: 41,
            xdg_surface: 42,
            parent: 7,
            positioner: 43,
            x: 0,
            y: 30,
            width: 40,
            height: 10,
            mapped: true,
        });
        // The pointer moves onto the popup, which is above the window.
        compositor.pointer_motion(10.0, 34.0).unwrap();
        let mut entered = Vec::new();
        while let Some((object, opcode, body)) = next_message(&theirs) {
            if object == 21 && opcode == 1 {
                entered.push(Args::new(&body).object());
            }
        }
        assert!(
            !entered.contains(&41),
            "the keyboard never entered the popup: it entered {entered:?}"
        );
        assert_eq!(
            compositor.state.keyboard_focus,
            Some((0, 7)),
            "the keyboard focus is the window"
        );
    }

    #[test]
    fn a_text_input_s_done_serial_counts_its_commits() {
        // The protocol says the `done` serial is the number of `commit` requests
        // issued on that object — not a compositor serial. A client that reads a
        // different number treats its state as stale, and on chromium that was a
        // null pointer on the next keystroke.
        let (mut compositor, theirs) = with_input(128);
        compositor.state.clients[0]
            .objects
            .insert(50, state::Object::TextInputManager);
        request(&theirs, Writer::new(50, 1).uint(51).object(3).finish());
        settle(&mut compositor);

        for expected in 1..=2u32 {
            // commit() — opcode 7.
            request(&theirs, Writer::new(51, 7).finish());
            settle(&mut compositor);
            let mut serial = None;
            while let Some((object, opcode, body)) = next_message(&theirs) {
                if object == 51 && opcode == 5 {
                    serial = Some(Args::new(&body).uint());
                }
            }
            assert_eq!(serial, Some(expected), "done #{expected} carries its count");
        }
    }

    #[test]
    fn shift_is_reported_as_the_modifier_the_keymap_binds() {
        let (mut compositor, theirs) = with_input(128);
        compositor.pointer_motion(10.0, 10.0).unwrap();
        // Read past the enter, then press shift: 42 is the left shift keycode.
        while next_message(&theirs).is_some() {}
        compositor.key(42, true).unwrap();
        assert_eq!(modifiers_sent(&theirs), Some(1), "shift is modifier bit 0");
        compositor.key(42, false).unwrap();
        assert_eq!(
            modifiers_sent(&theirs),
            Some(0),
            "and releasing it clears the bit"
        );
    }

    #[test]
    fn a_client_that_sets_a_cursor_gets_it_back_as_pixels() {
        let (mut compositor, theirs) = with_input(128);
        // The registry, so this connection has a compositor and an shm to bind:
        // the cursor surface and its buffer are made like any other surface's.
        request(&theirs, Writer::new(1, 1).uint(2).finish());
        settle(&mut compositor);
        for _ in 0..server::GLOBALS.len() {
            let (object, opcode, _) = next_event(&theirs);
            assert_eq!((object, opcode), (2, 0));
        }
        for (name, interface, id) in [(1u32, "wl_compositor", 3u32), (2, "wl_shm", 4)] {
            request(
                &theirs,
                Writer::new(2, 0)
                    .uint(name)
                    .string(Some(interface))
                    .uint(4)
                    .uint(id)
                    .finish(),
            );
        }
        settle(&mut compositor);
        // The cursor surface, a pool and a buffer into it.
        request(&theirs, Writer::new(3, 0).uint(30).finish());
        let pool = tempfile_pool(4, 4, 0xff11_2233);
        request(
            &theirs,
            Writer::new(4, 0)
                .uint(31)
                .int(4 * 4 * 4)
                .fd(pool.as_raw_fd())
                .finish(),
        );
        request(
            &theirs,
            Writer::new(31, 0)
                .uint(32)
                .int(0)
                .int(4)
                .int(4)
                .int(4 * 4)
                .uint(0)
                .finish(),
        );
        settle(&mut compositor);

        // set_cursor(serial, surface, hotspot_x, hotspot_y) — opcode 0 on the
        // pointer. A viewer draws the pointer itself, so the pixels are the
        // answer and nothing is composited here.
        request(
            &theirs,
            Writer::new(20, 0).uint(1).object(30).int(1).int(2).finish(),
        );
        settle(&mut compositor);
        assert!(
            compositor.cursor().is_none(),
            "a cursor surface with no pixels attached is not a cursor yet"
        );

        request(
            &theirs,
            Writer::new(30, 1).object(32).int(0).int(0).finish(),
        );
        request(&theirs, Writer::new(30, 6).finish());
        settle(&mut compositor);

        let (width, height, hot_x, hot_y, _serial, argb) =
            compositor.cursor().expect("the cursor was committed");
        assert_eq!((width, height, hot_x, hot_y), (4, 4, 1, 2));
        assert_eq!(argb.len(), 16);
        assert_eq!(argb[0], 0xff11_2233, "the pixels are what the client drew");

        // The same picture again is the same cursor, not a new one: a viewer that
        // redrew on every commit would flicker a pointer nobody moved.
        let serial = compositor.cursor().unwrap().4;
        request(&theirs, Writer::new(30, 6).finish());
        settle(&mut compositor);
        assert_eq!(compositor.cursor().unwrap().4, serial);

        // A null surface means the client has nothing to say any more.
        request(
            &theirs,
            Writer::new(20, 0).uint(2).object(0).int(0).int(0).finish(),
        );
        settle(&mut compositor);
        request(&theirs, Writer::new(30, 6).finish());
        settle(&mut compositor);
        assert!(
            compositor.cursor().is_some(),
            "the last cursor still stands"
        );
    }

    /// The depressed-modifier word of the last `wl_keyboard.modifiers` event.
    fn modifiers_sent(theirs: &UnixStream) -> Option<u32> {
        let mut depressed = None;
        while let Some((object, opcode, body)) = next_message(theirs) {
            if object == 21 && opcode == 4 {
                let mut args = Args::new(&body);
                let _serial = args.uint();
                depressed = Some(args.uint());
            }
        }
        depressed
    }

    #[test]
    fn a_key_with_no_focus_goes_nowhere() {
        let (mut compositor, theirs) = with_input(128);
        // The pointer is outside the window, so the keyboard has no surface.
        compositor.pointer_motion(120.0, 120.0).unwrap();
        while next_message(&theirs).is_some() {}
        compositor.key(30, true).unwrap();
        assert!(
            next_message(&theirs).is_none(),
            "nothing was sent to anyone"
        );
    }

    #[test]
    fn the_pointer_reports_the_window_under_it_and_the_focus_follows() {
        let (mut compositor, theirs) = setup(64);
        // A window record by hand: this test is about hit testing, not about the
        // handshake the other test already proves.
        compositor.state.windows.push(Window {
            client: 0,
            surface: 7,
            x: 10,
            y: 10,
            width: 20,
            height: 20,
            title: "test".into(),
            app_id: "test".into(),
            mapped: true,
            geometry: None,
        });
        compositor.pointer_motion(15.0, 15.0).unwrap();
        assert_eq!(compositor.state.pointer.over, Some((0, 7)));
        compositor.pointer_motion(60.0, 60.0).unwrap();
        assert_eq!(compositor.state.pointer.over, None);
        drop(theirs);
    }

    #[test]
    fn a_reset_client_is_dropped_without_stopping_the_compositor() {
        let (mut compositor, theirs) = setup(8);
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        let result = unsafe {
            libc::setsockopt(
                theirs.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                &linger as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(result, 0, "SO_LINGER must be available for the reset test");
        drop(theirs);

        assert!(
            compositor.pump_ready().is_ok(),
            "one reset client must not stop the compositor"
        );
        assert!(
            compositor.state.clients.is_empty(),
            "the reset client must be removed"
        );

        let (next, _peer) = UnixStream::pair().unwrap();
        compositor.adopt(next).unwrap();
        assert!(compositor.pump_ready().is_ok());
        assert_eq!(compositor.state.clients.len(), 1);
    }

    fn create_toplevel(compositor: &mut Compositor, theirs: &UnixStream) {
        request(theirs, Writer::new(1, 1).uint(2).finish());
        settle(compositor);
        for (name, iface, id) in [(1u32, "wl_compositor", 3u32), (6, "xdg_wm_base", 4)] {
            request(
                theirs,
                Writer::new(2, 0)
                    .uint(name)
                    .string(Some(iface))
                    .uint(4)
                    .uint(id)
                    .finish(),
            );
        }
        request(theirs, Writer::new(3, 0).uint(5).finish());
        request(theirs, Writer::new(4, 2).uint(6).uint(5).finish());
        request(theirs, Writer::new(6, 1).uint(7).finish());
        settle(compositor);
    }

    #[test]
    fn destroying_xdg_toplevel_drops_the_window() {
        let (mut compositor, theirs) = setup(800);
        create_toplevel(&mut compositor, &theirs);
        assert_eq!(compositor.state.windows.len(), 1);
        request(&theirs, Writer::new(7, 0).finish());
        settle(&mut compositor);
        assert!(compositor.state.windows.is_empty());
    }

    #[test]
    fn destroying_xdg_surface_drops_the_window() {
        let (mut compositor, theirs) = setup(800);
        create_toplevel(&mut compositor, &theirs);
        assert_eq!(compositor.state.windows.len(), 1);
        request(&theirs, Writer::new(6, 0).finish());
        settle(&mut compositor);
        assert!(compositor.state.windows.is_empty());
    }

    #[test]
    fn destroying_wl_surface_drops_window_without_recreating() {
        let (mut compositor, theirs) = setup(800);
        create_toplevel(&mut compositor, &theirs);
        assert_eq!(compositor.state.windows.len(), 1);
        request(&theirs, Writer::new(5, 0).finish());
        settle(&mut compositor);
        assert!(compositor.state.windows.is_empty());
    }

    #[test]
    fn remove_window_for_surface_clears_focus_without_window() {
        let (mut compositor, _) = setup(800);
        compositor.state.pointer.over = Some((0, 5));
        compositor.state.keyboard_focus = Some((0, 5));
        compositor.state.remove_window_for_surface(0, 5);
        assert_eq!(compositor.state.pointer.over, None);
        assert_eq!(compositor.state.keyboard_focus, None);
    }

    #[test]
    fn taskbar_hides_unmapped_window_entries() {
        let (mut empty, _) = setup(800);
        empty.state.compose();
        let (mut compositor, theirs) = setup(800);
        create_toplevel(&mut compositor, &theirs);
        assert_eq!(compositor.state.windows.len(), 1);
        assert!(!compositor.state.windows[0].mapped);
        compositor.state.compose();
        assert_eq!(compositor.state.frame, empty.state.frame);
    }
}
