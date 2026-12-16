//! A small self-drawn window asking to install Chromium.
//!
//! These machines have no browser and no dialog toolkit either — that is
//! the whole problem — so the prompt is drawn by hand: a raw Wayland client
//! over the pane's own socket, one shared-memory buffer, and an embedded
//! 8x8 bitmap font. Nothing here needs a package the engine does not
//! already run beside, and if the display cannot be reached the worst case
//! is the old behaviour (a warning in the log), never a hang.

use std::collections::HashMap;
use std::io::{self, Read};
use std::os::unix::io::{AsRawFd, IntoRawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use aixodia_wayland::protocol::{take, Args, Writer};
use aixodia_wayland::sys;

/// Asks on the desktop whether to install Chromium, and installs it when
/// the answer is yes. True only when an install ran to a successful end.
pub(super) fn prompt_and_install(runtime_dir: &Path, socket: &str) -> bool {
    let mut dialog = match Dialog::connect(runtime_dir, socket) {
        Ok(dialog) => dialog,
        Err(err) => {
            tracing::warn!("desktop: the install prompt could not open: {err}");
            return false;
        }
    };
    dialog.run(runtime_dir)
}

struct Dialog {
    stream: UnixStream,
    read_buffer: Vec<u8>,
    next_id: u32,
    globals: HashMap<String, (u32, u32)>,
    compositor: u32,
    shm: u32,
    seat: u32,
    wm_base: u32,
    pointer: u32,
    keyboard: u32,
    surface: u32,
    xdg_surface: u32,
    toplevel: u32,
    pool: u32,
    buffer_id: u32,
    buffer_released: bool,
    pool_fd: i32,
    pixels: *mut u8,
    pixels_len: usize,
    hover: Option<Btn>,
    dirty: bool,
    pointer_pos: (f64, f64),
    /// Last line of the installer log, shown while Installing so the page
    /// reflects the real apt-get progress instead of a looping fake bar
    /// (which read as "hung" for the whole install).
    install_status: String,
}

/// One parsed Wayland message, owned so the read buffer can be drained
/// while the event is being handled.
struct Event {
    object: u32,
    opcode: u16,
    body: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Btn {
    Install,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Ask,
    Installing,
    Failed,
}

impl Dialog {
    fn connect(runtime_dir: &Path, socket: &str) -> io::Result<Self> {
        let path = runtime_dir.join(socket);
        let stream = UnixStream::connect(&path)?;
        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
        let mut dialog = Dialog {
            stream,
            read_buffer: Vec::new(),
            next_id: 4,
            globals: HashMap::new(),
            compositor: 0,
            shm: 0,
            seat: 0,
            wm_base: 0,
            pointer: 0,
            keyboard: 0,
            surface: 0,
            xdg_surface: 0,
            toplevel: 0,
            pool: 0,
            buffer_id: 0,
            buffer_released: true,
            pool_fd: -1,
            pixels: std::ptr::null_mut(),
            pixels_len: 0,
            hover: None,
            dirty: true,
            pointer_pos: (0.0, 0.0),
            install_status: String::new(),
        };
        dialog.handshake()?;
        Ok(dialog)
    }

    fn alloc(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send(&mut self, writer: Writer) -> io::Result<()> {
        let mut sent = 0usize;
        while sent < writer.bytes().len() {
            let n = match sys::send(
                self.stream.as_raw_fd(),
                &writer.bytes()[sent..],
                if sent == 0 { &writer.fds } else { &[] },
            ) {
                Ok(n) => n,
                // A signal (for example SIGCHLD when the installer exits)
                // interrupting the send is not the pane going away.
                Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "dialog socket closed",
                ));
            }
            sent += n;
        }
        Ok(())
    }

    /// Reads for up to `wait`, returning every complete message that arrived.
    fn poll(&mut self, wait: Duration) -> io::Result<Vec<Event>> {
        self.stream
            .set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
        let mut out: Vec<Event> = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the pane closed the dialog socket",
                    ))
                }
                Ok(n) => {
                    self.read_buffer.extend_from_slice(&chunk[..n]);
                    loop {
                        match take(&self.read_buffer) {
                            Ok(Some((message, used))) => {
                                let owned = Event {
                                    object: message.object,
                                    opcode: message.opcode,
                                    body: message.body.to_vec(),
                                };
                                self.read_buffer.drain(..used);
                                out.push(owned);
                                continue;
                            }
                            Ok(None) => break,
                            Err(err) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    format!("unreadable wayland message: {err:?}"),
                                ))
                            }
                        }
                    }
                    if !out.is_empty() {
                        return Ok(out);
                    }
                }
                Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(out),
                Err(ref err) if err.kind() == io::ErrorKind::TimedOut => return Ok(out),
                // Interrupted by a signal: no data was lost, just retry.
                // Fatal here, it silently killed the dialog exactly when
                // the installer child exited and raised SIGCHLD.
                Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn roundtrip(&mut self) -> io::Result<Vec<Event>> {
        let callback = self.alloc();
        self.send(Writer::new(1, 0).object(callback).finish())?;
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for message in self.poll(Duration::from_millis(100))? {
                let done = message.object == callback && message.opcode == 0;
                seen.push(message);
                if done {
                    return Ok(seen);
                }
            }
            if Instant::now() > deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the pane did not answer a sync",
                ));
            }
        }
    }

    fn handshake(&mut self) -> io::Result<()> {
        let registry = self.alloc();
        self.send(Writer::new(1, 1).object(registry).finish())?;
        for message in self.roundtrip()? {
            if message.object == registry && message.opcode == 0 {
                let mut args = Args::new(&message.body);
                let name = args.uint();
                let interface = args.string().unwrap_or_default();
                let version = args.uint();
                self.globals.insert(interface, (name, version));
            }
        }
        let bind = |dialog: &mut Self, interface: &str, cap: u32| -> io::Result<u32> {
            let Some(&(name, version)) = dialog.globals.get(interface) else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("the pane does not offer {interface}"),
                ));
            };
            let id = dialog.alloc();
            dialog.send(
                Writer::new(registry, 0)
                    .uint(name)
                    .string(Some(interface))
                    .uint(version.min(cap))
                    .object(id)
                    .finish(),
            )?;
            Ok(id)
        };
        self.compositor = bind(self, "wl_compositor", 4)?;
        self.shm = bind(self, "wl_shm", 1)?;
        self.seat = bind(self, "wl_seat", 5)?;
        self.wm_base = bind(self, "xdg_wm_base", 2)?;
        // Objects arrive with the seat's capabilities event, which the
        // binding roundtrip below collects.
        let mut events = self.roundtrip()?;
        for message in &events {
            if message.object == self.seat && message.opcode == 0 {
                let mut args = Args::new(&message.body);
                let caps = args.uint();
                if caps & 1 != 0 && self.pointer == 0 {
                    let pointer = self.alloc();
                    self.send(Writer::new(self.seat, 0).object(pointer).finish())?;
                    self.pointer = pointer;
                }
                if caps & 2 != 0 && self.keyboard == 0 {
                    let keyboard = self.alloc();
                    self.send(Writer::new(self.seat, 1).object(keyboard).finish())?;
                    self.keyboard = keyboard;
                }
            }
        }
        events.clear();
        Ok(())
    }

    fn open_window(&mut self) -> io::Result<()> {
        self.surface = self.alloc();
        self.send(
            Writer::new(self.compositor, 0)
                .object(self.surface)
                .finish(),
        )?;
        self.xdg_surface = self.alloc();
        self.send(
            Writer::new(self.wm_base, 2)
                .object(self.xdg_surface)
                .object(self.surface)
                .finish(),
        )?;
        self.toplevel = self.alloc();
        self.send(
            Writer::new(self.xdg_surface, 1)
                .object(self.toplevel)
                .finish(),
        )?;
        self.send(
            Writer::new(self.toplevel, 2)
                .string(Some("Install Chromium"))
                .finish(),
        )?;
        self.send(
            Writer::new(self.toplevel, 3)
                .string(Some("aixodia-install"))
                .finish(),
        )?;
        // An initial empty commit is what makes the compositor answer with
        // its first configure; the buffer goes on after we ack it.
        self.send(Writer::new(self.surface, 6).finish())?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            for message in self.poll(Duration::from_millis(100))? {
                self.handle_prelude(&message)?;
                if message.object == self.xdg_surface && message.opcode == 0 {
                    let mut args = Args::new(&message.body);
                    let serial = args.uint();
                    self.send(Writer::new(self.xdg_surface, 4).uint(serial).finish())?;
                    return Ok(());
                }
            }
            if Instant::now() > deadline {
                // No configure is coming; attach anyway rather than leave
                // the user with nothing at all.
                return Ok(());
            }
        }
    }

    /// Events that must be answered even before the window is on screen.
    fn handle_prelude(&mut self, message: &Event) -> io::Result<()> {
        if message.object == self.wm_base && message.opcode == 0 {
            let mut args = Args::new(&message.body);
            let serial = args.uint();
            self.send(Writer::new(self.wm_base, 3).uint(serial).finish())?;
        }
        Ok(())
    }

    fn make_buffer(&mut self) -> io::Result<()> {
        let size = (WIDTH * HEIGHT * 4) as i64;
        let fd = unsafe { libc::memfd_create(c"aixodia-dialog".as_ptr(), 0) };
        let fd = if fd >= 0 {
            fd
        } else {
            // An older kernel without memfd: an unlinked temp file mmaps
            // just as well for a buffer that lives only here.
            let path = std::env::temp_dir().join(format!("aixodia-dialog-{}", std::process::id()));
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)?;
            std::fs::remove_file(&path)?;
            file.into_raw_fd()
        };
        if unsafe { libc::ftruncate(fd, size as libc::off_t) } != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        self.pool_fd = fd;
        self.pixels = ptr.cast::<u8>();
        self.pixels_len = size as usize;
        self.pool = self.alloc();
        self.send(
            Writer::new(self.shm, 0)
                .object(self.pool)
                .fd(fd)
                .int(size as i32)
                .finish(),
        )?;
        self.buffer_id = self.alloc();
        self.send(
            Writer::new(self.pool, 0)
                .object(self.buffer_id)
                .int(0)
                .int(WIDTH as i32)
                .int(HEIGHT as i32)
                .int((WIDTH * 4) as i32)
                .uint(0)
                .finish(),
        )?;
        self.buffer_released = true;
        Ok(())
    }

    fn redraw(&mut self, phase: Phase, started: Instant) -> io::Result<()> {
        if !self.buffer_released {
            self.dirty = true;
            return Ok(());
        }
        let slice = unsafe {
            std::slice::from_raw_parts_mut(
                self.pixels.cast::<u32>(),
                self.pixels_len / std::mem::size_of::<u32>(),
            )
        };
        render(
            slice,
            phase,
            self.hover,
            started.elapsed().as_millis() as u64,
            &self.install_status,
        );
        self.send(
            Writer::new(self.surface, 1)
                .object(self.buffer_id)
                .int(0)
                .int(0)
                .finish(),
        )?;
        self.send(
            Writer::new(self.surface, 2)
                .int(0)
                .int(0)
                .int(WIDTH as i32)
                .int(HEIGHT as i32)
                .finish(),
        )?;
        self.send(Writer::new(self.surface, 6).finish())?;
        self.buffer_released = false;
        self.dirty = false;
        Ok(())
    }

    fn close(&mut self) {
        let _ = self.send(Writer::new(self.toplevel, 0).finish());
        let _ = self.send(Writer::new(self.xdg_surface, 0).finish());
        let _ = self.send(Writer::new(self.surface, 0).finish());
        if !self.pixels.is_null() {
            unsafe {
                libc::munmap(self.pixels.cast::<libc::c_void>(), self.pixels_len);
            }
            self.pixels = std::ptr::null_mut();
        }
        if self.pool_fd >= 0 {
            unsafe {
                libc::close(self.pool_fd);
            }
            self.pool_fd = -1;
        }
    }

    fn run(&mut self, runtime_dir: &Path) -> bool {
        if let Err(err) = self.open_window().and_then(|()| self.make_buffer()) {
            // A half-open window (opened, buffer failed) is closed again
            // instead of leaking its objects and pool fd into a retry.
            self.close();
            tracing::warn!("desktop: the install prompt could not open: {err}");
            return false;
        }
        let started = Instant::now();
        let mut phase = Phase::Ask;
        let mut child: Option<std::process::Child> = None;
        let mut outcome = false;
        loop {
            // The installer's result is taken before any socket wait, so
            // a socket failure at the very moment it exits cannot lose a
            // successful install (and the browser launch that follows).
            if phase == Phase::Installing {
                let tail = install_log_tail(runtime_dir);
                if tail != self.install_status {
                    self.install_status = tail;
                    self.dirty = true;
                }
                if let Some(ok) = installer_finished(&mut child) {
                    outcome = ok;
                    if ok {
                        break;
                    }
                    phase = Phase::Failed;
                    self.dirty = true;
                }
            }
            if self.dirty {
                if let Err(err) = self.redraw(phase, started) {
                    tracing::warn!("desktop: the install prompt could not draw: {err}");
                    break;
                }
            }
            let input = match self.take_input(phase) {
                Ok(input) => input,
                Err(err) => {
                    tracing::warn!("desktop: the install prompt stopped listening: {err}");
                    break;
                }
            };
            if input.closed {
                break;
            }
            match phase {
                Phase::Ask => {
                    if input.escape || input.clicked == Some(Btn::Cancel) {
                        break;
                    }
                    if input.clicked == Some(Btn::Install) {
                        phase = Phase::Installing;
                        self.dirty = true;
                        child = spawn_install(runtime_dir);
                        if child.is_none() {
                            phase = Phase::Failed;
                        }
                    }
                }
                // Checked at the top of the loop, before the socket wait.
                Phase::Installing => {}
                Phase::Failed => {
                    if input.escape || input.clicked == Some(Btn::Cancel) {
                        break;
                    }
                }
            }
        }
        // If the window went away while the installer was still running,
        // its result still decides: wait for it on this dedicated thread
        // rather than dropping the child and reporting a failure for an
        // install that went on to succeed (leaving a zombie behind).
        if let Some(mut child) = child.take() {
            outcome = matches!(child.wait(), Ok(status) if status.success());
        }
        self.close();
        outcome
    }

    /// Read one batch of window messages and report what they asked for.
    ///
    /// Drawing is not done from here: the caller redraws at the top of its
    /// loop, so a message that only moves the pointer does not paint a frame
    /// per event.
    fn take_input(&mut self, phase: Phase) -> io::Result<Input> {
        let messages = self.poll(Duration::from_millis(100))?;
        let mut input = Input::default();
        for message in &messages {
            self.apply(message, phase, &mut input);
        }
        Ok(input)
    }

    /// One window message: frame callbacks, pointer movement, a click, a key.
    fn apply(&mut self, message: &Event, phase: Phase, input: &mut Input) {
        if message.object == self.buffer_id && message.opcode == 0 {
            self.buffer_released = true;
            self.dirty = true;
            return;
        }
        if message.object == self.wm_base && message.opcode == 0 {
            let _ = self.handle_prelude(message);
            return;
        }
        if message.object == self.xdg_surface && message.opcode == 0 {
            let mut args = Args::new(&message.body);
            let serial = args.uint();
            let _ = self.send(Writer::new(self.xdg_surface, 4).uint(serial).finish());
            self.dirty = true;
            return;
        }
        if message.object == self.toplevel && message.opcode == 1 {
            input.closed = true;
            return;
        }
        if message.object == self.pointer && (message.opcode == 2 || message.opcode == 0) {
            // wl_pointer.enter is (serial, surface, x, y) but motion is
            // (time, x, y): one fewer uint. Reading motion with enter's
            // shape shifted the coordinates — the x read here was the real
            // y and y read past the end as 0 — so taps never landed on a
            // button (hover and clicks both missed, every time).
            let mut args = Args::new(&message.body);
            let _first = args.uint();
            if message.opcode == 0 {
                let _surface = args.uint();
            }
            let x = args.fixed();
            let y = args.fixed();
            self.pointer_pos = (x, y);
            let hit = hit_button(x, y, phase);
            if hit != self.hover {
                self.hover = hit;
                self.dirty = true;
            }
        } else if message.object == self.pointer && message.opcode == 3 {
            let mut args = Args::new(&message.body);
            let _serial = args.uint();
            let _time = args.uint();
            let button = args.uint();
            let state = args.uint();
            if button == 0x110 && state == 1 {
                input.clicked = hit_button(self.pointer_pos.0, self.pointer_pos.1, phase);
            }
        } else if message.object == self.keyboard && message.opcode == 3 {
            let mut args = Args::new(&message.body);
            let _serial = args.uint();
            let _time = args.uint();
            let key = args.uint();
            let state = args.uint();
            if state == 1 {
                if key == 9 {
                    input.escape = true;
                } else if key == 36 || key == 104 {
                    input.clicked = Some(match phase {
                        Phase::Ask => Btn::Install,
                        Phase::Failed => Btn::Cancel,
                        Phase::Installing => Btn::Cancel,
                    });
                }
            }
        }
    }
}

