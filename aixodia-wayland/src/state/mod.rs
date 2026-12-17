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

mod input;
mod requests;
mod surface;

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
                let (surface_id, slot) = match object {
                    Object::Surface(surface) => (*id, &mut surface.window),
                    Object::XdgSurface {
                        surface, window, ..
                    } => (*surface, window),
                    _ => continue,
                };
                *slot = self
                    .windows
                    .iter()
                    .position(|w| w.client == client_index && w.surface == surface_id);
            }
        }
    }

    pub(crate) fn remove_window_for_surface(&mut self, client: usize, surface: u32) {
        if let Some((over_client, over_surface)) = self.pointer.over {
            if over_client == client && over_surface == surface {
                self.pointer.over = None;
            }
        }
        if let Some((focus_client, focus_surface)) = self.keyboard_focus {
            if focus_client == client && focus_surface == surface {
                self.keyboard_focus = None;
            }
        }
        let before = self.windows.len();
        self.windows
            .retain(|window| !(window.client == client && window.surface == surface));
        if self.windows.len() != before {
            self.fix_window_indices();
            self.dirty = true;
            self.reconcile();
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
                if !matches!(
                    self.clients[index].objects.get(&surface),
                    Some(Object::Surface(_))
                ) {
                    continue;
                }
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
}
