use std::sync::Arc;

use crate::cursor;
use crate::frame::{Button, Frame, ScreenError};
use crate::wayland;

pub struct Panes {
    pub source: Arc<wayland::Pane>,
    pub events: Events,
}

pub struct Events {
    pane: Arc<wayland::Pane>,
}

impl Events {
    pub fn new(pane: Arc<wayland::Pane>) -> Self {
        Self { pane }
    }
    pub fn move_pointer(&self, x: i32, y: i32) {
        self.pane.move_pointer(x, y);
    }
    pub fn button(&self, button: Button, pressed: bool) {
        self.pane.button(button, pressed);
    }
    pub fn keysym(&self, keysym: u32, pressed: bool) {
        self.pane.keysym(keysym, pressed);
    }
    pub fn key(&self, name: &str, mods: &[String]) {
        self.pane.key(name, mods);
    }
    pub fn type_text(&self, text: &str) {
        self.pane.type_text(text);
    }
    pub fn display_size(&self) -> (u32, u32) {
        self.pane.display_size()
    }
    pub fn pointer_position(&self) -> Option<(i32, i32)> {
        self.pane.pointer_position()
    }
    pub fn cursor_shape(&self) -> Option<cursor::Now> {
        self.pane.cursor_shape()
    }
}

pub fn open(width: u32, height: u32) -> Result<Panes, String> {
    let source = wayland::shared(width, height).map_err(|e| e.to_string())?;
    let events = Events::new(Arc::clone(&source));
    Ok(Panes { source, events })
}

pub fn open_events(width: u32, height: u32) -> Result<Events, String> {
    let pane = wayland::shared(width, height).map_err(|e| e.to_string())?;
    Ok(Events::new(pane))
}

pub fn frame(pane: &Arc<wayland::Pane>) -> Result<Frame, ScreenError> {
    pane.frame()
}
