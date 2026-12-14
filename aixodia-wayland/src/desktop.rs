//! The desktop itself: the colour behind every window, and the things drawn on
//! it that are not a client — a title, a row of app tiles with their names, and
//! a line that says what a click does.
//!
//! A pane with no window in it used to be a navy rectangle with one tiny tile in
//! a corner, and measured on the real machine that is indistinguishable from a
//! compositor that has stopped working. The browser was then started again
//! whenever nothing was open, which is not what a desktop does: a desktop leaves
//! the space and offers a way to fill it. So the space is furnished instead —
//! tiles with names, drawn in pixels we own — and nothing is started unless a
//! tile is clicked.
//!
//! There is no font engine here. A glyph is five columns of seven bits in a table
//! below, drawn from the same arithmetic as the tile around it, which keeps this
//! file testable and keeps the desktop independent of any toolkit.

/// The colour behind every window.
pub const BACKGROUND: u32 = 0xff10_1a2b;

/// The launcher tile: a square at the bottom left, clear of a window's corner.
pub const TILE: i32 = 56;
pub const MARGIN: i32 = 16;
pub const RADIUS: i32 = 12;

/// The tile's face and the glyph on it.
const FACE: u32 = 0xff2a_3654;
const EDGE: u32 = 0xff3d_4d72;
const GLYPH: u32 = 0xffc9_d3e8;

/// The desktop's own furniture: a heading, the labels under the tiles, a hint.
const TITLE_COLOUR: u32 = 0xff8f_a4c9;
const LABEL_COLOUR: u32 = 0xff9f_b0cd;
const HINT_COLOUR: u32 = 0xff5d_6f8e;

/// An app the desktop offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum App {
    Browser,
}

impl App {
    /// The name under the tile, and what the launcher is asked for.
    pub fn name(self) -> &'static str {
        match self {
            App::Browser => "BROWSER",
        }
    }
}

/// Every app the desktop offers, in the order they are drawn.
pub const APPS: [App; 1] = [App::Browser];

/// The size of an app tile, and how far apart a column of them sits.
///
/// They are small and down the left edge, the way a desktop keeps its icons, and
/// not in the middle of the screen: the middle of a desktop is where a stray tap
/// lands, and a tap must not open anything.
const APP_TILE: i32 = 64;
const APP_GAP: i32 = 20;
const APP_LABEL: i32 = 14;
const APP_TOP: i32 = 76;

/// The pixels a draw call writes into, and how wide one row of them is.
///
/// Every helper below used to take `frame` and `width` as two separate
/// arguments at two dozen call sites, in that order, at every one of them.
/// Naming the pair once means a draw call cannot pass the wrong width, and a
/// rectangle can be named too, instead of being four loose numbers in a row.
pub struct Canvas<'a> {
    pixels: &'a mut [u32],
    width: u32,
}

impl<'a> Canvas<'a> {
    pub fn new(pixels: &'a mut [u32], width: u32) -> Self {
        Self { pixels, width }
    }

    /// How many pixels one row holds.
    fn row(&self) -> usize {
        self.width.max(1) as usize
    }

    /// How many rows there are, as the pixels themselves report.
    fn rows(&self) -> i32 {
        (self.pixels.len() / self.row()) as i32
    }

    fn fill(&mut self, colour: u32) {
        self.pixels.fill(colour);
    }

    /// One row of pixels, clipped to what the canvas holds.
    fn row_mut(&mut self, y: i32, x0: i32, x1: i32) -> Option<&mut [u32]> {
        if y < 0 || y >= self.rows() {
            return None;
        }
        let row = self.row();
        let x0 = x0.max(0) as usize;
        let x1 = (x1.max(0) as usize).min(row);
        if x1 <= x0 {
            return None;
        }
        let start = y as usize * row + x0;
        self.pixels.get_mut(start..start + (x1 - x0))
    }
}