/// What a batch of window messages asked the dialog to do.
#[derive(Default)]
struct Input {
    clicked: Option<Btn>,
    escape: bool,
    /// The window manager closed the window.
    closed: bool,
}

/// The last non-empty line of the installer log (bounded read from the
/// tail), for the Installing page. Empty while there is nothing yet.
fn install_log_tail(runtime_dir: &Path) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let path = runtime_dir.join("browser-install.log");
    let Ok(mut file) = std::fs::File::open(&path) else {
        return String::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return String::new();
    };
    let take = len.min(8192);
    if file.seek(SeekFrom::Start(len - take)).is_err() {
        return String::new();
    }
    let mut buf = vec![0u8; take as usize];
    if file.read_exact(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The installer's result, if it has one. `None` means it is still running.
fn installer_finished(child: &mut Option<std::process::Child>) -> Option<bool> {
    match child.as_mut() {
        Some(child) => match child.try_wait() {
            Ok(Some(status)) => Some(status.success()),
            Ok(None) => None,
            Err(_) => Some(false),
        },
        None => Some(false),
    }
}

const WIDTH: u32 = 640;
const HEIGHT: u32 = 300;
const INSTALL_RECT: (i32, i32, i32, i32) = (24, 232, 280, 44);
const CANCEL_RECT: (i32, i32, i32, i32) = (336, 232, 280, 44);

fn hit_button(x: f64, y: f64, phase: Phase) -> Option<Btn> {
    let inside = |rect: (i32, i32, i32, i32)| {
        let (rx, ry, w, h) = rect;
        x >= rx as f64 && x < (rx + w) as f64 && y >= ry as f64 && y < (ry + h) as f64
    };
    match phase {
        Phase::Ask => {
            if inside(INSTALL_RECT) {
                Some(Btn::Install)
            } else if inside(CANCEL_RECT) {
                Some(Btn::Cancel)
            } else {
                None
            }
        }
        Phase::Installing => None,
        Phase::Failed => {
            if inside(CANCEL_RECT) {
                Some(Btn::Cancel)
            } else {
                None
            }
        }
    }
}

const BG: u32 = 0xFF23_252B;
const BORDER: u32 = 0xFF45_4B57;
const TEXT: u32 = 0xFFE8_EBF0;
const SUBTEXT: u32 = 0xFFB9_C0CC;
const ACCENT: u32 = 0xFF3D_7BFF;
const ACCENT_HOVER: u32 = 0xFF5B_8EFF;
const BTN_BG: u32 = 0xFF38_3E48;
const BTN_BG_HOVER: u32 = 0xFF45_4C59;

fn fill_rect(px: &mut [u32], w: u32, x: i32, y: i32, rw: i32, rh: i32, color: u32) {
    let x0 = x.max(0) as u32;
    let y0 = y.max(0) as u32;
    let x1 = (x + rw).min(w as i32).max(0) as u32;
    let y1 = (y + rh).min(HEIGHT as i32).max(0) as u32;
    for row in y0..y1 {
        for col in x0..x1 {
            px[(row * w + col) as usize] = color;
        }
    }
}

fn border_rect(px: &mut [u32], w: u32, x: i32, y: i32, rw: i32, rh: i32, color: u32) {
    fill_rect(px, w, x, y, rw, 2, color);
    fill_rect(px, w, x, y + rh - 2, rw, 2, color);
    fill_rect(px, w, x, y, 2, rh, color);
    fill_rect(px, w, x + rw - 2, y, 2, rh, color);
}

fn draw_text(px: &mut [u32], w: u32, mut x: i32, y: i32, scale: i32, color: u32, text: &str) {
    for ch in text.chars() {
        let glyph = glyph_for(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..8 {
                if bits >> (7 - col) & 1 == 1 {
                    fill_rect(
                        px,
                        w,
                        x + (col as i32) * scale,
                        y + (row as i32) * scale,
                        scale,
                        scale,
                        color,
                    );
                }
            }
        }
        x += 8 * scale;
    }
}

fn text_width(text: &str, scale: i32) -> i32 {
    text.chars().count() as i32 * 8 * scale
}

fn draw_centered_in_rect(
    px: &mut [u32],
    w: u32,
    rect: (i32, i32, i32, i32),
    scale: i32,
    color: u32,
    text: &str,
) {
    let (rx, ry, rw, rh) = rect;
    let x = rx + (rw - text_width(text, scale)) / 2;
    let y = ry + (rh - 8 * scale) / 2;
    draw_text(px, w, x, y, scale, color, text);
}

fn render(px: &mut [u32], phase: Phase, hover: Option<Btn>, elapsed_ms: u64, install_status: &str) {
    fill_rect(px, WIDTH, 0, 0, WIDTH as i32, HEIGHT as i32, BG);
    border_rect(
        px,
        WIDTH,
        8,
        8,
        (WIDTH - 16) as i32,
        (HEIGHT - 16) as i32,
        BORDER,
    );
    match phase {
        Phase::Ask => {
            draw_text(px, WIDTH, 28, 30, 2, TEXT, "INSTALL CHROMIUM?");
            let lines = [
                "NO BROWSER IS INSTALLED",
                "ON THIS MACHINE.",
                "CHROMIUM CAN BE INSTALLED NOW.",
                "IT TAKES A MINUTE OR TWO.",
            ];
            for (i, line) in lines.iter().enumerate() {
                draw_text(px, WIDTH, 28, 84 + i as i32 * 26, 2, SUBTEXT, line);
            }
            let (ix, iy, iw, ih) = INSTALL_RECT;
            fill_rect(
                px,
                WIDTH,
                ix,
                iy,
                iw,
                ih,
                if hover == Some(Btn::Install) {
                    ACCENT_HOVER
                } else {
                    ACCENT
                },
            );
            draw_centered_in_rect(px, WIDTH, INSTALL_RECT, 2, TEXT, "INSTALL");
            let (cx, cy, cw, ch) = CANCEL_RECT;
            fill_rect(
                px,
                WIDTH,
                cx,
                cy,
                cw,
                ch,
                if hover == Some(Btn::Cancel) {
                    BTN_BG_HOVER
                } else {
                    BTN_BG
                },
            );
            draw_centered_in_rect(px, WIDTH, CANCEL_RECT, 2, TEXT, "NOT NOW");
        }
        Phase::Installing => {
            draw_text(px, WIDTH, 28, 30, 2, TEXT, "INSTALLING CHROMIUM");
            let dots = ".".repeat((elapsed_ms / 500 % 3 + 1) as usize);
            draw_text(px, WIDTH, 28, 84, 2, SUBTEXT, &format!("PLEASE WAIT{dots}"));
            // No progress bar: apt gives no percentage, and a bar cycling on
            // elapsed time read as "hung" for the whole install. The last
            // installer log line below is the real state.
            if !install_status.is_empty() {
                let shown: String = install_status
                    .chars()
                    .rev()
                    .take(36)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                draw_text(px, WIDTH, 28, 140, 2, TEXT, &shown);
            }
        }
        Phase::Failed => {
            draw_text(px, WIDTH, 28, 30, 2, TEXT, "INSTALL FAILED");
            draw_text(px, WIDTH, 28, 84, 2, SUBTEXT, "SEE BROWSER-INSTALL.LOG");
            let (cx, cy, cw, ch) = CANCEL_RECT;
            fill_rect(
                px,
                WIDTH,
                cx,
                cy,
                cw,
                ch,
                if hover == Some(Btn::Cancel) {
                    BTN_BG_HOVER
                } else {
                    BTN_BG
                },
            );
            draw_centered_in_rect(px, WIDTH, CANCEL_RECT, 2, TEXT, "OK");
        }
    }
}

fn spawn_install(runtime_dir: &Path) -> Option<std::process::Child> {
    let command = install_command()?;
    let log_path = runtime_dir.join("browser-install.log");
    let log = std::fs::File::create(&log_path).ok()?;
    let err = log.try_clone().ok()?;
    let child = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&command)
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(err)
        .spawn()
        .ok()?;
    tracing::info!(
        "desktop: installing a browser ({command}); log {}",
        log_path.display()
    );
    Some(child)
}

