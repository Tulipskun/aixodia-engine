//! The compositor's state: every object a client holds, and what each opcode does.
//!
//! Wayland's shape is here. A client binds globals, creates surfaces, says "here
//! is a buffer" and commits; the compositor answers a commit with a configure
//! (that is the size the window will be) and, when a picture is on the screen,
//! with a frame callback. Input goes the other way: the compositor sends enter,
//! motion, button and key events to the surface under the pointer or holding the
//! focus, each with a serial the client can quote back.
//!
//! No picture is copied through a socket here: `shm` maps the client's own pages
//! and `compose` blits them into the frame the engine encodes.

use std::collections::HashMap;

use crate::keymap;
use crate::protocol::{Args, Writer};
use crate::server::{Client, Interface, GLOBALS};
use crate::shm::{Buffer, Pool, Target, ARGB8888, XRGB8888};

/// A window as the compositor knows it: one toplevel surface that has been
/// committed with a buffer, and where it sits.
#[derive(Debug, Clone)]
pub struct Window {
    pub client: usize,
    pub surface: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub title: String,
    pub app_id: String,
    /// False until a buffer has been committed: an unmapped window is not drawn.
    pub mapped: bool,
    /// The client's own bounds of the visible window, in surface coordinates.
    ///
    /// A client that draws its own decorations keeps a shadow margin in its
    /// buffer, outside the window, and names the window's real bounds with
    /// `xdg_toplevel.set_window_geometry`. Sizing the window from the buffer
    /// let the margin travel with it: a maximized browser came out wider than
    /// the screen and its window controls went past the right edge.
    pub geometry: Option<(i32, i32, u32, u32)>,
}

impl Window {
    /// How far the buffer's own (0, 0) sits from the window's top-left: the
    /// shadow margin a self-decorating client keeps in its buffer, or zero for
    /// a client that does not send a geometry.
    fn surface_margin(&self) -> (i32, i32) {
        self.geometry
            .map(|(gx, gy, _, _)| (gx, gy))
            .unwrap_or((0, 0))
    }
}

/// What one object id means on one connection.
pub enum Object {
    Display,
    Registry,
    Callback,
    Compositor,
    Surface(Surface),
    Region,
    Shm,
    ShmPool(Pool),
    Buffer(Buffer),
    Seat,
    Pointer,
    Keyboard,
    Touch,
    Output,
    DataDeviceManager(u32),
    DataDevice,
    DataSource(u32),
    XdgWmBase,
    Positioner(Positioner),
    XdgSurface {
        surface: u32,
        window: Option<usize>,
        /// False until the first configure has gone out. The protocol puts that
        /// configure in answer to the client's initial commit, and a client that
        /// is configured before it ever committed is being answered before it
        /// asked.
        configured: bool,
        /// The client's declared window bounds, often set before its first
        /// commit: no window record exists yet, so the geometry waits here for
        /// reconcile to carry it across.
        geometry: Option<(i32, i32, u32, u32)>,
    },
    XdgToplevel {
        xdg_surface: u32,
        title: String,
        app_id: String,
    },
    XdgPopup {
        xdg_surface: u32,
    },
    Subcompositor,
    Subsurface {
        surface: u32,
        parent: u32,
    },
    TextInputManager,
    TextInput {
        /// True between `enable` and `disable`: the client has a text field
        /// waiting for characters.
        enabled: bool,
        /// The surface this input method was last told it was over, so `enter`
        /// and `leave` are said once each and not once per commit.
        told: Option<u32>,
        /// What `enable` or `disable` has asked for, applied on the next
        /// `commit`. The protocol double-buffers state.
        pending_enabled: bool,
        /// Commits since this text input was created. `done` must carry this
        /// count as its serial — the protocol says the serial is the number of
        /// commits issued so far, not a compositor serial. A client that reads a
        /// different number takes the state as stale and must resend it after
        /// the matching `done`, which for a browser is a state that never
        /// settles.
        commits: u32,
    },
}

impl Object {
    fn interface(&self) -> Interface {
        match self {
            Self::Display => Interface::Display,
            Self::Registry => Interface::Registry,
            Self::Callback => Interface::Callback,
            Self::Compositor => Interface::Compositor,
            Self::Surface(_) => Interface::Surface,
            Self::Region => Interface::Region,
            Self::Shm => Interface::Shm,
            Self::ShmPool(_) => Interface::ShmPool,
            Self::Buffer(_) => Interface::Buffer,
            Self::Seat => Interface::Seat,
            Self::Pointer => Interface::Pointer,
            Self::Keyboard => Interface::Keyboard,
            Self::Touch => Interface::Touch,
            Self::Output => Interface::Output,
            Self::DataDeviceManager(_) => Interface::DataDeviceManager,
            Self::DataDevice => Interface::DataDevice,
            Self::DataSource(_) => Interface::DataSource,
            Self::XdgWmBase => Interface::XdgWmBase,
            Self::Positioner(_) => Interface::Positioner,
            Self::XdgSurface { .. } => Interface::XdgSurface,
            Self::XdgToplevel { .. } => Interface::XdgToplevel,
            Self::XdgPopup { .. } => Interface::XdgPopup,
            Self::Subcompositor => Interface::Subcompositor,
            Self::Subsurface { .. } => Interface::Subsurface,
            Self::TextInputManager => Interface::TextInputManager,
            Self::TextInput { .. } => Interface::TextInput,
        }
    }
}

/// Where a popup asked to be, in the terms the protocol gives.
///
/// A positioner is a form the client fills in: a rectangle to hang the popup off,
/// the size it wants, and an offset. Only the parts that decide *where* a popup
/// lands are kept; the gravity and constraint words are read and not remembered,
/// because this compositor has one screen and no edges to slide away from.
#[derive(Default, Clone, Copy, Debug)]
pub struct Positioner {
    pub anchor: (i32, i32, i32, i32),
    pub size: (i32, i32),
    pub offset: (i32, i32),
}

/// A menu or a dropdown: a surface that belongs to another surface, not to the
/// list of windows.
///
/// Chrome's address bar suggestions are a popup. Without one, the browser has no
/// place to put them and, measured here, died with a SIGSEGV while typing into an
/// omnibox that had opened one.
#[derive(Clone, Debug)]
pub struct Popup {
    pub client: usize,
    /// The `xdg_popup` object itself: the popup is configured through this, the
    /// surface through its `xdg_surface`.
    pub object: u32,
    pub surface: u32,
    pub xdg_surface: u32,
    pub parent: u32,
    pub positioner: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub mapped: bool,
}

/// What a surface has been told, and what it has not yet shown.
#[derive(Default)]
pub struct Surface {
    /// The buffer attached and waiting for a commit.
    pub pending_buffer: Option<u32>,
    /// The buffer on the screen now.
    pub buffer: Option<u32>,
    pub width: u32,
    pub height: u32,
    /// Callbacks waiting for the next frame, as ids on this connection.
    pub frame_callbacks: Vec<u32>,
    pub scale: i32,
    pub window: Option<usize>,
    /// False until the surface has been told which output it is on.
    pub entered: bool,
    /// Where the committed buffer's own (0, 0) sits on the surface, as the
    /// client asked with `wl_surface.attach`'s x and y. A client that draws
    /// its own decorations attaches a buffer wider than the window and a
    /// negative offset, so the shadow margin hangs outside the surface.
    pub attach: (i32, i32),
    /// The attach offset waiting for the next commit.
    pub pending_attach: (i32, i32),
}

/// One connection and the objects it holds.
pub struct ClientState {
    pub client: Client,
    pub objects: HashMap<u32, Object>,
}

/// The pointer, as the compositor sees it.
#[derive(Debug, Default, Clone, Copy)]
pub struct Pointer {
    pub x: f64,
    pub y: f64,
    /// The surface the pointer is over, and the client that owns it.
    pub over: Option<(usize, u32)>,
    /// The `xdg_popup` that holds an explicit grab, if one does. A click
    /// outside it dismisses the popup, which is the protocol's rule and the
    /// browser's way of closing its address-bar suggestions.
    pub grab: Option<u32>,
    /// The surface that received the first button press, and every button
    /// still held. Wayland gives the pointer an implicit grab for the length
    /// of a button press: motion and release go to that surface even when the
    /// finger has left it. Without this, dragging a window stops the moment
    /// the pointer crosses its edge — the client gets a leave instead of the
    /// rest of the drag.
    pub button_grab: Option<(usize, u32)>,
    pub buttons_down: u32,
    button_grab_serial: u32,
    /// A data source started during the current implicit grab.
    pub(crate) drag_source: Option<u32>,
    /// The cursor the client under the pointer asked us to draw.
    pub cursor: Option<PointerCursor>,
}

/// A cursor a client set on the pointer: which surface holds its pixels, and
/// which pixel of that surface sits on the pointer.
#[derive(Debug, Clone, Copy)]
pub struct PointerCursor {
    pub client: usize,
    pub surface: u32,
    pub hot_x: i32,
    pub hot_y: i32,
}

/// The pixels of the cursor on screen, and where they point.
///
/// A viewer draws this itself, and so does the app: the shape is the only honest
/// answer to "can text be typed here", and a name is not available to ask for.
#[derive(Debug, Clone)]
pub struct CursorImage {
    pub serial: u64,
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    /// ARGB, premultiplied, as the client drew it.
    pub argb: Vec<u32>,
}