/// A rectangle in canvas coordinates: where it starts, and how big it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Area {
    fn at(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
}

/// Where a tile's top left corner sits, for a desktop of this size.
pub fn tile_at(index: usize, _width: u32, _height: u32) -> (i32, i32) {
    let left = MARGIN + 8;
    let top = APP_TOP + index as i32 * (APP_TILE + APP_LABEL + APP_GAP);
    (left, top)
}

/// The app under a point on the desktop, or None when the point is the desktop.
pub fn app_at(x: f64, y: f64, width: u32, height: u32) -> Option<App> {
    for (index, app) in APPS.iter().enumerate() {
        let (left, top) = tile_at(index, width, height);
        if x >= f64::from(left)
            && x < f64::from(left + APP_TILE)
            && y >= f64::from(top)
            && y < f64::from(top + APP_TILE)
        {
            return Some(*app);
        }
    }
    None
}

/// Whether a point on the desktop is on a launcher tile.
pub fn contains(x: f64, y: f64, width: u32, height: u32) -> bool {
    app_at(x, y, width, height).is_some()
}

/// Draws the desktop: the background, its heading, the app tiles and a hint.
pub fn draw(frame: &mut [u32], width: u32, height: u32) {
    let mut canvas = Canvas::new(frame, width);
    canvas.fill(BACKGROUND);
    text(
        &mut canvas,
        MARGIN + 8,
        MARGIN + 8,
        "AXODIA",
        2,
        TITLE_COLOUR,
    );
    for (index, app) in APPS.iter().enumerate() {
        let (left, top) = tile_at(index, width, height);
        rounded_rect(
            &mut canvas,
            Area::at(left, top, APP_TILE, APP_TILE),
            RADIUS,
            EDGE,
        );
        rounded_rect(
            &mut canvas,
            Area::at(left + 1, top + 1, APP_TILE - 2, APP_TILE - 2),
            RADIUS - 1,
            FACE,
        );
        glyph(&mut canvas, left, top);
        let label = app.name();
        let text_width = text_width(label, 1);
        text(
            &mut canvas,
            left + (APP_TILE - text_width) / 2,
            top + APP_TILE + 10,
            label,
            1,
            LABEL_COLOUR,
        );
    }
    let hint = "CLICK A TILE TO OPEN AN APP";
    let hint_width = text_width(hint, 1);
    text(
        &mut canvas,
        (width as i32 - hint_width) / 2,
        height as i32 - MARGIN - 14,
        hint,
        1,
        HINT_COLOUR,
    );
}

/// An app window: a frame with a bar across its top, three dots on the bar.
fn glyph(canvas: &mut Canvas, left: i32, top: i32) {
    let w = 32;
    let h = 28;
    let x = left + (APP_TILE - w) / 2;
    let y = top + (APP_TILE - h) / 2;
    let dot = 2;
    // The window's frame, two pixels of it.
    for t in 0..2 {
        rect(canvas, Area::at(x + t, y + t, w - 2 * t, h - 2 * t), GLYPH);
    }
    // The bar's lower edge, so the frame reads as a window and not a rectangle.
    rect(canvas, Area::at(x + 2, y + 9, w - 4, 2), GLYPH);
    // Three dots on the bar.
    for i in 0..3 {
        rect(canvas, Area::at(x + 5 + i * 6, y + 3, dot, dot), GLYPH);
    }
}

fn rect(canvas: &mut Canvas, area: Area, colour: u32) {
    if area.w <= 0 || area.h <= 0 {
        return;
    }
    let x1 = area.x + area.w;
    for row in area.y..area.y + area.h {
        if let Some(slice) = canvas.row_mut(row, area.x, x1) {
            slice.fill(colour);
        }
    }
}

