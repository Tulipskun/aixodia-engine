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
    frame.fill(BACKGROUND);
    text(
        frame,
        width,
        MARGIN + 8,
        MARGIN + 8,
        "AXODIA",
        2,
        TITLE_COLOUR,
    );
    for (index, app) in APPS.iter().enumerate() {
        let (left, top) = tile_at(index, width, height);
        rounded_rect(frame, width, left, top, APP_TILE, APP_TILE, RADIUS, EDGE);
        rounded_rect(
            frame,
            width,
            left + 1,
            top + 1,
            APP_TILE - 2,
            APP_TILE - 2,
            RADIUS - 1,
            FACE,
        );
        glyph(frame, width, left, top);
        let label = app.name();
        let text_width = text_width(label, 1);
        text(
            frame,
            width,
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
        frame,
        width,
        (width as i32 - hint_width) / 2,
        height as i32 - MARGIN - 14,
        hint,
        1,
        HINT_COLOUR,
    );
}

/// An app window: a frame with a bar across its top, three dots on the bar.
fn glyph(frame: &mut [u32], width: u32, left: i32, top: i32) {
    let w = 32;
    let h = 28;
    let x = left + (APP_TILE - w) / 2;
    let y = top + (APP_TILE - h) / 2;
    let dot = 2;
    // The window's frame, two pixels of it.
    for t in 0..2 {
        rect(frame, width, x + t, y + t, w - 2 * t, h - 2 * t, GLYPH);
    }
    // The bar's lower edge, so the frame reads as a window and not a rectangle.
    rect(frame, width, x + 2, y + 9, w - 4, 2, GLYPH);
    // Three dots on the bar.
    for i in 0..3 {
        rect(frame, width, x + 5 + i * 6, y + 3, dot, dot, GLYPH);
    }
}

fn rect(frame: &mut [u32], width: u32, x: i32, y: i32, w: i32, h: i32, colour: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let (width, height) = (width as i32, frame.len() as i32 / width.max(1) as i32);
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(width);
    let y1 = (y + h).min(height);
    for row in y0..y1 {
        let start = (row * width + x0) as usize;
        let end = (row * width + x1) as usize;
        if let Some(slice) = frame.get_mut(start..end) {
            slice.fill(colour);
        }
    }
}

/// A filled rectangle with its corners taken off, one row at a time.
fn rounded_rect(
    frame: &mut [u32],
    width: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    colour: u32,
) {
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
        rect(frame, width, x + inset, y + row, w - 2 * inset, 1, colour);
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
fn text(frame: &mut [u32], width: u32, x: i32, y: i32, what: &str, scale: i32, colour: u32) {
    let mut pen = x;
    for character in what.chars() {
        let columns = columns(character);
        for (index, bits) in columns.iter().enumerate() {
            for row in 0..GLYPH_HEIGHT {
                if bits & (1 << row) == 0 {
                    continue;
                }
                rect(
                    frame,
                    width,
                    pen + index as i32 * scale,
                    y + row * scale,
                    scale,
                    scale,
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
    fn text_gets_wider_with_its_letters() {
        assert_eq!(text_width("", 1), 0);
        assert!(text_width("BROWSER", 1) > text_width("BRO", 1));
        assert_eq!(text_width("AB", 2), 2 * text_width("AB", 1));
    }
}