fn install_command() -> Option<String> {
    let os_release = std::fs::read_to_string("/etc/os-release").ok()?;
    let field = |key: &str| -> String {
        os_release
            .lines()
            .find_map(|line| {
                line.strip_prefix(&format!("{key}="))
                    .map(|value| value.trim().trim_matches('"').to_string())
            })
            .unwrap_or_default()
    };
    let id = field("ID");
    let like = field("ID_LIKE");
    let sudo = if unsafe { libc::getuid() } == 0 {
        String::new()
    } else if super::on_path("sudo", &std::env::var_os("PATH")?) {
        "sudo -n ".to_string()
    } else {
        return None;
    };
    let has = |needle: &str| id == needle || like.split_whitespace().any(|part| part == needle);
    if has("debian") || has("ubuntu") || has("linuxmint") || has("pop") || has("raspbian") {
        Some(format!(
            "{sudo}apt-get update && {sudo}apt-get install -y chromium"
        ))
    } else if has("arch") || has("manjaro") || has("endeavouros") {
        Some(format!("{sudo}pacman -Sy --noconfirm chromium"))
    } else if has("fedora") || has("rhel") || has("centos") || has("rocky") || has("almalinux") {
        Some(format!("{sudo}dnf install -y chromium"))
    } else if has("alpine") {
        Some(format!("{sudo}apk add chromium"))
    } else if id.starts_with("opensuse") || has("suse") || has("sles") {
        Some(format!("{sudo}zypper install -y chromium"))
    } else {
        None
    }
}