/// The compositor.
pub struct State {
    pub width: u32,
    pub height: u32,
    /// ARGB pixels, row-major: the picture the engine encodes.
    pub frame: Vec<u32>,
    pub clients: Vec<ClientState>,
    pub serial: u32,
    /// Bottom first.
    pub windows: Vec<Window>,
    /// Menus and dropdowns, drawn above every window.
    pub popups: Vec<Popup>,
    pub pointer: Pointer,
    /// The cursor image last committed on the pointer's surface.
    pub cursor_image: Option<CursorImage>,
    /// Set by anything that must be recomposited before the next frame.
    pub dirty: bool,
    /// The surface the keyboard types into, and the client that owns it.
    pub keyboard_focus: Option<(usize, u32)>,
    keymap: Option<std::fs::File>,
    keymap_size: u32,
    /// The modifier bits the client has been told about: bit 0 shift, 1 caps
    /// lock, 2 control, 3 alt, 6 logo — the xkb indices the keymap in `keymap`
    /// actually uses.
    pub mods: u32,
    /// Buffers to release once the client's own requests for this turn have all
    /// been read.
    ///
    /// A release is the compositor talking about a buffer the client may already
    /// have thrown away: the destroy can be sitting in the same turn's buffer,
    /// later than the commit that freed it. Sending the release mid-turn is
    /// therefore a race with the client's own words — measured as a browser
    /// dying the instant it typed, right after a release went out to an id it had
    /// recycled. Sending it at the end of the turn, once every request has been
    /// read, is the same promise kept in the right order.
    pub releases: Vec<(usize, u32)>,
    /// Counters for the log: a compositor that is asked for buffers and never
    /// commits one is a compositor whose client is stuck, and the log should say.
    pub commits: u64,
    /// When the compositor started, for the time field of input events.
    started: std::time::Instant,
    pub configures: u64,
    /// Where a click on the desktop's own launcher is announced. The compositor
    /// draws the tile; what it opens is not the compositor's to know — the pane
    /// that owns this display listens here and starts the program.
    pub launcher: Option<std::sync::mpsc::Sender<crate::desktop::App>>,
    /// The app tile the button went down on, waiting for the button to come up on
    /// that same tile. A press alone is not a click: a drag that begins on a tile
    /// is a drag.
    pressed_app: Option<crate::desktop::App>,
    /// The desktop's own menu, when it is open: where it sits, and the entries it
    /// showed when it opened. Its entries are read from the windows at that moment,
    /// so a list drawn and a list clicked are the same list.
    menu: Option<(crate::desktop::Rect, Vec<(String, crate::desktop::Entry)>)>,
}