/// A filled rectangle with its corners taken off, one row at a time.
fn rounded_rect(canvas: &mut Canvas, area: Area, radius: i32, colour: u32) {
    let (x, y, w, h) = (area.x, area.y, area.w, area.h);
    if w <= 0 || h <= 0 {
        return;
    }
    let radius = radius.min(w / 2).min(h / 2).max(0);
    for row in 0..h {
        // How far in this row starts, from the corner's circle.
        let inset = if row < radius {
            radius - circle_inset(radius, row)
        } else if row >= h - radius {
            radius - circle_inset(radius, h - 1 - row)
        } else {
            0
        };
        rect(
            canvas,
            Area::at(x + inset, y + row, w - 2 * inset, 1),
            colour,
        );
    }
}

/// Half-width of a circle of `radius` at `row` from its top edge.
fn circle_inset(radius: i32, row: i32) -> i32 {
    let dy = f64::from(radius - row - 1);
    let r = f64::from(radius);
    let dx = (r * r - dy * dy).max(0.0).sqrt();
    // Rounded up, so a corner never loses a pixel it should keep.
    (r - dx).ceil() as i32
}

// --- the taskbar -----------------------------------------------------------
//
// A bar across the bottom of the screen, outside the area a window is given, with
// one button per app and one per open window. It is drawn over the desktop and
// never under a window, so it is reachable with a browser filling the screen —
// which is the whole point of a taskbar.

/// The bar's height, taken out of the display before a window is sized.
pub const TASKBAR: i32 = 40;

/// The bar's face, its buttons and their labels.
const BAR: u32 = 0xff16_2338;
const BAR_EDGE: u32 = 0xff20_2f4a;
const BUTTON: u32 = 0xff22_3049;
const BUTTON_EDGE: u32 = 0xff33_4665;
const BUTTON_NOW: u32 = 0xff2f_4568;

/// The part of the display a window gets: everything above the bar.
pub fn work_area(width: u32, height: u32) -> (u32, u32) {
    (width, (height as i32 - TASKBAR).max(1) as u32)
}

/// What a click on the bar asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Task {
    /// Start this app (or show it, if it is already running).
    Open(App),
    /// Bring this open window to the front.
    Raise(usize),
}

/// Where a button on the bar sits, in desktop coordinates.
fn bar_button(index: usize, height: u32) -> (i32, i32, i32, i32) {
    let top = height as i32 - TASKBAR + 6;
    let size = TASKBAR - 12;
    let x = 8 + index as i32 * (size + 6);
    (x, top, size, size)
}

/// Where a window's button sits, after every app button.
fn window_button(index: usize, apps: usize, height: u32) -> (i32, i32, i32, i32) {
    let (ax, _, _, _) = bar_button(apps, height);
    let x = ax + index as i32 * 172;
    (x, height as i32 - TASKBAR + 6, 160, TASKBAR - 12)
}

/// Whether a point is on the bar at all.
pub fn on_bar(y: f64, _width: u32, height: u32) -> bool {
    y >= f64::from(height as i32 - TASKBAR)
}

/// What a click on the bar asks for, or None when the click is not on a button.
pub fn bar_at(x: f64, y: f64, width: u32, height: u32, windows: usize) -> Option<Task> {
    if !on_bar(y, width, height) {
        return None;
    }
    for (index, app) in APPS.iter().enumerate() {
        let (left, top, w, h) = bar_button(index, height);
        if inside(x, y, left, top, w, h) {
            return Some(Task::Open(*app));
        }
    }
    for window in 0..windows.min(8) {
        let (left, top, w, h) = window_button(window, APPS.len(), height);
        if inside(x, y, left, top, w, h) {
            return Some(Task::Raise(window));
        }
    }
    None
}

fn inside(x: f64, y: f64, left: i32, top: i32, w: i32, h: i32) -> bool {
    x >= f64::from(left) && x < f64::from(left + w) && y >= f64::from(top) && y < f64::from(top + h)
}

