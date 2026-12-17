//! Per-interface request dispatch: what each opcode does.

use super::*;

impl State {
    /// Routes one request to the interface that owns it.
    ///
    /// A Wayland request is an `(object, opcode)` pair, and the object decides
    /// which request table the opcode is read against. One flat match over both
    /// said that in 380 lines and put every interface within reach of every
    /// other; one method per interface keeps a request next to the state it
    /// changes.
    pub(super) fn dispatch(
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
    pub(super) fn ignored(&self, interface: Interface, opcode: u16) -> std::io::Result<()> {
        tracing::trace!("wayland: {} request {opcode} ignored", interface.name());
        Ok(())
    }

    /// `wl_display`: the sync pair every client starts with.
    pub(super) fn display_request(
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
    pub(super) fn registry_request(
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
    pub(super) fn compositor_request(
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
    pub(super) fn shm_request(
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
    pub(super) fn seat_request(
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
    pub(super) fn xdg_request(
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
    pub(super) fn xdg_surface_request(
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
                if let Some(Object::XdgSurface { surface, .. }) =
                    self.clients[index].objects.remove(&object)
                {
                    self.remove_window_for_surface(index, surface);
                }
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `xdg_popup`: a menu that takes the input while it is up.
    pub(super) fn popup_request(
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
    pub(super) fn positioner_request(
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
    pub(super) fn subsurface_request(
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
    pub(super) fn toplevel_request(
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
                if let Some(Object::XdgToplevel { xdg_surface, .. }) =
                    self.clients[index].objects.remove(&object)
                {
                    if let Some(Object::XdgSurface { surface, .. }) =
                        self.clients[index].objects.get(&xdg_surface)
                    {
                        let surface = *surface;
                        self.remove_window_for_surface(index, surface);
                    }
                }
            }
            _ => self.ignored(interface, opcode)?,
        }
        Ok(())
    }

    /// `zwp_text_input_manager_v3` and `zwp_text_input_v3`: the on-screen keyboard sl contract.
    pub(super) fn text_input_request(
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
    pub(super) fn data_request(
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
    pub(super) fn callback_request(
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
    pub(super) fn destroy_request(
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
    pub(super) fn start_drag(&mut self, index: usize, body: &[u8]) {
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

    pub(super) fn cancel_drag(&mut self, client: usize) -> std::io::Result<()> {
        if let Some(source) = self.pointer.drag_source.take() {
            // We don't advertise drop offers. Tell the source the drag ended
            // without a target before delivering any ordinary button events.
            self.send(client, Writer::new(source, 2).finish())?;
        }
        Ok(())
    }

    /// Creates the object a `bind` asks for, and sends whatever the interface has
    /// to say at creation.
    pub(super) fn bind(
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

    pub(super) fn surface_request(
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
                self.remove_window_for_surface(index, object);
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
}
