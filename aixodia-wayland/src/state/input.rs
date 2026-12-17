//! Pointer/keyboard input routing, grab/menu handling, and text input.

use super::*;

impl State {
    /// Sets what `enable`/`disable` have asked for, to apply on the next `commit`.
    pub(super) fn text_input_pending(&mut self, index: usize, text_input: u32, enabled: bool) {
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
    pub(super) fn text_input_commit(
        &mut self,
        index: usize,
        text_input: u32,
    ) -> std::io::Result<()> {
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
    pub(super) fn dismiss_grab_outside(&mut self, pressed: bool) -> std::io::Result<()> {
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
    pub(super) fn open_desktop_menu(
        &mut self,
        button: u32,
        pressed: bool,
    ) -> std::io::Result<bool> {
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
    pub(super) fn take_menu_click(&mut self, pressed: bool) -> std::io::Result<bool> {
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
    pub(super) fn click_desktop_tile(&mut self, pressed: bool) -> std::io::Result<bool> {
        if pressed {
            let mapped: Vec<usize> = self
                .windows
                .iter()
                .enumerate()
                .filter(|(_, window)| window.mapped)
                .map(|(i, _)| i)
                .collect();
            if let Some(task) = crate::desktop::bar_at(
                self.pointer.x,
                self.pointer.y,
                self.width,
                self.height,
                mapped.len(),
            ) {
                match task {
                    crate::desktop::Task::Open(app) => {
                        if let Some(launcher) = self.launcher.as_ref() {
                            let _ = launcher.send(app);
                        }
                    }
                    crate::desktop::Task::Raise(bar_index) => {
                        if let Some(&window) = mapped.get(bar_index) {
                            self.raise_window(window)?;
                        }
                    }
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
    pub(super) fn send_button_to_client(
        &mut self,
        button: u32,
        pressed: bool,
    ) -> std::io::Result<()> {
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
    pub(super) fn dismiss_grab(&mut self) -> std::io::Result<()> {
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
    pub(super) fn set_modifier(&mut self, evdev: u32, pressed: bool) {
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

    pub(super) fn pointer_id(&self, index: usize) -> Option<u32> {
        self.clients[index]
            .objects
            .iter()
            .find(|(_, object)| matches!(object, Object::Pointer))
            .map(|(id, _)| *id)
    }

    pub(super) fn keyboard_id(&self, index: usize) -> Option<u32> {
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