/// Draws the bar: its face, an app button each, and a button per open window.
pub fn draw_bar(frame: &mut [u32], width: u32, height: u32, titles: &[&str], front: Option<usize>) {
    // A display shorter than the bar has no room for a bar: drawing one would paint
    // the whole screen with it.
    if height as i32 <= TASKBAR {
        return;
    }
    let mut canvas = Canvas::new(frame, width);
    let top = height as i32 - TASKBAR;
    rect(&mut canvas, Area::at(0, top, width as i32, TASKBAR), BAR);
    rect(&mut canvas, Area::at(0, top, width as i32, 1), BAR_EDGE);
    for (index, app) in APPS.iter().enumerate() {
        let (left, btp, w, h) = bar_button(index, height);
        rounded_rect(&mut canvas, Area::at(left, btp, w, h), 6, BUTTON_EDGE);
        rounded_rect(
            &mut canvas,
            Area::at(left + 1, btp + 1, w - 2, h - 2),
            5,
            BUTTON,
        );
        let glyph_width = text_width(app.name(), 1);
        // The app's initial, because a 22-pixel button holds one letter and not
        // eight: the name is under the tile on the desktop.
        let _ = glyph_width;
        let initial = app.name().chars().next().unwrap_or('?').to_string();
        let initial_width = text_width(&initial, 1);
        text(
            &mut canvas,
            left + (w - initial_width) / 2,
            btp + (h - GLYPH_HEIGHT) / 2,
            &initial,
            1,
            GLYPH,
        );
    }
    for (index, title) in titles.iter().take(8).enumerate() {
        let (left, btp, w, h) = window_button(index, APPS.len(), height);
        let face = if front == Some(index) {
            BUTTON_NOW
        } else {
            BUTTON
        };
        rounded_rect(&mut canvas, Area::at(left, btp, w, h), 6, BUTTON_EDGE);
        rounded_rect(
            &mut canvas,
            Area::at(left + 1, btp + 1, w - 2, h - 2),
            5,
            face,
        );
        let label = short_title(title, w - 16);
        text(
            &mut canvas,
            left + 8,
            btp + (h - GLYPH_HEIGHT) / 2,
            &label,
            1,
            LABEL_COLOUR,
        );
    }
}

/// A window's title, cut to the letters a button can hold.
/// A browser tacks its own name onto every window title, and the name is no
/// use on a button: "about:blank - Google Chrome" is about the page, and the
/// suffix is what pushed the label past its button and cut it mid-word.
const BROWSER_TITLE_SUFFIXES: [&str; 9] = [
    "Google Chrome",
    "Chromium",
    "Mozilla Firefox",
    "Firefox",
    "Microsoft Edge",
    "Brave",
    "Vivaldi",
    "Opera",
    "LibreWolf",
];

fn short_title(title: &str, room: i32) -> String {
    let mut title = title;
    for suffix in BROWSER_TITLE_SUFFIXES {
        if let Some(stripped) = title.strip_suffix(suffix) {
            let stripped = stripped.trim_end();
            match stripped.strip_suffix('-') {
                Some(without_dash) => {
                    let without_dash = without_dash.trim_end();
                    if !without_dash.is_empty() {
                        title = without_dash;
                    }
                    // A window whose whole title was the browser's name keeps it.
                }
                None => {
                    if !stripped.is_empty() {
                        title = stripped;
                    }
                }
            }
            break;
        }
    }
    let keep = (room / (GLYPH_WIDTH + GLYPH_GAP)).max(1) as usize;
    let mut out: String = title
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ' || *c == '-')
        .take(keep)
        .collect();
    if out.trim().is_empty() {
        out = "WINDOW".into();
    }
    out
}

// --- the desktop's own menu ------------------------------------------------
//
// A right click on the desktop opens it. Its entries are the things a desktop can
// do with nothing selected: start an app, or shut a window — the two actions the
// compositor can carry out itself.

/// A rectangle on the desktop, in desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

