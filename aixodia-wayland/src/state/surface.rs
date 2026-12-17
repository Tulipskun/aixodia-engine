//! Surface commits, configure, focus, compose and hit-testing.

use super::*;

impl State {
    /// A commit is the client saying "this is what I have now".
    pub(super) fn commit(&mut self, index: usize, surface_id: u32) -> std::io::Result<()> {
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
    pub(super) fn configure_popup(&mut self, index: usize, popup: usize) -> std::io::Result<()> {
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
    pub(super) fn send_configure(&mut self, index: usize, xdg_surface: u32) -> std::io::Result<()> {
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
            let target_surface = match self.clients[index].objects.get(&xdg_surface) {
                Some(Object::XdgSurface { surface, .. }) => Some(*surface),
                _ => None,
            };
            let alone = self
                .windows
                .iter()
                .filter(|window| {
                    window.mapped
                        || (window.client == index && Some(window.surface) == target_surface)
                })
                .count()
                <= 1;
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
    pub(super) fn set_keyboard_focus(&mut self, next: Option<(usize, u32)>) -> std::io::Result<()> {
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

    pub(super) fn send_keymap(&mut self, index: usize, keyboard: u32) -> std::io::Result<()> {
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

    /// Reads the pixels of a surface the pointer has named as its cursor.
    ///
    /// A cursor surface is an ordinary surface with an ordinary buffer, so this
    /// is the same read a window gets — kept separate because a cursor is one
    /// small image rather than part of the frame, and because nothing draws it
    /// here: the caller that has a pointer draws it.
    pub(super) fn capture_cursor(&mut self, index: usize, surface_id: u32, buffer_id: u32) {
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
            .filter(|window| window.mapped)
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
    pub(super) fn raise_window(&mut self, window: usize) -> std::io::Result<()> {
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
    pub(super) fn close_window(&mut self, window: usize) -> std::io::Result<()> {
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
    pub(super) fn surface_origin(&self, client: usize, surface: u32) -> (f64, f64) {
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
}