impl State {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            frame: vec![0xff10_1a2b; (width * height) as usize],
            clients: Vec::new(),
            serial: 0,
            windows: Vec::new(),
            popups: Vec::new(),
            releases: Vec::new(),
            pointer: Pointer::default(),
            cursor_image: None,
            dirty: true,
            keyboard_focus: None,
            keymap: None,
            keymap_size: 0,
            mods: 0,
            commits: 0,
            started: std::time::Instant::now(),
            configures: 0,
            launcher: None,
            pressed_app: None,
            menu: None,
        }
    }

    /// Milliseconds since the compositor started.
    ///
    /// A key event carries a time, and a client uses it to tell a fresh press
    /// from a repeat: every event stamped zero is a client that computes a
    /// nonsense interval the first time it holds a key down.
    fn now_ms(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    pub fn add_client(&mut self, client: Client) {
        // Every connection begins with `wl_display` on id 1, and the client is
        // allowed to use it before it has been told anything.
        let mut objects = HashMap::new();
        objects.insert(crate::server::DISPLAY_ID, Object::Display);
        self.clients.push(ClientState { client, objects });
    }

    /// Handles every whole message a client has buffered.
    pub fn handle_client(&mut self, index: usize) -> std::io::Result<usize> {
        let mut handled = 0;
        while let Some((object, opcode, body)) = self.clients[index].client.next_message()? {
            self.dispatch(index, object, opcode, &body)?;
            handled += 1;
        }
        Ok(handled)
    }

    /// Routes one request to the interface that owns it.
    ///
    /// A Wayland request is an `(object, opcode)` pair, and the object decides
    /// which request table the opcode is read against. One flat match over both
    /// said that in 380 lines and put every interface within reach of every
    /// other; one method per interface keeps a request next to the state it
    /// changes.
    fn dispatch(
        &mut self,
        index: usize,
        object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        let interface = match self.clients[index].objects.get(&object) {
            Some(object) => object.interface(),
            None => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("request on unknown object {object}"),
                ))
            }
        };
        match interface {
            Interface::Display => self.display_request(index, interface, object, opcode, body),
            Interface::Registry => self.registry_request(index, interface, object, opcode, body),
            Interface::Compositor => {
                self.compositor_request(index, interface, object, opcode, body)
            }
            Interface::Shm | Interface::ShmPool => {
                self.shm_request(index, interface, object, opcode, body)
            }
            Interface::Surface => self.surface_request(index, object, opcode, body),
            Interface::Seat | Interface::Pointer => {
                self.seat_request(index, interface, object, opcode, body)
            }
            Interface::XdgWmBase => self.xdg_request(index, interface, object, opcode, body),
            Interface::XdgSurface => {
                self.xdg_surface_request(index, interface, object, opcode, body)
            }
            Interface::XdgPopup => self.popup_request(index, interface, object, opcode, body),
            Interface::Positioner => {
                self.positioner_request(index, interface, object, opcode, body)
            }
            Interface::Subcompositor | Interface::Subsurface => {
                self.subsurface_request(index, interface, object, opcode, body)
            }
            Interface::XdgToplevel => self.toplevel_request(index, interface, object, opcode, body),
            Interface::TextInputManager | Interface::TextInput => {
                self.text_input_request(index, interface, object, opcode, body)
            }
            Interface::DataDeviceManager | Interface::DataDevice | Interface::DataSource => {
                self.data_request(index, interface, object, opcode, body)
            }
            Interface::Callback => self.callback_request(index, interface, object, opcode, body),
            Interface::Buffer | Interface::Region => {
                self.destroy_request(index, interface, object, opcode, body)
            }
            other => self.ignored(other, opcode),
        }
    }

    /// A request this compositor has nothing to do with: a region's shape, a
    /// data source's offers, a keyboard release. Not its business, or answered
    /// when the object was created.
    fn ignored(&self, interface: Interface, opcode: u16) -> std::io::Result<()> {
        tracing::trace!("wayland: {} request {opcode} ignored", interface.name());
        Ok(())
    }

    /// `wl_display`: the sync pair every client starts with.
    fn display_request(
        &mut self,
        index: usize,
        interface: Interface,
        _object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::Display, 0) => {
                let callback = Args::new(body).new_id();
                self.insert(index, callback, Object::Callback);
                let serial = self.next_serial();
                self.send(index, Writer::new(callback, 0).uint(serial).finish())?;
            }
            (Interface::Display, 1) => {
                let registry = Args::new(body).new_id();
                self.insert(index, registry, Object::Registry);
                for global in GLOBALS {
                    let event = Writer::new(registry, 0)
                        .uint(global.name)
                        .string(Some(global.interface))
                        .uint(global.version)
                        .finish();
                    self.send(index, event)?;
                }
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `wl_registry`: one request, the bind that makes an object.
    fn registry_request(
        &mut self,
        index: usize,
        interface: Interface,
        _object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::Registry, 0) => {
                let mut args = Args::new(body);
                let name = args.uint();
                let interface = args.string().unwrap_or_default();
                let version = args.uint();
                let id = args.new_id();
                self.bind(index, name, &interface, version, id)?;
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `wl_compositor`: two factories, a surface and a region.
    fn compositor_request(
        &mut self,
        index: usize,
        interface: Interface,
        _object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::Compositor, 0) => {
                let surface = Args::new(body).new_id();
                self.insert(index, surface, Object::Surface(Surface::default()));
            }
            (Interface::Compositor, 1) => {
                let region = Args::new(body).new_id();
                self.insert(index, region, Object::Region);
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `wl_shm` and `wl_shm_pool`: the memory a client draws into.
    fn shm_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::Shm, 0) => {
                let mut args = Args::new(body);
                let pool = args.new_id();
                let size = args.int();
                match self.clients[index].client.take_fd() {
                    Some(fd) if size > 0 => match Pool::map(fd, size as usize) {
                        Ok(mapped) => self.insert(index, pool, Object::ShmPool(mapped)),
                        Err(err) => {
                            tracing::warn!("wayland: a client's pool could not be mapped: {err}");
                            // SAFETY: the fd came from the client and was not mapped.
                            unsafe { libc::close(fd) };
                        }
                    },
                    Some(fd) => {
                        tracing::warn!("wayland: create_pool with a size of {size}");
                        unsafe { libc::close(fd) };
                    }
                    None => tracing::warn!("wayland: create_pool without a file descriptor"),
                }
            }
            (Interface::ShmPool, 2) => {
                let mut args = Args::new(body);
                let size = args.int().max(0) as usize;
                if let Some(Object::ShmPool(pool)) = self.clients[index].objects.get_mut(&object) {
                    match pool.resize(size) {
                        Ok(mapped) if mapped < size => tracing::warn!(
                            "wayland: pool {object} asked for {size} bytes but its file holds {mapped}"
                        ),
                        Ok(_) => {}
                        Err(err) => tracing::warn!("wayland: a pool could not grow: {err}"),
                    }
                }
            }
            (Interface::ShmPool, 0) => {
                let mut args = Args::new(body);
                let id = args.new_id();
                let offset = args.int().max(0) as usize;
                let width = args.int().max(0) as u32;
                let height = args.int().max(0) as u32;
                let stride = args.int().max(0) as usize;
                let format = args.uint();
                let buffer = Buffer {
                    pool: object,
                    offset,
                    width,
                    height,
                    stride,
                    format,
                };
                let pool_size = match self.clients[index].objects.get(&object) {
                    Some(Object::ShmPool(pool)) => pool.size(),
                    _ => 0,
                };
                if offset
                    .checked_add(buffer.required_bytes())
                    .is_none_or(|end| end > pool_size)
                {
                    tracing::warn!(
                        "wayland: buffer {id} on pool {object} needs {} bytes at {offset} of a {pool_size}-byte pool",
                        buffer.required_bytes()
                    );
                } else {
                    self.insert(index, id, Object::Buffer(buffer));
                }
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `wl_seat` and `wl_pointer`: input objects and the cursor.
    fn seat_request(
        &mut self,
        index: usize,
        interface: Interface,
        _object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::Pointer, 0) => {
                let mut args = Args::new(body);
                let _serial = args.uint();
                let surface = args.object();
                let hot_x = args.int();
                let hot_y = args.int();
                self.pointer.cursor = if surface == 0 {
                    None
                } else {
                    Some(PointerCursor {
                        client: index,
                        surface,
                        hot_x,
                        hot_y,
                    })
                };
            }
            (Interface::Pointer, 1) => {
                self.pointer.cursor = None;
            }
            (Interface::Seat, 0) => {
                let pointer = Args::new(body).new_id();
                self.insert(index, pointer, Object::Pointer);
                // A pointer is only ever told it is inside a surface it is
                // actually inside: `wl_pointer.enter` cannot carry a null
                // surface, and libwayland aborts the client when a compositor
                // sends one. A pointer with nothing under it says nothing.
                if let Some((client, surface)) = self.pointer.over {
                    if client == index {
                        let serial = self.next_serial();
                        let (origin_x, origin_y) = self.surface_origin(client, surface);
                        let (x, y) = (self.pointer.x - origin_x, self.pointer.y - origin_y);
                        self.send(
                            index,
                            Writer::new(pointer, 0)
                                .uint(serial)
                                .object(surface)
                                .fixed(x)
                                .fixed(y)
                                .finish(),
                        )?;
                    }
                }
            }
            (Interface::Seat, 1) => {
                let keyboard = Args::new(body).new_id();
                self.insert(index, keyboard, Object::Keyboard);
                self.send_keymap(index, keyboard)?;
            }
            (Interface::Seat, 2) => {
                let touch = Args::new(body).new_id();
                self.insert(index, touch, Object::Touch);
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `xdg_wm_base`: the two factories for a shell object.
    fn xdg_request(
        &mut self,
        index: usize,
        interface: Interface,
        _object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::XdgWmBase, 2) => {
                let mut args = Args::new(body);
                let xdg_surface = args.new_id();
                let surface = args.object();
                self.insert(
                    index,
                    xdg_surface,
                    Object::XdgSurface {
                        surface,
                        window: None,
                        configured: false,
                        geometry: None,
                    },
                );
            }
            (Interface::XdgWmBase, 1) => {
                let positioner = Args::new(body).new_id();
                self.insert(index, positioner, Object::Positioner(Positioner::default()));
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `xdg_surface`: one window, from its first configure to its destroy.
    fn xdg_surface_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::XdgSurface, 1) => {
                let toplevel = Args::new(body).new_id();
                self.insert(
                    index,
                    toplevel,
                    Object::XdgToplevel {
                        xdg_surface: object,
                        title: String::new(),
                        app_id: String::new(),
                    },
                );
            }
            (Interface::XdgSurface, 2) => {
                let mut args = Args::new(body);
                let popup = args.new_id();
                let parent = args.object();
                let positioner = args.object();
                let _x = args.int();
                let _y = args.int();
                self.insert(
                    index,
                    popup,
                    Object::XdgPopup {
                        xdg_surface: object,
                    },
                );
                let surface = match self.clients[index].objects.get(&object) {
                    Some(Object::XdgSurface { surface, .. }) => *surface,
                    _ => return Ok(()),
                };
                self.popups.push(Popup {
                    client: index,
                    object: popup,
                    surface,
                    xdg_surface: object,
                    parent,
                    positioner,
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                    mapped: false,
                });
            }
            (Interface::XdgSurface, 3) => {
                // set_window_geometry: the visible window's bounds, in surface
                // coordinates, the client's shadow margin excluded. Chrome
                // draws a margin into its buffer and says (16, 10, w, h) here.
                // A client sets it before its first commit, when no window
                // record exists yet, so the value waits on the xdg_surface
                // object for reconcile to carry it across.
                let mut args = Args::new(body);
                let x = args.int();
                let y = args.int();
                let width = args.int();
                let height = args.int();
                if x >= 0 && y >= 0 && width > 0 && height > 0 {
                    let geometry = Some((x, y, width as u32, height as u32));
                    if let Some(Object::XdgSurface { geometry: slot, .. }) =
                        self.clients[index].objects.get_mut(&object)
                    {
                        *slot = geometry;
                        self.dirty = true;
                    }
                    if let Some(window) = self.window_of(index, object) {
                        self.windows[window].geometry = geometry;
                    }
                }
            }
            (Interface::XdgSurface, 0) => {
                self.clients[index].objects.remove(&object);
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `xdg_popup`: a menu that takes the input while it is up.
    fn popup_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        _body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::XdgPopup, 0) => {
                self.clients[index].objects.remove(&object);
                self.popups.retain(|popup| popup.object != object);
                if self.pointer.grab == Some(object) {
                    self.pointer.grab = None;
                }
                self.dirty = true;
            }
            (Interface::XdgPopup, 1) => {
                self.pointer.grab = Some(object);
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `xdg_positioner`: where a popup asked to be placed.
    fn positioner_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::Positioner, opcode) => {
                let mut args = Args::new(body);
                let mut asked = match self.clients[index].objects.get(&object) {
                    Some(Object::Positioner(positioner)) => *positioner,
                    _ => Positioner::default(),
                };
                match opcode {
                    // set_size
                    1 => asked.size = (args.int(), args.int()),
                    // set_anchor_rect
                    2 => {
                        asked.anchor = (args.int(), args.int(), args.int(), args.int());
                    }
                    // set_offset
                    6 => asked.offset = (args.int(), args.int()),
                    // destroy, and the anchor/gravity/constraint words: read, not
                    // remembered, since one screen has no edge to slide away from.
                    0 => {
                        self.clients[index].objects.remove(&object);
                        return Ok(());
                    }
                    _ => {}
                }
                self.clients[index]
                    .objects
                    .insert(object, Object::Positioner(asked));
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `wl_subcompositor` and `wl_subsurface`: a surface inside another.
    fn subsurface_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::Subcompositor, 0) => {
                self.clients[index].objects.remove(&object);
            }
            (Interface::Subcompositor, 1) => {
                let mut args = Args::new(body);
                let subsurface = args.new_id();
                let surface = args.object();
                let parent = args.object();
                self.insert(index, subsurface, Object::Subsurface { surface, parent });
            }
            (Interface::Subsurface, 0) => {
                self.clients[index].objects.remove(&object);
            }
            (Interface::Subsurface, 1..=5) => {}
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `xdg_toplevel`: the title and app id a window reports.
    fn toplevel_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::XdgToplevel, 2) => {
                let title = Args::new(body).string().unwrap_or_default();
                if let Some(window) = self.toplevel_window(index, object) {
                    self.windows[window].title = title.clone();
                }
                if let Some(Object::XdgToplevel { title: slot, .. }) =
                    self.clients[index].objects.get_mut(&object)
                {
                    *slot = title;
                }
            }
            (Interface::XdgToplevel, 3) => {
                let app_id = Args::new(body).string().unwrap_or_default();
                if let Some(window) = self.toplevel_window(index, object) {
                    self.windows[window].app_id = app_id.clone();
                }
                if let Some(Object::XdgToplevel { app_id: slot, .. }) =
                    self.clients[index].objects.get_mut(&object)
                {
                    *slot = app_id;
                }
            }
            (Interface::XdgToplevel, 0) => {
                self.clients[index].objects.remove(&object);
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `zwp_text_input_manager_v3` and `zwp_text_input_v3`: the on-screen keyboard sl contract.
    fn text_input_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::TextInputManager, 1) => {
                let text_input = Args::new(body).new_id();
                self.insert(
                    index,
                    text_input,
                    Object::TextInput {
                        enabled: false,
                        told: None,
                        pending_enabled: false,
                        commits: 0,
                    },
                );
            }
            (Interface::TextInputManager, 0) => {
                self.clients[index].objects.remove(&object);
            }
            (Interface::TextInput, opcode) => {
                let mut args = Args::new(body);
                match opcode {
                    0 => {
                        self.clients[index].objects.remove(&object);
                    }
                    // enable and disable. Both are double-buffered state and are
                    // applied on the next `commit`, which is when a `done` is
                    // sent — a `done` is never sent without a `commit`, or its
                    // serial would not equal the count the client can check.
                    1 | 2 => self.text_input_pending(index, object, opcode == 1),
                    // set_surrounding_text(string, uint, uint)
                    3 => {
                        let _text = args.string();
                    }
                    // commit: the point at which a client's wishes take effect.
                    7 => self.text_input_commit(index, object)?,
                    _ => {}
                }
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `wl_data_device_manager`, `wl_data_device` and the drag it starts.
    fn data_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::DataDeviceManager, 0) => {
                let source = Args::new(body).new_id();
                if let Some(Object::DataDeviceManager(version)) =
                    self.clients[index].objects.get(&object)
                {
                    self.insert(index, source, Object::DataSource(*version));
                }
            }
            (Interface::DataDeviceManager, 1) => {
                let device = Args::new(body).new_id();
                self.insert(index, device, Object::DataDevice);
            }
            (Interface::DataDevice, 0) => self.start_drag(index, body),
            (Interface::DataSource, 1) => {
                if self
                    .pointer
                    .button_grab
                    .is_some_and(|(client, _)| client == index)
                    && self.pointer.drag_source == Some(object)
                {
                    self.pointer.drag_source = None;
                }
                self.delete_id(index, object)?;
            }
            (Interface::DataDevice, 2) => self.delete_id(index, object)?,
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `wl_callback`: the client is done waiting, and the id is gone.
    fn callback_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        _body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::Callback, 0) => {
                self.clients[index].objects.remove(&object);
                for held in self.clients[index].objects.values_mut() {
                    if let Object::Surface(surface) = held {
                        surface.frame_callbacks.retain(|id| *id != object);
                    }
                }
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// The destroys: what a client has thrown away is forgotten.
    fn destroy_request(
        &mut self,
        index: usize,
        interface: Interface,
        object: u32,
        opcode: u16,
        _body: &[u8],
    ) -> std::io::Result<()> {
        match (interface, opcode) {
            (Interface::Buffer, 0) | (Interface::Region, 0) => {
                self.clients[index].objects.remove(&object);
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }
    fn start_drag(&mut self, index: usize, body: &[u8]) {
        let mut args = Args::new(body);
        let source = args.object();
        let origin = args.object();
        let _icon = args.object();
        let serial = args.uint();
        if self.pointer.button_grab == Some((index, origin))
            && self.pointer.button_grab_serial == serial
            && self.pointer.buttons_down.is_power_of_two()
            && self.pointer.drag_source.is_none()
            && matches!(
                self.clients[index].objects.get(&source),
                Some(Object::DataSource(3..))
            )
        {
            self.pointer.drag_source = Some(source);
        }
    }

    fn cancel_drag(&mut self, client: usize) -> std::io::Result<()> {
        if let Some(source) = self.pointer.drag_source.take() {
            // We don't advertise drop offers. Tell the source the drag ended
            // without a target before delivering any ordinary button events.
            self.send(client, Writer::new(source, 2).finish())?;
        }
        Ok(())
    }

    /// Creates the object a `bind` asks for, and sends whatever the interface has
    /// to say at creation.
    fn bind(
        &mut self,
        index: usize,
        name: u32,
        interface: &str,
        version: u32,
        id: u32,
    ) -> std::io::Result<()> {
        let object = match interface {
            "wl_compositor" => Object::Compositor,
            "wl_shm" => Object::Shm,
            "wl_seat" => Object::Seat,
            "wl_output" => Object::Output,
            "wl_data_device_manager" => Object::DataDeviceManager(version),
            "xdg_wm_base" => Object::XdgWmBase,
            "wl_subcompositor" => Object::Subcompositor,
            "zwp_text_input_manager_v3" => Object::TextInputManager,
            other => {
                tracing::warn!("wayland: bind of unknown global {other} ({name})");
                return Ok(());
            }
        };
        self.insert(index, id, object);
        match interface {
            "wl_shm" => {
                for format in [ARGB8888, XRGB8888] {
                    self.send(index, Writer::new(id, 0).uint(format).finish())?;
                }
            }
            "wl_seat" => {
                // Pointer and keyboard, and no touch: a phone's fingers arrive as
                // a pointer, and a second input path would be a second truth.
                self.send(index, Writer::new(id, 0).uint(3).finish())?;
                self.send(index, Writer::new(id, 1).string(Some("seat0")).finish())?;
            }
            "wl_output" => {
                self.send(
                    index,
                    Writer::new(id, 0)
                        .int(0)
                        .int(0)
                        .int(300)
                        .int(170)
                        .int(0)
                        .string(Some("aixodia"))
                        .string(Some("virtual"))
                        .int(0)
                        .finish(),
                )?;
                self.send(
                    index,
                    Writer::new(id, 1)
                        .uint(1)
                        .int(self.width as i32)
                        .int(self.height as i32)
                        .int(60000)
                        .finish(),
                )?;
                self.send(index, Writer::new(id, 3).int(1).finish())?;
                self.send(index, Writer::new(id, 2).finish())?;
            }
            _ => {}
        }
        Ok(())
    }

    fn surface_request(
        &mut self,
        index: usize,
        object: u32,
        opcode: u16,
        body: &[u8],
    ) -> std::io::Result<()> {
        match opcode {
            0 => {
                if self.pointer.button_grab == Some((index, object)) {
                    self.pointer.button_grab = None;
                    self.pointer.buttons_down = 0;
                    self.cancel_drag(index)?;
                }
                self.clients[index].objects.remove(&object);
                // A surface that is gone takes its window, its popup and its
                // keyboard with it. Left behind, they are records of a window
                // that cannot be drawn and a keyboard that types into nothing —
                // and once the client reuses the id, a window that draws someone
                // else's pixels.
                // Only THIS client's window for this surface: surface ids
                // are per-connection, so matching another client's window
                // removed theirs and shifted every index after it.
                self.windows
                    .retain(|window| !(window.client == index && window.surface == object));
                self.fix_window_indices();
                self.popups.retain(|popup| popup.surface != object);
                if let Some(grab) = self.pointer.grab {
                    let grabbed = self.popups.iter().any(|popup| popup.object == grab);
                    if !grabbed {
                        self.pointer.grab = None;
                    }
                }
                if let Some((client, surface)) = self.pointer.over {
                    if client == index && surface == object {
                        self.pointer.over = None;
                    }
                }
                if let Some((client, surface)) = self.keyboard_focus {
                    if client == index && surface == object {
                        self.keyboard_focus = None;
                    }
                }
                self.dirty = true;
            }
            // attach(buffer, x, y)
            1 => {
                let mut args = Args::new(body);
                let buffer = args.object();
                let x = args.int();
                let y = args.int();
                if let Some(Object::Surface(surface)) = self.clients[index].objects.get_mut(&object)
                {
                    surface.pending_buffer = if buffer == 0 { None } else { Some(buffer) };
                    surface.pending_attach = (x, y);
                }
            }
            // frame(new_id)
            3 => {
                let callback = Args::new(body).new_id();
                self.insert(index, callback, Object::Callback);
                if let Some(Object::Surface(surface)) = self.clients[index].objects.get_mut(&object)
                {
                    surface.frame_callbacks.push(callback);
                }
            }
            // commit()
            6 => self.commit(index, object)?,
            // set_buffer_scale(scale)
            8 => {
                let scale = Args::new(body).int().max(1);
                if let Some(Object::Surface(surface)) = self.clients[index].objects.get_mut(&object)
                {
                    surface.scale = scale;
                }
            }
            // damage, set_opaque_region, set_input_region, set_buffer_transform,
            // damage_buffer: whole-surface recomposition needs none of them.
            _ => {}
        }
        Ok(())
    }

    /// A commit is the client saying "this is what I have now".
    fn commit(&mut self, index: usize, surface_id: u32) -> std::io::Result<()> {
        self.commits += 1;
        self.enter_output(index, surface_id)?;
        let (pending_buffer, pending_attach, callbacks, window) = {
            let Some(Object::Surface(surface)) = self.clients[index].objects.get(&surface_id)
            else {
                return Ok(());
            };
            (
                surface.pending_buffer,
                surface.pending_attach,
                surface.frame_callbacks.clone(),
                surface.window,
            )
        };
        // Belt and braces behind fix_window_indices: a stale index is treated
        // as no window rather than an out-of-bounds panic.
        let window = window.filter(|w| *w < self.windows.len());
        // Answer the frame callbacks first: a client waiting to draw the next
        // frame is waiting on these.
        let serial = self.serial;
        for callback in &callbacks {
            // A callback the client has thrown away is not a callback: answering
            // it sends an event to an id the client may already have given to
            // something else, which is a listener looking at a proxy of the wrong
            // type and, measured against a real browser, a SIGSEGV.
            let still_there = matches!(
                self.clients[index].objects.get(callback),
                Some(Object::Callback)
            );
            if still_there {
                self.send(index, Writer::new(*callback, 0).uint(serial).finish())?;
            }
        }
        if let Some(Object::Surface(surface)) = self.clients[index].objects.get_mut(&surface_id) {
            surface.frame_callbacks.clear();
            // The offset the client asked for travels with the buffer it names:
            // a later attach without a commit is still pending, not on screen.
            surface.attach = pending_attach;
        }

        let Some(buffer_id) = pending_buffer else {
            // A commit with no buffer is a client saying it is ready to be told
            // what size to be — the first step of every toplevel, and the only
            // step of a popup.
            if let Some(window) = window {
                self.windows[window].mapped = false;
                self.dirty = true;
            }
            let xdg_surface = self.xdg_surface_of(index, surface_id);
            if let Some(popup) = self.popups.iter().position(|p| p.surface == surface_id) {
                self.configure_popup(index, popup)?;
            } else if let Some(xdg_surface) = xdg_surface {
                if self.take_unconfigured(index, xdg_surface) {
                    self.send_configure(index, xdg_surface)?;
                }
            }
            return Ok(());
        };
        let buffer = match self.clients[index].objects.get(&buffer_id) {
            Some(Object::Buffer(buffer)) => *buffer,
            _ => {
                tracing::warn!("wayland: commit attached buffer {buffer_id} that does not exist");
                return Ok(());
            }
        };
        let (previous, scale) = {
            let Some(Object::Surface(surface)) = self.clients[index].objects.get(&surface_id)
            else {
                return Ok(());
            };
            (surface.buffer, surface.scale.max(1))
        };
        if let Some(Object::Surface(surface)) = self.clients[index].objects.get_mut(&surface_id) {
            surface.buffer = Some(buffer_id);
            surface.width = buffer.width / scale as u32;
            surface.height = buffer.height / scale as u32;
        }
        if let Some(window) = window {
            self.windows[window].width = buffer.width / scale as u32;
            self.windows[window].height = buffer.height / scale as u32;
            // The client's own geometry wins over the buffer's size: the buffer
            // of a client that draws its own decorations carries a shadow margin
            // the window does not occupy, and counting it pushed a maximized
            // browser's window controls past the screen's right edge.
            if let Some((_, _, gw, gh)) = self.windows[window].geometry {
                if gw > 0 && gh > 0 {
                    self.windows[window].width = gw;
                    self.windows[window].height = gh;
                }
            }
            self.windows[window].mapped = true;
        }
        if let Some(popup) = self.popups.iter_mut().find(|p| p.surface == surface_id) {
            popup.width = buffer.width / scale as u32;
            popup.height = buffer.height / scale as u32;
            popup.mapped = true;
        }
        // The cursor is the one surface whose pixels are not part of the picture:
        // it is drawn by whoever is looking, at the pointer, and it changes to
        // say what is under the pointer.
        self.capture_cursor(index, surface_id, buffer_id);
        // The buffer that was on screen before this one is free for the client to
        // draw into again; that is the whole of Wayland's buffer recycling.
        if let Some(previous) = previous {
            // Only a buffer the client still holds may be released: an id it has
            // already destroyed is an event to an object that is not there, and a
            // client that is told about its own dead object is entitled to treat
            // it as a protocol error.
            let held = matches!(
                self.clients[index].objects.get(&previous),
                Some(Object::Buffer(_))
            );
            if previous != buffer_id && held {
                self.releases.push((index, previous));
            }
        }
        self.dirty = true;
        Ok(())
    }

    /// Places a popup and tells it where it is.
    ///
    /// The protocol wants two events: `xdg_popup.configure` with the rectangle the
    /// compositor chose, and then `xdg_surface.configure` with its serial. A
    /// popup told only the second waits for the first forever, and a browser
    /// whose address-bar dropdown never appears is a browser whose typing stalls.
    fn configure_popup(&mut self, index: usize, popup: usize) -> std::io::Result<()> {
        let (xdg_surface, surface, positioner, parent) = {
            let popup = &self.popups[popup];
            (
                popup.xdg_surface,
                popup.surface,
                popup.positioner,
                popup.parent,
            )
        };
        let asked = match self.clients[index].objects.get(&positioner) {
            Some(Object::Positioner(positioner)) => *positioner,
            _ => Positioner::default(),
        };
        // The anchor rectangle is in the parent's coordinates, so the popup lands
        // in the parent's frame: the client says "the bottom of this field", not
        // "y=812 of the screen".
        let (parent_x, parent_y) = match self.toplevel_window(index, parent) {
            Some(window) => {
                // The anchor travels in the parent surface's own coordinates,
                // and the surface's origin sits a shadow margin away from the
                // window's top-left when the client draws its own decorations.
                let (margin_x, margin_y) = self.windows[window].surface_margin();
                (
                    self.windows[window].x - margin_x,
                    self.windows[window].y - margin_y,
                )
            }
            None => (0, 0),
        };
        let width = if asked.size.0 > 0 {
            asked.size.0 as u32
        } else {
            240
        };
        let height = if asked.size.1 > 0 {
            asked.size.1 as u32
        } else {
            240
        };
        let x = parent_x + asked.anchor.0 + asked.anchor.2 + asked.offset.0;
        let y = parent_y + asked.anchor.1 + asked.anchor.3 + asked.offset.1;
        {
            let popup = &mut self.popups[popup];
            popup.x = x;
            popup.y = y;
            // A zero size in the configure means "whatever the client draws".
            if asked.size.0 > 0 {
                popup.width = width;
            }
            if asked.size.1 > 0 {
                popup.height = height;
            }
        }
        let _ = surface;
        self.take_unconfigured(index, xdg_surface);
        let xdg_popup = self.popups[popup].object;
        self.send(
            index,
            Writer::new(xdg_popup, 0)
                .int(x)
                .int(y)
                .int(width as i32)
                .int(height as i32)
                .finish(),
        )?;
        self.send_configure(index, xdg_surface)?;
        self.configures += 1;
        self.dirty = true;
        Ok(())
    }

    /// Tells a surface the size and state it has been given.
    fn send_configure(&mut self, index: usize, xdg_surface: u32) -> std::io::Result<()> {
        self.configures += 1;
        let toplevel = self.clients[index]
            .objects
            .iter()
            .find(|(_, object)| {
                matches!(object, Object::XdgToplevel { xdg_surface: s, .. } if *s == xdg_surface)
            })
            .map(|(id, _)| *id);
        if let Some(toplevel) = toplevel {
            // A lone window is given the display's size and told it is maximized, so
            // a client that would otherwise pick its own default draws a window that
            // fits. Any other window is left to choose, beside the first.
            //
            // The count is what decides, not the window this surface already holds:
            // the first configure arrives before the window is recorded, and asking
            // "is this the only window?" of a list that does not have it yet answers
            // no — measured as a browser told 0,0 and left at its own 1018-pixel
            // width with the desktop showing down its right side.
            let alone = self.windows.len() <= 1;
            // A window is given the desktop above the taskbar and not the whole
            // display: a bar under a window's last forty pixels is a bar nobody can
            // click, and it is drawn after the windows anyway.
            let (work_width, work_height) = crate::desktop::work_area(self.width, self.height);
            let (width, height) = if alone {
                (work_width as i32, work_height as i32)
            } else {
                (0, 0)
            };
            let mut states = Writer::new(toplevel, 0).int(width).int(height);
            let flags: &[u32] = if alone {
                &[4, 3] // activated, maximized
            } else {
                &[4] // activated
            };
            // A Wayland array is a byte count and then the bytes: writing the
            // number of uints instead of four times it made a one-byte array that a
            // client reads as a malformed state list, and the size beside it was
            // then ignored — measured as a browser that kept its own default width.
            states = states.uint(flags.len() as u32 * 4);
            for flag in flags {
                states = states.uint(*flag);
            }
            self.send(index, states.finish())?;
        }
        // The size and the states come first, and the serial the client acks comes
        // last: that is the order the protocol describes, and a client that is given
        // the serial first has already acked by the time the size arrives, so it
        // stores the size as pending and never commits it — measured as a browser
        // told 1280x720 that kept drawing 1018x658.
        let serial = self.next_serial();
        self.send(index, Writer::new(xdg_surface, 0).uint(serial).finish())?;
        Ok(())
    }

    /// Moves the keyboard's focus and tells the keyboards on both sides of the
    /// change. Without `wl_keyboard.enter` a client never believes it is
    /// focused, and ignores every key: Chrome takes the keystrokes only after the
    /// surface it drew has been entered.
    fn set_keyboard_focus(&mut self, next: Option<(usize, u32)>) -> std::io::Result<()> {
        let previous = self.keyboard_focus;
        self.keyboard_focus = next;
        if previous == next {
            return Ok(());
        }
        if let Some((client, surface)) = previous {
            if let Some(keyboard) = self.keyboard_id(client) {
                let serial = self.next_serial();
                self.send(
                    client,
                    Writer::new(keyboard, 2)
                        .uint(serial)
                        .object(surface)
                        .finish(),
                )?;
            }
        }
        if let Some((client, surface)) = next {
            if let Some(keyboard) = self.keyboard_id(client) {
                let serial = self.next_serial();
                self.send(
                    client,
                    Writer::new(keyboard, 1)
                        .uint(serial)
                        .object(surface)
                        .array(&[])
                        .finish(),
                )?;
            }
        }
        Ok(())
    }

    fn send_keymap(&mut self, index: usize, keyboard: u32) -> std::io::Result<()> {
        if self.keymap.is_none() {
            let (file, size) = keymap::write()?;
            self.keymap_size = size;
            self.keymap = Some(file);
        }
        let fd = match &self.keymap {
            Some(file) => {
                use std::os::unix::io::AsRawFd;
                file.as_raw_fd()
            }
            None => return Ok(()),
        };
        self.send(
            index,
            Writer::new(keyboard, 0)
                .uint(1)
                .fd(fd)
                .uint(self.keymap_size)
                .finish(),
        )?;
        self.send(index, Writer::new(keyboard, 5).int(25).int(250).finish())
    }

    fn insert(&mut self, index: usize, id: u32, object: Object) {
        self.clients[index].objects.insert(id, object);
    }

    fn delete_id(&mut self, index: usize, id: u32) -> std::io::Result<()> {
        self.clients[index].objects.remove(&id);
        self.send(
            index,
            Writer::new(crate::server::DISPLAY_ID, 1).uint(id).finish(),
        )
    }

    fn send(&mut self, index: usize, writer: Writer) -> std::io::Result<()> {
        tracing::trace!(
            "wayland: -> client {index} {} {:?}",
            writer.object_id(),
            writer.op()
        );
        self.clients[index].client.send(writer)
    }

    /// Tells a surface, once, which output it is drawn on.
    ///
    /// The protocol has this as `wl_surface.enter`, and a client uses it to know
    /// the screen's scale and refresh. A surface that has never been told is a
    /// surface with no output at all — measured against a real browser, the
    /// surface it made just before dying was exactly such a surface.
    fn enter_output(&mut self, index: usize, surface: u32) -> std::io::Result<()> {
        let entered = match self.clients[index].objects.get(&surface) {
            Some(Object::Surface(surface)) => surface.entered,
            _ => return Ok(()),
        };
        if entered {
            return Ok(());
        }
        let output = self.clients[index]
            .objects
            .iter()
            .find_map(|(id, object)| match object {
                Object::Output => Some(*id),
                _ => None,
            });
        if let Some(output) = output {
            self.send(index, Writer::new(surface, 0).object(output).finish())?;
        }
        if let Some(Object::Surface(surface)) = self.clients[index].objects.get_mut(&surface) {
            surface.entered = true;
        }
        Ok(())
    }

    /// The `xdg_surface` that wraps a `wl_surface`, if it has been made yet.
    fn xdg_surface_of(&self, index: usize, surface: u32) -> Option<u32> {
        self.clients[index]
            .objects
            .iter()
            .find_map(|(id, object)| match object {
                Object::XdgSurface { surface: s, .. } if *s == surface => Some(*id),
                _ => None,
            })
    }

    /// True the first time it is asked, so one commit is one configure.
    fn take_unconfigured(&mut self, index: usize, xdg_surface: u32) -> bool {
        match self.clients[index].objects.get_mut(&xdg_surface) {
            Some(Object::XdgSurface { configured, .. }) if !*configured => {
                *configured = true;
                true
            }
            _ => false,
        }
    }

    /// Rewrites every surface/xdg-surface window pointer from the windows
    /// vector as it now stands. Call after ANY removal or reorder of
    /// `windows` (client disconnect, surface destroy, raise): the pointers
    /// are positions, and a stale one is an out-of-bounds panic or the wrong
    /// window written to — both shipped before this existed.
    pub(crate) fn fix_window_indices(&mut self) {
        for (client_index, client) in self.clients.iter_mut().enumerate() {
            for (id, object) in client.objects.iter_mut() {
                let slot = match object {
                    Object::Surface(surface) => &mut surface.window,
                    Object::XdgSurface { window, .. } => window,
                    _ => continue,
                };
                let surface_id = *id;
                *slot = self
                    .windows
                    .iter()
                    .position(|w| w.client == client_index && w.surface == surface_id);
            }
        }
    }

    fn window_of(&self, index: usize, xdg_surface: u32) -> Option<usize> {
        match self.clients.get(index)?.objects.get(&xdg_surface) {
            Some(Object::XdgSurface { window, .. }) => *window,
            _ => None,
        }
    }

    fn toplevel_window(&self, index: usize, toplevel: u32) -> Option<usize> {
        match self.clients.get(index)?.objects.get(&toplevel) {
            Some(Object::XdgToplevel { xdg_surface, .. }) => self.window_of(index, *xdg_surface),
            _ => None,
        }
    }

    /// Gives every toplevel surface a window record, and carries a title or an
    /// app id across to it.
    pub fn reconcile(&mut self) {
        for index in 0..self.clients.len() {
            let toplevels: Vec<(u32, String, String)> = self.clients[index]
                .objects
                .values()
                .filter_map(|object| match object {
                    Object::XdgToplevel {
                        xdg_surface,
                        title,
                        app_id,
                    } => Some((*xdg_surface, title.clone(), app_id.clone())),
                    _ => None,
                })
                .collect();
            for (xdg_surface, title, app_id) in toplevels {
                let surface = match self.clients[index].objects.get(&xdg_surface) {
                    Some(Object::XdgSurface { surface, .. }) => *surface,
                    _ => continue,
                };
                // The client's declared window bounds ride on the xdg_surface
                // object: they usually arrive before the first commit, when no
                // window record exists to keep them.
                let geometry = match self.clients[index].objects.get(&xdg_surface) {
                    Some(Object::XdgSurface { geometry, .. }) => *geometry,
                    _ => None,
                };
                match self.window_of(index, xdg_surface) {
                    Some(window) => {
                        self.windows[window].title = title;
                        self.windows[window].app_id = app_id;
                        self.windows[window].geometry = geometry;
                    }
                    None => {
                        // The first window is the display: nothing else is open, so
                        // a window inset by 40 pixels and 1200 wide leaves a strip of
                        // desktop down two sides of a 1280-wide screen, and what a
                        // viewer sees is a browser with its right edge cut off.
                        // A second window is placed a little off from the first, so
                        // two windows are two windows and not one.
                        let alone = self.windows.is_empty();
                        let offset = (self.windows.len() as i32 % 6) * 24;
                        self.windows.push(Window {
                            client: index,
                            surface,
                            x: if alone { 0 } else { 40 + offset },
                            y: if alone { 0 } else { 40 + offset },
                            width: if alone { self.width } else { 800 },
                            height: if alone { self.height } else { 560 },
                            title,
                            app_id,
                            mapped: false,
                            geometry,
                        });
                        let window = self.windows.len() - 1;
                        if let Some(Object::XdgSurface { window: slot, .. }) =
                            self.clients[index].objects.get_mut(&xdg_surface)
                        {
                            *slot = Some(window);
                        }
                        if let Some(Object::Surface(surface)) =
                            self.clients[index].objects.get_mut(&surface)
                        {
                            surface.window = Some(window);
                        }
                        self.dirty = true;
                    }
                }
            }
        }
    }

    /// Sets what `enable`/`disable` have asked for, to apply on the next `commit`.
    fn text_input_pending(&mut self, index: usize, text_input: u32, enabled: bool) {
        if let Some(Object::TextInput {
            pending_enabled, ..
        }) = self.clients[index].objects.get_mut(&text_input)
        {
            *pending_enabled = enabled;
        }
    }

    /// Applies a `commit`, and answers it.
    ///
    /// `enable` and `disable` are double-buffered state: applied here, on
    /// `commit`, not on the request that asked. A `done` is sent only in answer
    /// to a `commit`, and its serial is the number of `commit` requests issued
    /// on this object — never a compositor serial. The protocol wants `enter`
    /// once when the text field gains focus and `leave` once when it loses it,
    /// and sending `enter` again on every commit is fatal on chromium.
    fn text_input_commit(&mut self, index: usize, text_input: u32) -> std::io::Result<()> {
        let Some(Object::TextInput {
            pending_enabled,
            told,
            ..
        }) = self.clients[index].objects.get(&text_input)
        else {
            return Ok(());
        };
        let (now_enabled, told) = (*pending_enabled, *told);
        if let Some(Object::TextInput { enabled, .. }) =
            self.clients[index].objects.get_mut(&text_input)
        {
            *enabled = now_enabled;
        }
        let focus = self
            .keyboard_focus
            .filter(|(client, _)| *client == index)
            .map(|(_, surface)| surface);
        // Both events name the surface: text-input-unstable-v3's `leave(o)` takes
        // one, unlike v1's. A client told with an empty event reads the next
        // message's bytes as a surface.
        let wanted = if now_enabled { focus } else { None };
        if wanted != told {
            match (wanted, told) {
                (Some(surface), _) => {
                    self.send(index, Writer::new(text_input, 0).object(surface).finish())?;
                }
                (None, Some(was)) => {
                    self.send(index, Writer::new(text_input, 1).object(was).finish())?;
                }
                (None, None) => {}
            }
            if let Some(Object::TextInput { told: slot, .. }) =
                self.clients[index].objects.get_mut(&text_input)
            {
                *slot = wanted;
            }
        }
        let serial = {
            let Some(Object::TextInput { commits, .. }) =
                self.clients[index].objects.get_mut(&text_input)
            else {
                return Ok(());
            };
            *commits += 1;
            *commits
        };
        self.send(index, Writer::new(text_input, 5).uint(serial).finish())
    }

    /// Releases the buffers freed this turn, now that the client's own requests
    /// for the turn have been read.
    pub fn release_buffers(&mut self) -> std::io::Result<()> {
        let queued = std::mem::take(&mut self.releases);
        for (index, buffer) in queued {
            let held = matches!(
                self.clients.get(index).and_then(|c| c.objects.get(&buffer)),
                Some(Object::Buffer(_))
            );
            if held {
                self.send(index, Writer::new(buffer, 0).finish())?;
            }
        }
        Ok(())
    }

    /// Where every window is, and whether it is showing — a cheap fingerprint of
    /// what is on the screen for a pointer that is standing still.
    pub fn arrangement(&self) -> Vec<(i32, i32, u32, u32, bool)> {
        self.windows
            .iter()
            .map(|w| (w.x, w.y, w.width, w.height, w.mapped))
            .chain(
                self.popups
                    .iter()
                    .map(|p| (p.x, p.y, p.width, p.height, p.mapped)),
            )
            .collect()
    }

    /// Reads the pixels of a surface the pointer has named as its cursor.
    ///
    /// A cursor surface is an ordinary surface with an ordinary buffer, so this
    /// is the same read a window gets — kept separate because a cursor is one
    /// small image rather than part of the frame, and because nothing draws it
    /// here: the caller that has a pointer draws it.
    fn capture_cursor(&mut self, index: usize, surface_id: u32, buffer_id: u32) {
        let Some(cursor) = self.pointer.cursor else {
            return;
        };
        if cursor.client != index || cursor.surface != surface_id {
            return;
        }
        let Some(Object::Buffer(buffer)) = self.clients[index].objects.get(&buffer_id) else {
            return;
        };
        let Some(Object::ShmPool(pool)) = self.clients[index].objects.get(&buffer.pool) else {
            return;
        };
        let argb = buffer.pixels(pool);
        if argb.is_empty() {
            return;
        }
        let (width, height) = (buffer.width, buffer.height);
        // A serial that only moves when the picture does: two identical cursors
        // in a row are one cursor, and a viewer that treats them as two redraws
        // a pointer nobody moved.
        let unchanged = self
            .cursor_image
            .as_ref()
            .is_some_and(|image| image.argb == argb && image.width == width);
        let serial = if unchanged {
            self.cursor_image.as_ref().map(|i| i.serial).unwrap_or(0)
        } else {
            u64::from(self.next_serial())
        };
        self.cursor_image = Some(CursorImage {
            serial,
            width,
            height,
            hot_x: cursor.hot_x.max(0) as u32,
            hot_y: cursor.hot_y.max(0) as u32,
            argb,
        });
    }

    /// Draws every mapped window into the frame, bottom first.
    pub fn compose(&mut self) {
        crate::desktop::draw(&mut self.frame, self.width, self.height);
        for index in 0..self.windows.len() {
            let window = self.windows[index].clone();
            if !window.mapped {
                continue;
            }
            let Some(client) = self.clients.get(window.client) else {
                continue;
            };
            let Some(Object::Surface(surface)) = client.objects.get(&window.surface) else {
                continue;
            };
            let Some(buffer_id) = surface.buffer else {
                continue;
            };
            let Some(Object::Buffer(buffer)) = client.objects.get(&buffer_id) else {
                continue;
            };
            let Some(Object::ShmPool(pool)) = client.objects.get(&buffer.pool) else {
                continue;
            };
            let (margin_x, margin_y) = window.surface_margin();
            // The buffer sits where the client asked: its own offset from the
            // attach, plus the shadow margin the geometry excludes.
            let mut target = Target::new(&mut self.frame, self.width, self.height);
            buffer.blit(
                pool,
                None,
                &mut target,
                window.x - margin_x + surface.attach.0,
                window.y - margin_y + surface.attach.1,
            );
        }
        for index in 0..self.popups.len() {
            let popup = self.popups[index].clone();
            if !popup.mapped {
                continue;
            }
            let Some(client) = self.clients.get(popup.client) else {
                continue;
            };
            let Some(Object::Surface(surface)) = client.objects.get(&popup.surface) else {
                continue;
            };
            let Some(buffer_id) = surface.buffer else {
                continue;
            };
            let Some(Object::Buffer(buffer)) = client.objects.get(&buffer_id) else {
                continue;
            };
            let Some(Object::ShmPool(pool)) = client.objects.get(&buffer.pool) else {
                continue;
            };
            let mut target = Target::new(&mut self.frame, self.width, self.height);
            buffer.blit(pool, None, &mut target, popup.x, popup.y);
        }
        let titles: Vec<&str> = self
            .windows
            .iter()
            .map(|window| window.title.as_str())
            .collect();
        crate::desktop::draw_bar(&mut self.frame, self.width, self.height, &titles, None);
        if let Some((rect, entries)) = self.menu.as_ref() {
            let labels: Vec<String> = entries.iter().map(|(label, _)| label.clone()).collect();
            crate::desktop::draw_menu(&mut self.frame, self.width, self.height, *rect, &labels);
        }
        self.dirty = false;
    }

    /// Brings a window to the front, which is the last thing drawn.
    fn raise_window(&mut self, window: usize) -> std::io::Result<()> {
        if window + 1 >= self.windows.len() {
            return Ok(());
        }
        let moved = self.windows.remove(window);
        self.windows.push(moved);
        self.fix_window_indices();
        self.dirty = true;
        Ok(())
    }

    /// Asks a window to close the way its own close button would.
    fn close_window(&mut self, window: usize) -> std::io::Result<()> {
        let Some(entry) = self.windows.get(window) else {
            return Ok(());
        };
        let client = entry.client;
        let toplevels: Vec<(u32, u32)> = match self.clients.get(client) {
            Some(client) => client
                .objects
                .iter()
                .filter_map(|(id, object)| match object {
                    Object::XdgToplevel { xdg_surface, .. } => Some((*id, *xdg_surface)),
                    _ => None,
                })
                .collect(),
            None => return Ok(()),
        };
        // The toplevel is found through the window it draws, not through the surface
        // id this state happens to hold: the two are different objects, and matching
        // one against the other sends a close to nothing.
        for (toplevel, xdg_surface) in toplevels {
            if self.window_of(client, xdg_surface) == Some(window) {
                tracing::info!("desktop: closing window {window}");
                self.send(client, Writer::new(toplevel, 1).finish())?;
                return Ok(());
            }
        }
        Ok(())
    }

    /// The topmost mapped window whose rectangle contains a point.
    pub fn window_at(&self, x: f64, y: f64) -> Option<(usize, u32)> {
        // Popups are above every window, so they are hit first.
        for popup in self.popups.iter().rev() {
            if !popup.mapped {
                continue;
            }
            if x >= popup.x as f64
                && y >= popup.y as f64
                && x < (popup.x + popup.width as i32) as f64
                && y < (popup.y + popup.height as i32) as f64
            {
                return Some((popup.client, popup.surface));
            }
        }
        self.window_under(x, y)
    }

    /// The window under a point, ignoring every popup above it.
    ///
    /// Keyboard focus is a window's, not a popup's: a `xdg_popup` is transient
    /// and is dismissed by a press outside it, so it must never be the surface
    /// the keyboard types into. Chrome's address-bar suggestions are popups, and
    /// a compositor that gave one the keyboard took the focus off the omnibox's
    /// own window while its dropdown was open.
    pub fn window_under(&self, x: f64, y: f64) -> Option<(usize, u32)> {
        for index in (0..self.windows.len()).rev() {
            let window = &self.windows[index];
            if !window.mapped {
                continue;
            }
            if x >= window.x as f64
                && y >= window.y as f64
                && x < (window.x + window.width as i32) as f64
                && y < (window.y + window.height as i32) as f64
            {
                return Some((window.client, window.surface));
            }
        }
        None
    }

    /// Where a surface's own (0, 0) sits on the desktop.
    ///
    /// A pointer event is spoken in the coordinates of the surface it lands on,
    /// not of the screen: a client draws its own window and knows nothing about
    /// where the compositor put it. Sending desktop coordinates to a window at
    /// (40, 40) told Chrome the pointer was 40 pixels right and 40 below where
    /// it was — it hovered the omnibox while the arrow was on the tab strip, and
    /// every click landed in the wrong place. A window at (0, 0) hides the bug,
    /// which is why only an inset window showed it.
    fn surface_origin(&self, client: usize, surface: u32) -> (f64, f64) {
        if let Some(window) = self
            .windows
            .iter()
            .find(|window| window.client == client && window.surface == surface)
        {
            let (margin_x, margin_y) = window.surface_margin();
            return ((window.x - margin_x) as f64, (window.y - margin_y) as f64);
        }
        if let Some(popup) = self
            .popups
            .iter()
            .find(|popup| popup.client == client && popup.surface == surface)
        {
            return (popup.x as f64, popup.y as f64);
        }
        (0.0, 0.0)
    }

    /// Moves the pointer and tells whichever surface it is over.
    pub fn pointer_motion(&mut self, x: f64, y: f64) -> std::io::Result<()> {
        self.pointer.x = x.clamp(0.0, self.width.saturating_sub(1) as f64);
        self.pointer.y = y.clamp(0.0, self.height.saturating_sub(1) as f64);
        // While a button is held the pointer has an implicit grab: every motion
        // goes to the surface that received the press, in that surface's own
        // coordinates, even after the finger has crossed its edge. Following
        // `window_at` here would send a leave to the window being dragged and
        // the movement to whatever is underneath — the drag stops with the
        // first pixel outside the window.
        let grabbed = self.pointer.button_grab;
        let over = match grabbed {
            Some(target) => Some(target),
            None => self.window_at(self.pointer.x, self.pointer.y),
        };
        // The window under the pointer, ignoring popups: keyboard focus belongs
        // to a toplevel, never to a transient popup. A compositor that moved the
        // keyboard onto the popup took the focus off the browser's window the
        // moment its address-bar suggestions appeared, and that is the state
        // chromium was in when it died on the next keystroke.
        let window_over = self.window_under(self.pointer.x, self.pointer.y);
        if grabbed.is_none() && over != self.pointer.over {
            if let Some((client, surface)) = self.pointer.over {
                if let Some(pointer) = self.pointer_id(client) {
                    let serial = self.next_serial();
                    self.send(
                        client,
                        Writer::new(pointer, 1)
                            .uint(serial)
                            .object(surface)
                            .finish(),
                    )?;
                }
            }
            self.pointer.over = over;
            if let Some((client, surface)) = over {
                if let Some(pointer) = self.pointer_id(client) {
                    let serial = self.next_serial();
                    let (origin_x, origin_y) = self.surface_origin(client, surface);
                    let (px, py) = (self.pointer.x - origin_x, self.pointer.y - origin_y);
                    self.send(
                        client,
                        Writer::new(pointer, 0)
                            .uint(serial)
                            .object(surface)
                            .fixed(px)
                            .fixed(py)
                            .finish(),
                    )?;
                }
            }
            // The keyboard changes hands wherever the pointer goes, including
            // nowhere: leaving a window for the desktop is a leave for the
            // keyboard as well, or it types into a window nobody is looking at.
            // A popup does not take the keyboard: the focus follows the window
            // under the pointer, so typing into a dropdown's parent keeps typing
            // into that parent.
            self.set_keyboard_focus(window_over)?;
        }
        if let Some((client, surface)) = over {
            if let Some(pointer) = self.pointer_id(client) {
                let (origin_x, origin_y) = self.surface_origin(client, surface);
                let (px, py) = (self.pointer.x - origin_x, self.pointer.y - origin_y);
                self.send(
                    client,
                    Writer::new(pointer, 2).uint(0).fixed(px).fixed(py).finish(),
                )?;
                self.send(client, Writer::new(pointer, 5).finish())?;
            }
        }
        Ok(())
    }

    /// A button, at the pointer's position.
    ///
    /// A click on one of the desktop's own tiles belongs to no client: it is
    /// answered here, by telling whoever owns this display which app was asked for.
    ///
    /// A click is a press and a release on the same tile, and nothing else is. The
    /// press alone used to be enough, which measured as a browser reopening for a
    /// tap that asked for nothing: closing a window left the pointer wherever the
    /// window's close button had been, and the desktop's tile was in the middle of
    /// the screen right under it.
    pub fn pointer_button(&mut self, button: u32, pressed: bool) -> std::io::Result<()> {
        self.dismiss_grab_outside(pressed)?;
        if self.open_desktop_menu(button, pressed)? {
            return Ok(());
        }
        if self.take_menu_click(pressed)? {
            return Ok(());
        }
        if self.click_desktop_tile(pressed)? {
            return Ok(());
        }
        self.send_button_to_client(button, pressed)
    }

    /// A press outside the popup that holds the grab dismisses it, before
    /// anything else sees the click. The protocol's rule and the browser's way
    /// of closing its address-bar suggestions.
    fn dismiss_grab_outside(&mut self, pressed: bool) -> std::io::Result<()> {
        if !pressed {
            return Ok(());
        }
        let inside = self.pointer.grab.is_some_and(|grab| {
            self.popups.iter().any(|popup| {
                popup.object == grab
                    && popup.mapped
                    && self.pointer.x >= popup.x as f64
                    && self.pointer.y >= popup.y as f64
                    && self.pointer.x < (popup.x + popup.width as i32) as f64
                    && self.pointer.y < (popup.y + popup.height as i32) as f64
            })
        });
        if inside {
            return Ok(());
        }
        self.dismiss_grab()
    }

    /// The right button on the desktop's own pixels opens its menu. On a window
    /// it belongs to the window, which is what a context menu inside a page is.
    /// The bar's empty room is the desktop too, so the menu is reachable while a
    /// window fills the screen — which is when "close that window" is wanted.
    ///
    /// Returns whether the press was the menu's.
    fn open_desktop_menu(&mut self, button: u32, pressed: bool) -> std::io::Result<bool> {
        let empty_desktop = self.window_at(self.pointer.x, self.pointer.y).is_none()
            || crate::desktop::on_bar(self.pointer.y, self.width, self.height);
        if button != 0x111 || !pressed || !empty_desktop {
            return Ok(false);
        }
        let titles: Vec<&str> = self
            .windows
            .iter()
            .map(|window| window.title.as_str())
            .collect();
        let entries = crate::desktop::menu_entries(&titles);
        let rect = crate::desktop::menu_rect(
            self.pointer.x as i32,
            self.pointer.y as i32,
            self.width,
            self.height,
            entries.len(),
        );
        tracing::info!(
            "desktop: menu opened at {},{} with {} entries",
            rect.x,
            rect.y,
            entries.len()
        );
        self.menu = Some((rect, entries));
        self.dirty = true;
        Ok(true)
    }

    /// A click with the menu open picks an entry or dismisses the menu, and
    /// never falls through to what is under it.
    ///
    /// Only a press reads the menu. Taking it in an expression that also runs on
    /// a release is a menu that closes the moment the button comes up: measured
    /// as a menu that opened and then answered nothing.
    fn take_menu_click(&mut self, pressed: bool) -> std::io::Result<bool> {
        if !pressed {
            return Ok(false);
        }
        let Some((rect, entries)) = self.menu.take() else {
            return Ok(false);
        };
        let picked = crate::desktop::menu_at(rect, self.pointer.x, self.pointer.y, entries.len());
        self.dirty = true;
        if let Some(index) = picked {
            tracing::info!("desktop: menu entry {:?} picked", entries[index].1);
            match entries[index].1 {
                crate::desktop::Entry::Open(app) => {
                    if let Some(launcher) = self.launcher.as_ref() {
                        let _ = launcher.send(app);
                    }
                }
                crate::desktop::Entry::Close(window) => self.close_window(window)?,
            }
        }
        Ok(true)
    }

    /// The bar's tasks and the desktop's own tiles: a press starts one, and the
    /// release is a click only where the press was.
    ///
    /// Returns whether the click belonged to the desktop rather than a window.
    fn click_desktop_tile(&mut self, pressed: bool) -> std::io::Result<bool> {
        if pressed {
            if let Some(task) = crate::desktop::bar_at(
                self.pointer.x,
                self.pointer.y,
                self.width,
                self.height,
                self.windows.len(),
            ) {
                match task {
                    crate::desktop::Task::Open(app) => {
                        if let Some(launcher) = self.launcher.as_ref() {
                            let _ = launcher.send(app);
                        }
                    }
                    crate::desktop::Task::Raise(window) => self.raise_window(window)?,
                }
                return Ok(true);
            }
            if let Some(app) =
                crate::desktop::app_at(self.pointer.x, self.pointer.y, self.width, self.height)
            {
                self.pressed_app = Some(app);
                return Ok(true);
            }
            return Ok(false);
        }
        let Some(app) = self.pressed_app.take() else {
            return Ok(false);
        };
        if crate::desktop::app_at(self.pointer.x, self.pointer.y, self.width, self.height)
            == Some(app)
        {
            if let Some(launcher) = self.launcher.as_ref() {
                let _ = launcher.send(app);
            }
        }
        Ok(true)
    }

    /// The button event itself, sent to whichever surface the pointer is
    /// grabbed on. The grab starts on the first press; every motion until
    /// release and the release itself belong to that one surface.
    fn send_button_to_client(&mut self, button: u32, pressed: bool) -> std::io::Result<()> {
        let first_press = pressed && self.pointer.buttons_down == 0;
        let (client, _) = if pressed {
            let target = self
                .pointer
                .over
                .ok_or(std::io::Error::other("no pointer focus"))?;
            if first_press {
                self.pointer.button_grab = Some(target);
            }
            self.pointer.buttons_down |= 1u32 << (button & 0x1f);
            target
        } else {
            self.pointer.buttons_down &= !(1u32 << (button & 0x1f));
            let target = self
                .pointer
                .button_grab
                .ok_or(std::io::Error::other("no button held"))?;
            if self.pointer.buttons_down == 0 {
                self.pointer.button_grab = None;
                self.cancel_drag(target.0)?;
            }
            target
        };
        let Some(pointer) = self.pointer_id(client) else {
            return Ok(());
        };
        let serial = self.next_serial();
        if first_press {
            self.pointer.button_grab_serial = serial;
        }
        self.send(
            client,
            Writer::new(pointer, 3)
                .uint(serial)
                .uint(0)
                .uint(button)
                .uint(if pressed { 1 } else { 0 })
                .finish(),
        )?;
        self.send(client, Writer::new(pointer, 5).finish())
    }

    /// A scroll, in Wayland's own units: ten to a notch.
    pub fn pointer_axis(&mut self, notches: f64) -> std::io::Result<()> {
        self.pointer_axis_along(notches, true)
    }

    /// A scroll along one axis: the vertical one for a wheel, the horizontal one
    /// for a sideways two-finger drag.
    pub fn pointer_axis_along(&mut self, notches: f64, vertical: bool) -> std::io::Result<()> {
        let Some((client, _surface)) = self.pointer.over else {
            return Ok(());
        };
        let Some(pointer) = self.pointer_id(client) else {
            return Ok(());
        };
        self.send(
            client,
            Writer::new(pointer, 4)
                .uint(0)
                .uint(if vertical { 0 } else { 1 })
                .fixed(notches * 10.0)
                .finish(),
        )?;
        self.send(client, Writer::new(pointer, 5).finish())
    }

    /// Dismisses an explicit popup grab, telling the client with `popup_done`.
    ///
    /// The protocol names a key press as a dismissal just as it names a click
    /// outside: a browser's address-bar suggestions hold a grab, and when the
    /// compositor never answers it the dropdown stays live while the client's
    /// own state has moved on. `grab` is accepted by the popup at creation;
    /// this is the other half of that exchange.
    fn dismiss_grab(&mut self) -> std::io::Result<()> {
        let Some(grab) = self.pointer.grab else {
            return Ok(());
        };
        self.pointer.grab = None;
        let owner = self
            .popups
            .iter()
            .find(|popup| popup.object == grab)
            .map(|popup| popup.client);
        if let Some(owner) = owner {
            if let Some(Object::XdgPopup { .. }) = self.clients[owner].objects.get(&grab) {
                self.send(owner, Writer::new(grab, 1).finish())?;
            }
        }
        Ok(())
    }

    /// A key, by evdev code, which is what Wayland's key event carries.
    pub fn key(&mut self, evdev: u32, pressed: bool) -> std::io::Result<()> {
        // Escape closes the desktop's own menu, and only that menu: a window has its
        // own use for the key, so it is not swallowed.
        if pressed && evdev == 1 && self.menu.take().is_some() {
            self.dirty = true;
            return Ok(());
        }
        // A key is a user action that dismisses an explicit grab. Send the
        // popup_done before the key so the client has settled its menu before it
        // handles the character — otherwise the dropdown and the typed text
        // disagree about which one owns the input.
        if pressed {
            self.dismiss_grab()?;
        }
        self.set_modifier(evdev, pressed);
        let Some((client, _surface)) = self.keyboard_focus else {
            return Ok(());
        };
        let Some(keyboard) = self.keyboard_id(client) else {
            return Ok(());
        };
        let serial = self.next_serial();
        self.send(
            client,
            Writer::new(keyboard, 3)
                .uint(serial)
                .uint(self.now_ms())
                .uint(evdev)
                .uint(if pressed { 1 } else { 0 })
                .finish(),
        )?;
        // The depressed-modifier word after every key: a client that missed one
        // event then still knows what is held, and shift a moment late is a
        // capital typed as a small letter.
        let serial = self.next_serial();
        self.send(
            client,
            Writer::new(keyboard, 4)
                .uint(serial)
                .uint(self.mods)
                .uint(0)
                .uint(0)
                .uint(0)
                .finish(),
        )
    }

    /// Tracks the eight modifier bits xkb's evdev keycodes produce. Only the ones
    /// our keymap binds are needed: shift, caps lock, control, alt and logo.
    fn set_modifier(&mut self, evdev: u32, pressed: bool) {
        let bit = match evdev {
            42 | 54 => 1 << 0,   // shift
            58 => 1 << 1,        // caps lock, a lock rather than a hold
            29 | 97 => 1 << 2,   // control
            56 | 100 => 1 << 3,  // alt
            125 | 126 => 1 << 6, // logo
            _ => return,
        };
        if pressed {
            self.mods |= bit;
        } else {
            self.mods &= !bit;
        }
    }

    fn pointer_id(&self, index: usize) -> Option<u32> {
        self.clients[index]
            .objects
            .iter()
            .find(|(_, object)| matches!(object, Object::Pointer))
            .map(|(id, _)| *id)
    }

    fn keyboard_id(&self, index: usize) -> Option<u32> {
        self.clients[index]
            .objects
            .iter()
            .find(|(_, object)| matches!(object, Object::Keyboard))
            .map(|(id, _)| *id)
    }

    /// Where the pointer is and what it is over, for a caller that draws a cursor
    /// or reports a hit.
    pub fn pointer_position(&self) -> (f64, f64) {
        (self.pointer.x, self.pointer.y)
    }
}