const MENU_ITEM: i32 = 30;
const MENU_PAD: i32 = 6;
const MENU_WIDTH: i32 = 208;
const MENU_FACE: u32 = 0xff1d_2a42;
const MENU_EDGE: u32 = 0xff3a_4d70;
const MENU_HOT: u32 = 0xff2c_3f63;

/// An entry in the desktop's menu, and what it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    Open(App),
    /// Send this window the close it would get from its own close button.
    Close(usize),
}

/// The entries the menu offers with these windows open.
pub fn menu_entries(windows: &[&str]) -> Vec<(String, Entry)> {
    let mut entries = vec![("OPEN BROWSER".to_string(), Entry::Open(App::Browser))];
    for (index, title) in windows.iter().enumerate() {
        let label = format!("CLOSE {}", short_title(title, 120));
        entries.push((label, Entry::Close(index)));
    }
    entries
}

/// Where the menu sits: at the pointer, kept on the screen.
pub fn menu_rect(x: i32, y: i32, width: u32, height: u32, items: usize) -> Rect {
    let h = MENU_PAD * 2 + items as i32 * MENU_ITEM;
    let max_x = width as i32 - MENU_WIDTH - 4;
    let max_y = height as i32 - TASKBAR - h - 4;
    Rect {
        x: x.clamp(4, max_x.max(4)),
        y: y.clamp(4, max_y.max(4)),
        width: MENU_WIDTH,
        height: h,
    }
}

/// The entry under a point, if the point is on the menu at all.
pub fn menu_at(menu: Rect, x: f64, y: f64, items: usize) -> Option<usize> {
    if !inside(x, y, menu.x, menu.y, menu.width, menu.height) {
        return None;
    }
    let row = (y as i32 - menu.y - MENU_PAD) / MENU_ITEM;
    if row < 0 || row as usize >= items {
        return None;
    }
    Some(row as usize)
}

/// Draws the menu over whatever is there.
pub fn draw_menu(frame: &mut [u32], width: u32, height: u32, menu: Rect, labels: &[String]) {
    let _ = height;
    let mut canvas = Canvas::new(frame, width);
    rounded_rect(
        &mut canvas,
        Area::at(menu.x, menu.y, menu.width, menu.height),
        8,
        MENU_EDGE,
    );
    rounded_rect(
        &mut canvas,
        Area::at(menu.x + 1, menu.y + 1, menu.width - 2, menu.height - 2),
        7,
        MENU_FACE,
    );
    for (index, label) in labels.iter().enumerate() {
        text(
            &mut canvas,
            menu.x + 12,
            menu.y + MENU_PAD + index as i32 * MENU_ITEM + (MENU_ITEM - GLYPH_HEIGHT) / 2,
            label,
            1,
            LABEL_COLOUR,
        );
    }
}

/// The row under the pointer, for a hovering highlight.
pub fn menu_highlight(frame: &mut [u32], width: u32, menu: Rect, row: usize) {
    if row as i32 >= (menu.height - MENU_PAD * 2) / MENU_ITEM {
        return;
    }
    let mut canvas = Canvas::new(frame, width);
    rounded_rect(
        &mut canvas,
        Area::at(
            menu.x + 3,
            menu.y + MENU_PAD + row as i32 * MENU_ITEM,
            menu.width - 6,
            MENU_ITEM,
        ),
        5,
        MENU_HOT,
    );
}

// --- text -------------------------------------------------------------------
//
// Five columns of seven rows per glyph, one byte per column, bit 0 at the top.
// Latin capitals, digits and the few marks a label needs: a desktop with names on
// its tiles and no font engine behind it.

const GLYPH_HEIGHT: i32 = 7;
const GLYPH_WIDTH: i32 = 5;
const GLYPH_GAP: i32 = 1;

