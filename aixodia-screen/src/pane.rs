use crate::frame::{Button, Frame, ScreenError};
use crate::{cursor, launch, wayland, xvnc};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
#[derive(Clone)]
pub enum Backend {
    Wayland(Arc<wayland::Pane>),
    Xvnc(Arc<xvnc::Pane>),
}
impl Backend {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Wayland(_) => "wayland",
            Self::Xvnc(_) => "xvnc",
        }
    }
    pub fn width(&self) -> u32 {
        match self {
            Self::Wayland(p) => p.width(),
            Self::Xvnc(p) => p.width(),
        }
    }
    pub fn height(&self) -> u32 {
        match self {
            Self::Wayland(p) => p.height(),
            Self::Xvnc(p) => p.height(),
        }
    }
    pub fn display_size(&self) -> (u32, u32) {
        match self {
            Self::Wayland(p) => p.display_size(),
            Self::Xvnc(p) => p.display_size(),
        }
    }
    pub fn using_shm(&self) -> bool {
        match self {
            Self::Wayland(p) => p.using_shm(),
            Self::Xvnc(_) => false,
        }
    }
    pub fn cursor_shape(&self) -> Option<cursor::Now> {
        match self {
            Self::Wayland(p) => p.cursor_shape(),
            Self::Xvnc(_) => None,
        }
    }
    pub fn pointer_position(&self) -> Option<(i32, i32)> {
        match self {
            Self::Wayland(p) => p.pointer_position(),
            Self::Xvnc(p) => p.pointer_position(),
        }
    }
    pub fn frame(&self) -> Result<Frame, ScreenError> {
        match self {
            Self::Wayland(p) => p.frame(),
            Self::Xvnc(p) => p.frame(),
        }
    }
    pub fn move_pointer(&self, x: i32, y: i32) {
        match self {
            Self::Wayland(p) => p.move_pointer(x, y),
            Self::Xvnc(p) => p.move_pointer(x, y),
        }
    }
    pub fn button(&self, button: Button, pressed: bool) {
        match self {
            Self::Wayland(p) => p.button(button, pressed),
            Self::Xvnc(p) => p.button(button, pressed),
        }
    }
    pub fn keysym(&self, keysym: u32, pressed: bool) {
        match self {
            Self::Wayland(p) => p.keysym(keysym, pressed),
            Self::Xvnc(p) => p.keysym(keysym, pressed),
        }
    }
    pub fn key(&self, name: &str, mods: &[String]) {
        match self {
            Self::Wayland(p) => p.key(name, mods),
            Self::Xvnc(p) => p.key(name, mods),
        }
    }
    pub fn type_text(&self, text: &str) {
        match self {
            Self::Wayland(p) => p.type_text(text),
            Self::Xvnc(p) => p.type_text(text),
        }
    }
    pub fn wayland_dir(&self) -> Option<&Path> {
        match self {
            Self::Wayland(p) => Some(p.dir()),
            Self::Xvnc(_) => None,
        }
    }
    pub fn x11_display(&self) -> Option<&str> {
        match self {
            Self::Wayland(_) => None,
            Self::Xvnc(p) => Some(p.display()),
        }
    }
}
pub fn use_xvnc() -> bool {
    let forced_wayland =
        std::env::var("AIXODIA_SCREEN_BACKEND").is_ok_and(|v| v.eq_ignore_ascii_case("wayland"));
    !forced_wayland && xvnc::available()
}
fn shared_xvnc(width: u32, height: u32) -> Result<Arc<xvnc::Pane>, String> {
    static SHARED: OnceLock<Mutex<Option<Arc<xvnc::Pane>>>> = OnceLock::new();
    let slot = SHARED.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pane) = guard.as_ref() {
        return Ok(Arc::clone(pane));
    }
    let pane = Arc::new(xvnc::Pane::open(width, height).map_err(|e| e.to_string())?);
    let runtime_dir = std::env::temp_dir().join(format!("aixodia-x11-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&runtime_dir);
    let _ = std::fs::set_permissions(
        &runtime_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    );
    launch::launch_browser_x11(pane.display(), &runtime_dir);
    *guard = Some(Arc::clone(&pane));
    Ok(pane)
}
fn open_backend(width: u32, height: u32) -> Result<Backend, String> {
    let forced_wayland =
        std::env::var("AIXODIA_SCREEN_BACKEND").is_ok_and(|v| v.eq_ignore_ascii_case("wayland"));
    if !forced_wayland {
        if let Err(err) = xvnc::ensure_installed() {
            tracing::warn!(%err, "Xvnc auto-install failed; falling back to wayland backend");
        }
    }
    if use_xvnc() {
        tracing::info!(backend = "xvnc", width, height, "selecting screen backend");
        Ok(Backend::Xvnc(shared_xvnc(width, height)?))
    } else {
        tracing::info!(
            backend = "wayland",
            width,
            height,
            "selecting screen backend"
        );
        Ok(Backend::Wayland(
            wayland::shared(width, height).map_err(|e| e.to_string())?,
        ))
    }
}
pub struct Panes {
    pub source: Backend,
    pub events: Events,
}
pub struct Events {
    pane: Backend,
}
impl Events {
    pub fn new(pane: Backend) -> Self {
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
    let source = open_backend(width, height)?;
    let events = Events {
        pane: source.clone(),
    };
    Ok(Panes { source, events })
}
pub fn open_events(width: u32, height: u32) -> Result<Events, String> {
    let pane = open_backend(width, height)?;
    Ok(Events { pane })
}
pub fn frame(pane: &Backend) -> Result<Frame, ScreenError> {
    pane.frame()
}