/// One 8x8 glyph per row byte, most-significant bit at the left. Lowercase
/// is drawn as its uppercase — the dialog only ever shows capital text.
fn glyph_for(ch: char) -> [u8; 8] {
    match ch.to_ascii_uppercase() {
        ' ' => [0; 8],
        '!' => [0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x18, 0x00],
        '?' => [0x3C, 0x42, 0x06, 0x0C, 0x18, 0x00, 0x18, 0x00],
        '.' => [0, 0, 0, 0, 0, 0, 0x18, 0x18],
        ',' => [0, 0, 0, 0, 0, 0x18, 0x18, 0x08],
        ':' => [0, 0x18, 0x18, 0, 0, 0x18, 0x18, 0],
        '-' => [0, 0, 0, 0x7E, 0x7E, 0, 0, 0],
        '/' => [0x02, 0x04, 0x04, 0x08, 0x10, 0x20, 0x20, 0x40],
        '(' => [0x06, 0x0C, 0x18, 0x18, 0x18, 0x18, 0x0C, 0x06],
        ')' => [0x60, 0x30, 0x18, 0x18, 0x18, 0x18, 0x30, 0x60],
        '+' => [0, 0x18, 0x18, 0x7E, 0x7E, 0x18, 0x18, 0],
        '0' => [0x3C, 0x66, 0x6E, 0x7E, 0x76, 0x66, 0x3C, 0x00],
        '1' => [0x18, 0x38, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        '2' => [0x3C, 0x66, 0x06, 0x0C, 0x18, 0x30, 0x7E, 0x00],
        '3' => [0x3C, 0x66, 0x06, 0x1C, 0x06, 0x66, 0x3C, 0x00],
        '4' => [0x0C, 0x1C, 0x3C, 0x6C, 0x7E, 0x0C, 0x0C, 0x00],
        '5' => [0x7E, 0x60, 0x7C, 0x06, 0x06, 0x66, 0x3C, 0x00],
        '6' => [0x3C, 0x66, 0x60, 0x7C, 0x66, 0x66, 0x3C, 0x00],
        '7' => [0x7E, 0x06, 0x0C, 0x18, 0x18, 0x18, 0x18, 0x00],
        '8' => [0x3C, 0x66, 0x66, 0x3C, 0x66, 0x66, 0x3C, 0x00],
        '9' => [0x3C, 0x66, 0x66, 0x66, 0x3E, 0x06, 0x3C, 0x00],
        'A' => [0x3C, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00],
        'B' => [0x7C, 0x66, 0x66, 0x7C, 0x66, 0x66, 0x7C, 0x00],
        'C' => [0x3C, 0x66, 0x60, 0x60, 0x60, 0x66, 0x3C, 0x00],
        'D' => [0x78, 0x6C, 0x66, 0x66, 0x66, 0x6C, 0x78, 0x00],
        'E' => [0x7E, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x7E, 0x00],
        'F' => [0x7E, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x60, 0x00],
        'G' => [0x3C, 0x66, 0x60, 0x6E, 0x66, 0x66, 0x3C, 0x00],
        'H' => [0x66, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00],
        'I' => [0x3E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3E, 0x00],
        'J' => [0x07, 0x06, 0x06, 0x06, 0x06, 0x66, 0x3C, 0x00],
        'K' => [0x66, 0x6C, 0x78, 0x70, 0x78, 0x6C, 0x66, 0x00],
        'L' => [0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x7E, 0x00],
        'M' => [0x66, 0x77, 0x7F, 0x6B, 0x63, 0x63, 0x63, 0x00],
        'N' => [0x66, 0x66, 0x76, 0x7E, 0x6E, 0x66, 0x66, 0x00],
        'O' => [0x3C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00],
        'P' => [0x7C, 0x66, 0x66, 0x7C, 0x60, 0x60, 0x60, 0x00],
        'Q' => [0x3C, 0x66, 0x66, 0x66, 0x6A, 0x66, 0x3E, 0x02],
        'R' => [0x7C, 0x66, 0x66, 0x7C, 0x6C, 0x66, 0x66, 0x00],
        'S' => [0x3C, 0x66, 0x60, 0x3C, 0x06, 0x66, 0x3C, 0x00],
        'T' => [0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00],
        'U' => [0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00],
        'V' => [0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x18, 0x00],
        'W' => [0x63, 0x63, 0x63, 0x6B, 0x77, 0x77, 0x63, 0x00],
        'X' => [0x66, 0x3C, 0x18, 0x18, 0x18, 0x3C, 0x66, 0x00],
        'Y' => [0x66, 0x66, 0x3C, 0x18, 0x18, 0x18, 0x18, 0x00],
        'Z' => [0x7E, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x7E, 0x00],
        _ => [0x3C, 0x66, 0x06, 0x0C, 0x18, 0x00, 0x18, 0x00],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_glyph_the_dialog_uses_has_pixels() {
        for text in [
            "INSTALL CHROMIUM?",
            "NO BROWSER IS INSTALLED",
            "ON THIS MACHINE.",
            "CHROMIUM CAN BE INSTALLED NOW.",
            "IT TAKES A MINUTE OR TWO.",
            "INSTALLING CHROMIUM",
            "PLEASE WAIT...",
            "INSTALL FAILED",
            "SEE BROWSER-INSTALL.LOG",
            "INSTALL",
            "NOT NOW",
            "OK",
        ] {
            for ch in text.chars() {
                if ch == ' ' {
                    continue;
                }
                assert!(
                    glyph_for(ch).iter().any(|row| *row != 0),
                    "glyph for {ch:?} is empty"
                );
            }
        }
    }

    #[test]
    fn buttons_hit_test_by_phase() {
        assert_eq!(hit_button(30.0, 240.0, Phase::Ask), Some(Btn::Install));
        assert_eq!(hit_button(400.0, 240.0, Phase::Ask), Some(Btn::Cancel));
        assert_eq!(hit_button(320.0, 240.0, Phase::Ask), None);
        assert_eq!(hit_button(30.0, 240.0, Phase::Installing), None);
        assert_eq!(hit_button(400.0, 240.0, Phase::Failed), Some(Btn::Cancel));
        assert_eq!(hit_button(30.0, 240.0, Phase::Failed), None);
    }

    #[test]
    fn the_ask_state_paints_title_body_and_buttons() {
        let mut px = vec![BG; (WIDTH * HEIGHT) as usize];
        render(&mut px, Phase::Ask, None, 0, "");
        let at = |x: u32, y: u32| px[(y * WIDTH + x) as usize];
        // Title strokes somewhere in the top band.
        assert!(
            (28..48).any(|y| (0..WIDTH).any(|x| at(x, y) == TEXT)),
            "title text was not painted"
        );
        // Inside the install button but clear of its label: the accent fill.
        // (30, 238) is top-left inside the rect; the label starts lower.
        assert_eq!(at(30, 238), ACCENT);
        // Inside the cancel button, same geometry.
        assert_eq!(at(342, 238), BTN_BG);
        // Each label is painted inside its own button: label-coloured
        // pixels in the button row stay within the two button rects, and
        // the gap between them carries none. Centring on the whole window
        // instead would draw both labels over the gap, overlapping.
        let in_button = |x: u32| {
            let x = x as i32;
            (INSTALL_RECT.0..INSTALL_RECT.0 + INSTALL_RECT.2).contains(&x)
                || (CANCEL_RECT.0..CANCEL_RECT.0 + CANCEL_RECT.2).contains(&x)
        };
        for rect in [INSTALL_RECT, CANCEL_RECT] {
            assert!(
                (rect.1 as u32..(rect.1 + rect.3) as u32)
                    .any(|y| ((rect.0) as u32..(rect.0 + rect.2) as u32).any(|x| at(x, y) == TEXT)),
                "button label was not painted inside {rect:?}"
            );
        }
        assert!(
            (232..276).all(|y| (0..WIDTH).all(|x| at(x, y) != TEXT || in_button(x))),
            "a button label spilled out of its button"
        );
        // A body glyph pixel is the subtext colour.
        assert!(
            (84..104).any(|y| (0..WIDTH).any(|x| at(x, y) == SUBTEXT)),
            "body text was not painted"
        );
    }

    #[test]
    fn the_installing_state_paints_the_installer_status_not_a_bar() {
        let mut px = vec![BG; (WIDTH * HEIGHT) as usize];
        render(
            &mut px,
            Phase::Installing,
            None,
            800,
            "Setting up chromium (1:156.0) ...",
        );
        let at = |x: u32, y: u32| px[(y * WIDTH + x) as usize];
        // No fake bar: no accent-coloured pixel anywhere (the bar was the
        // only ACCENT user on this page).
        assert!(
            (0..WIDTH).all(|x| (0..HEIGHT).all(|y| at(x, y) != ACCENT)),
            "a fake progress bar was painted"
        );
        // The real installer status line is painted instead.
        assert!(
            (140..164).any(|y| (0..WIDTH).any(|x| at(x, y) == TEXT)),
            "installer status text was not painted"
        );
    }
}

#[cfg(test)]
mod tap_tests {
    use super::*;
    use crate::frame::Button;
    use crate::wayland::{Pane, SOCKET};

    /// Runs the whole dialog against a fake apt-get that exits `apt_exit`,
    /// taps INSTALL, then (on failure) taps OK on the Failed page.
    /// Returns (dialog outcome, recorded apt-get calls).
    fn run_dialog(apt_exit: i32, tap_ok_after_failure: bool) -> (bool, String) {
        // These tests mutate the process PATH (the fake apt-get), so they
        // must not run concurrently with each other.
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = std::env::temp_dir().join(format!(
            "aixodia-dialog-tap-{}-{}-{:?}",
            std::process::id(),
            apt_exit,
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        let fakebin = scratch.join("bin");
        std::fs::create_dir_all(&fakebin).unwrap();
        let record = scratch.join("apt-calls.txt");
        let apt = fakebin.join("apt-get");
        std::fs::write(
            &apt,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\ncase \"$1\" in update) exit 0;; *) exit {};; esac\n",
                record.display(),
                apt_exit
            ),
        )
        .unwrap();
        // The install command prefixes `sudo -n` off-root; a fake sudo that
        // just execs its arguments keeps the fake apt-get in charge there
        // too (real sudo would reset PATH to its secure_path and run the
        // real apt-get — the test would hang for minutes on a runner).
        let sudo = fakebin.join("sudo");
        std::fs::write(
            &sudo,
            "#!/bin/sh\nif [ \"$1\" = \"-n\" ]; then shift; fi\nexec \"$@\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&apt, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let saved_path = std::env::var_os("PATH");
        std::env::set_var(
            "PATH",
            format!(
                "{}:{}",
                fakebin.display(),
                saved_path.as_deref().unwrap_or_default().to_string_lossy()
            ),
        );

        let pane = Pane::open(1280, 720).expect("pane opens");
        let runtime = pane.dir().clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let dir_for_thread = runtime.clone();
        std::thread::spawn(move || {
            let _ = tx.send(prompt_and_install(&dir_for_thread, SOCKET));
        });
        // Wait until the dialog window is actually mapped (shown), rather
        // than a fixed sleep: on a loaded runner the handshake+first frame
        // can pass 900ms, and a tap before mapping hits nothing at all.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while pane.shown_windows() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        // Tap the middle of the INSTALL button (rect 24,232,280x44 in a
        // 640x300 window at the desktop origin).
        pane.move_pointer(164, 254);
        pane.button(Button::Left, true);
        std::thread::sleep(Duration::from_millis(150));
        pane.button(Button::Left, false);

        if tap_ok_after_failure {
            // apt-get failed: the dialog lands on Failed, whose only button
            // is OK at the CANCEL_RECT (336,232,280x44). Give the install a
            // moment to fail, then tap it.
            std::thread::sleep(Duration::from_secs(2));
            pane.move_pointer(476, 254);
            pane.button(Button::Left, true);
            std::thread::sleep(Duration::from_millis(150));
            pane.button(Button::Left, false);
        }

        let outcome = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("dialog thread finished");
        if let Some(saved) = saved_path {
            std::env::set_var("PATH", saved);
        }
        let calls = std::fs::read_to_string(&record).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&scratch);
        (outcome, calls)
    }

    #[test]
    fn tapping_install_spawns_the_installer() {
        let (outcome, calls) = run_dialog(0, false);
        assert!(outcome, "the dialog reports a successful install");
        assert!(calls.contains("update"), "apt-get update ran: {calls}");
        assert!(calls.contains("install"), "apt-get install ran: {calls}");
    }

    #[test]
    fn a_failed_install_lands_on_the_failed_page_and_ok_closes_it() {
        let (outcome, calls) = run_dialog(1, true);
        assert!(!outcome, "a failed install reports failure, not success");
        assert!(
            calls.contains("install"),
            "apt-get install was tried: {calls}"
        );
    }
}