/// The columns of one character, or of a blank when the table has no glyph for it.
fn columns(c: char) -> [u8; 5] {
    match c.to_ascii_uppercase() {
        'A' => [0x7e, 0x11, 0x11, 0x11, 0x7e],
        'B' => [0x7f, 0x49, 0x49, 0x49, 0x36],
        'C' => [0x3e, 0x41, 0x41, 0x41, 0x22],
        'D' => [0x7f, 0x41, 0x41, 0x41, 0x3e],
        'E' => [0x7f, 0x49, 0x49, 0x49, 0x41],
        'F' => [0x7f, 0x09, 0x09, 0x09, 0x01],
        'G' => [0x3e, 0x41, 0x49, 0x49, 0x7a],
        'H' => [0x7f, 0x08, 0x08, 0x08, 0x7f],
        'I' => [0x00, 0x41, 0x7f, 0x41, 0x00],
        'J' => [0x20, 0x40, 0x41, 0x3f, 0x01],
        'K' => [0x7f, 0x08, 0x14, 0x22, 0x41],
        'L' => [0x7f, 0x40, 0x40, 0x40, 0x40],
        'M' => [0x7f, 0x02, 0x0c, 0x02, 0x7f],
        'N' => [0x7f, 0x04, 0x08, 0x10, 0x7f],
        'O' => [0x3e, 0x41, 0x41, 0x41, 0x3e],
        'P' => [0x7f, 0x09, 0x09, 0x09, 0x06],
        'Q' => [0x3e, 0x41, 0x51, 0x21, 0x5e],
        'R' => [0x7f, 0x09, 0x19, 0x29, 0x46],
        'S' => [0x46, 0x49, 0x49, 0x49, 0x31],
        'T' => [0x01, 0x01, 0x7f, 0x01, 0x01],
        'U' => [0x3f, 0x40, 0x40, 0x40, 0x3f],
        'V' => [0x1f, 0x20, 0x40, 0x20, 0x1f],
        'W' => [0x3f, 0x40, 0x38, 0x40, 0x3f],
        'X' => [0x63, 0x14, 0x08, 0x14, 0x63],
        'Y' => [0x07, 0x08, 0x70, 0x08, 0x07],
        'Z' => [0x61, 0x51, 0x49, 0x45, 0x43],
        '0' => [0x3e, 0x51, 0x49, 0x45, 0x3e],
        '1' => [0x00, 0x42, 0x7f, 0x40, 0x00],
        '2' => [0x42, 0x61, 0x51, 0x49, 0x46],
        '3' => [0x21, 0x41, 0x45, 0x4b, 0x31],
        '4' => [0x18, 0x14, 0x12, 0x7f, 0x10],
        '5' => [0x27, 0x45, 0x45, 0x45, 0x39],
        '6' => [0x3c, 0x4a, 0x49, 0x49, 0x30],
        '7' => [0x01, 0x71, 0x09, 0x05, 0x03],
        '8' => [0x36, 0x49, 0x49, 0x49, 0x36],
        '9' => [0x06, 0x49, 0x49, 0x29, 0x1e],
        ' ' => [0, 0, 0, 0, 0],
        _ => [0, 0, 0, 0, 0],
    }
}

/// How wide a string is, in pixels, at a scale.
pub fn text_width(text: &str, scale: i32) -> i32 {
    let count = text.chars().count() as i32;
    if count == 0 {
        return 0;
    }
    (count * (GLYPH_WIDTH + GLYPH_GAP) - GLYPH_GAP) * scale
}

/// Draws a string of capitals and digits, one glyph at a time.
fn text(canvas: &mut Canvas, x: i32, y: i32, what: &str, scale: i32, colour: u32) {
    let mut pen = x;
    for character in what.chars() {
        let columns = columns(character);
        for (index, bits) in columns.iter().enumerate() {
            for row in 0..GLYPH_HEIGHT {
                if bits & (1 << row) == 0 {
                    continue;
                }
                rect(
                    canvas,
                    Area::at(pen + index as i32 * scale, y + row * scale, scale, scale),
                    colour,
                );
            }
        }
        pen += (GLYPH_WIDTH + GLYPH_GAP) * scale;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_browser_s_own_name_is_not_the_label_of_its_page() {
        // The title Chrome reports carries the program's name after the page's;
        // the button is about the page, and the suffix is what cut the label
        // mid-word. The label keeps the title's own case: `columns` uppercases
        // a glyph when it draws it, so the case is a rendering decision and not
        // one `short_title` makes.
        assert_eq!(
            short_title("about:blank - Google Chrome", 144),
            "aboutblank"
        );
        assert_eq!(short_title("Untitled - Google Chrome", 144), "Untitled");
        // A title that is nothing but the browser's name keeps it whole.
        assert_eq!(short_title("Google Chrome", 144), "Google Chrome");
    }

    #[test]
    fn the_tiles_are_on_the_desktop_and_the_desktop_is_not_a_tile() {
        let (width, height) = (1280, 720);
        let (left, top) = tile_at(0, width, height);
        assert!(
            contains(f64::from(left) + 4.0, f64::from(top) + 4.0, width, height),
            "inside the tile"
        );
        assert!(
            !contains(f64::from(left) - 4.0, f64::from(top) + 4.0, width, height),
            "left of the tile"
        );
        assert!(
            !contains(2.0, 2.0, width, height),
            "the heading is not a launcher"
        );
    }

    /// The disease this layout answers: a tile in the middle of the screen opens an
    /// app for any stray tap, and a tap on a closing window lands in the middle.
    #[test]
    fn the_middle_of_the_screen_opens_nothing() {
        let (width, height) = (1280, 720);
        for (x, y) in [
            (640.0, 360.0),
            (640.0, 240.0),
            (900.0, 500.0),
            (1200.0, 690.0),
        ] {
            assert_eq!(app_at(x, y, width, height), None, "tile under {x},{y}");
        }
    }

    #[test]
    fn a_click_on_a_tile_names_the_app() {
        let (width, height) = (1280, 720);
        let (left, top) = tile_at(0, width, height);
        assert_eq!(
            app_at(f64::from(left) + 10.0, f64::from(top) + 10.0, width, height),
            Some(App::Browser)
        );
        assert_eq!(app_at(4.0, 4.0, width, height), None);
    }

    #[test]
    fn the_desktop_is_painted_even_when_nothing_is_open() {
        let (width, height) = (1280, 720);
        let mut frame = vec![0u32; (width * height) as usize];
        draw(&mut frame, width, height);
        assert_eq!(frame[0], BACKGROUND, "the top left corner is the desktop");
        let (left, top) = tile_at(0, width, height);
        // Inside the tile, clear of the glyph in its middle.
        // Clear of the rounded corner above and of the glyph below it.
        let face = ((top + 8) * width as i32 + left + 30) as usize;
        assert_eq!(frame[face], FACE, "the tile's face is where it should be");
    }

    /// The name under a tile is really drawn: a label is not a promise.
    #[test]
    fn a_label_is_drawn_under_its_tile() {
        let (width, height) = (1280, 720);
        let mut frame = vec![0u32; (width * height) as usize];
        draw(&mut frame, width, height);
        let (left, top) = tile_at(0, width, height);
        let label_row = top + APP_TILE + 10;
        let drawn = (left..left + APP_TILE)
            .filter(|x| frame[(label_row * width as i32 + *x) as usize] == LABEL_COLOUR)
            .count();
        assert!(
            drawn > 10,
            "the tile's name is drawn in its letters: {drawn}"
        );
    }

    #[test]
    fn a_tile_drawn_on_a_small_desktop_stays_on_it() {
        // A launcher that is off the screen is a launcher nobody can click.
        let (width, height) = (320, 200);
        let (left, top) = tile_at(0, width, height);
        assert!(left >= 0 && top >= 0);
        assert!(left + APP_TILE <= width as i32 && top + APP_TILE <= height as i32);
    }

    #[test]
    fn a_corner_is_rounded_rather_than_square() {
        let radius = 12;
        let top = circle_inset(radius, 0);
        assert!(
            top > 1 && top < radius,
            "the top row is inset, not cut off: {top}"
        );
        assert!(
            top > circle_inset(radius, radius / 2),
            "and the middle of the corner is less inset"
        );
        assert_eq!(
            circle_inset(radius, radius - 1),
            0,
            "the row where the corner meets the side is not inset at all"
        );
    }

    #[test]
    fn the_bar_is_at_the_bottom_and_a_window_is_not() {
        let (width, height) = (1280, 720);
        let (work_width, work_height) = work_area(width, height);
        assert_eq!(work_width, 1280);
        assert_eq!(work_height, 720 - TASKBAR as u32);
        assert!(on_bar(719.0, width, height), "the last row is the bar");
        assert!(
            on_bar(f64::from(work_height), width, height),
            "the bar's top row"
        );
        assert!(
            !on_bar(f64::from(work_height) - 1.0, width, height),
            "above it"
        );
    }

    #[test]
    fn a_click_on_the_bar_names_an_app_or_a_window() {
        let (width, height) = (1280, 720);
        let (left, top, w, h) = bar_button(0, height);
        let x = f64::from(left + w / 2);
        let y = f64::from(top + h / 2);
        assert_eq!(
            bar_at(x, y, width, height, 0),
            Some(Task::Open(App::Browser))
        );
        // The same point with a window open is still the app's button.
        assert_eq!(
            bar_at(x, y, width, height, 1),
            Some(Task::Open(App::Browser))
        );
        // A window's own button is to its right.
        let (wx, wtop, ww, wh) = window_button(0, APPS.len(), height);
        assert_eq!(
            bar_at(
                f64::from(wx + ww / 2),
                f64::from(wtop + wh / 2),
                width,
                height,
                1
            ),
            Some(Task::Raise(0))
        );
        assert_eq!(bar_at(640.0, 360.0, width, height, 1), None, "the desktop");
    }

    #[test]
    fn the_menu_names_what_it_can_do_and_stays_on_the_screen() {
        let (width, height) = (1280, 720);
        let entries = menu_entries(&["weather at DuckDuckGo"]);
        assert_eq!(entries.len(), 2, "an app and one window to close");
        assert_eq!(entries[0].1, Entry::Open(App::Browser));
        assert_eq!(entries[1].1, Entry::Close(0));
        assert!(entries[1].0.starts_with("CLOSE "), "{}", entries[1].0);
        // Opened at the bottom right corner it is moved in, not drawn off.
        let rect = menu_rect(1270, 700, width, height, entries.len());
        assert!(rect.x + rect.width <= width as i32);
        assert!(rect.y + rect.height <= height as i32 - TASKBAR);
        // Row two is the second entry, and the padding is not an entry.
        let row = f64::from(rect.y + MENU_PAD + MENU_ITEM + 5);
        assert_eq!(menu_at(rect, f64::from(rect.x + 20), row, 2), Some(1));
        assert_eq!(menu_at(rect, 2.0, 2.0, 2), None, "outside the menu");
    }

    #[test]
    fn a_title_is_cut_to_the_letters_a_button_holds() {
        let label = short_title("weather at DuckDuckGo — ☁ 32°", 160);
        assert!(label.len() <= 26, "{label}");
        assert!(label.chars().all(|c| c.is_ascii() || c == ' '), "{label}");
        assert_eq!(
            short_title("", 160),
            "WINDOW",
            "an empty title is still a name"
        );
    }

    #[test]
    fn text_gets_wider_with_its_letters() {
        assert_eq!(text_width("", 1), 0);
        assert!(text_width("BROWSER", 1) > text_width("BRO", 1));
        assert_eq!(text_width("AB", 2), 2 * text_width("AB", 1));
    }
}
