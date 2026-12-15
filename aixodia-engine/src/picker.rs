//! The arrow-key gateway picker: raw-mode terminal drawing for the
//! first-run Quick Tunnel / LAN choice, split out of the launcher so the
//! TUI machinery does not sit between the commands it serves.

use std::io::Write as _;

use crate::launcher::{die, interactive};

/// Physical terminal rows a visible line of `len` characters occupies at
/// `cols` columns (a line exactly `cols` long is still one row until the
/// next character wraps it).
pub(crate) fn wrapped_rows(len: usize, cols: usize) -> usize {
    if cols == 0 {
        return 1;
    }
    len.div_ceil(cols).max(1)
}

fn terminal_cols() -> usize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    for fd in [1, 0] {
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
            return ws.ws_col as usize;
        }
    }
    80
}

enum ByteRead {
    Byte(u8),
    Timeout,
    Eof,
}

fn read_byte_timeout(fd: i32, timeout_ms: i32) -> ByteRead {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if ready <= 0 {
        return ByteRead::Timeout;
    }
    let mut byte = [0u8; 1];
    let n = unsafe { libc::read(fd, byte.as_mut_ptr() as *mut libc::c_void, 1) };
    if n == 1 {
        ByteRead::Byte(byte[0])
    } else {
        // poll said readable but read gave 0: the terminal went away. The
        // caller must not spin on this as if it were a timeout.
        ByteRead::Eof
    }
}

fn select_frame(sel: usize) -> (Vec<String>, Vec<String>) {
    let labels = ["Quick Tunnel", "LAN only"];
    let mut plain = vec!["◆  Choose how phones reach this engine".to_string()];
    let mut styled = vec![
        "\x1b[1;38;2;184;227;231m◆\x1b[0m  \x1b[1mChoose how phones reach this engine\x1b[0m"
            .to_string(),
    ];
    for (i, label) in labels.iter().enumerate() {
        let tag = if i == 0 { " (default)" } else { "" };
        if i == sel {
            plain.push(format!("│  ● {label}{tag}"));
            styled.push(format!(
                "\x1b[38;5;244m│\x1b[0m  \x1b[1;38;2;184;227;231m●\x1b[0m \x1b[1m{label}{tag}\x1b[0m"
            ));
        } else {
            plain.push(format!("│  ○ {label}{tag}"));
            styled.push(format!(
                "\x1b[38;5;244m│\x1b[0m  \x1b[38;5;244m○\x1b[0m \x1b[38;5;244m{label}{tag}\x1b[0m"
            ));
        }
    }
    plain.push("└  ↑↓ navigate • Enter to select".to_string());
    styled.push("\x1b[38;5;244m└\x1b[0m  \x1b[2m↑↓ navigate • Enter to select\x1b[0m".to_string());
    (plain, styled)
}

/// Diff-based redraw, like clack's renderer: wrap first, count the wrapped
/// height, skip unchanged frames, and rewrite only from the first changed
/// line downward (erase-down, then the rest).
fn render_select_frame(
    sel: usize,
    cols: usize,
    prev_plain: &mut Vec<String>,
    prev_styled: &mut Vec<String>,
    prev_height: &mut usize,
) {
    let (plain, styled) = select_frame(sel);
    if plain == *prev_plain && styled == *prev_styled {
        return;
    }
    let mut first = 0;
    while first < styled.len()
        && styled[first] == prev_styled.get(first).cloned().unwrap_or_default()
    {
        first += 1;
    }
    let mut out = String::new();
    if *prev_height > 0 {
        let up = prev_height.saturating_sub(1);
        if up > 0 {
            out.push_str(&format!("\x1b[{up}A"));
        }
        out.push('\r');
        let down: usize = plain[..first]
            .iter()
            .map(|l| wrapped_rows(l.chars().count(), cols))
            .sum();
        if down > 0 {
            out.push_str(&format!("\x1b[{down}B"));
        }
    }
    out.push_str("\x1b[J");
    for (j, line) in styled.iter().enumerate().skip(first) {
        out.push_str(line);
        if j + 1 < styled.len() {
            out.push('\n');
        }
    }
    print!("{out}");
    let _ = std::io::stdout().flush();
    *prev_height = plain
        .iter()
        .map(|l| wrapped_rows(l.chars().count(), cols))
        .sum();
    *prev_plain = plain;
    *prev_styled = styled;
}

/// Restores the terminal on drop (and shows the cursor again).
struct Restore(libc::termios);

impl Drop for Restore {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.0);
        }
        print!("\x1b[?25h");
        let _ = std::io::stdout().flush();
    }
}

/// The previous frame's lines, so a redraw only rewrites what changed.
struct PickerDraw {
    cols: usize,
    prev_plain: Vec<String>,
    prev_styled: Vec<String>,
    prev_height: usize,
}

impl PickerDraw {
    fn draw(&mut self, sel: usize) {
        render_select_frame(
            sel,
            self.cols,
            &mut self.prev_plain,
            &mut self.prev_styled,
            &mut self.prev_height,
        );
    }
}

enum PickerKey {
    /// Enter / a digit jump: finish with this selection.
    Done(usize),
    /// Escape-that-is-not-an-arrow, Ctrl-C, q: abort.
    Cancel,
    /// Toggle or ignore: redraw and keep waiting.
    Redraw,
}

/// What one keypress means. Escape sequences are read here (two more bytes,
/// briefly) so an arrow key is one keypress, not three.
fn picker_key(byte: u8, sel: usize) -> PickerKey {
    let toggle = || PickerKey::Redraw;
    match byte {
        b'\n' | b'\r' => PickerKey::Done(sel),
        b'1' => PickerKey::Done(0),
        b'2' => PickerKey::Done(1),
        b'j' | b'J' | b'k' | b'K' => toggle(),
        0x1b => {
            let read_opt = |ms: i32| match read_byte_timeout(0, ms) {
                ByteRead::Byte(b) => Some(b),
                _ => None,
            };
            match (read_opt(200), read_opt(200)) {
                (Some(b'['), Some(b'A' | b'B')) | (Some(b'O'), Some(b'A' | b'B')) => toggle(),
                _ => PickerKey::Cancel,
            }
        }
        0x03 | b'q' | b'Q' => PickerKey::Cancel,
        _ => PickerKey::Redraw,
    }
}

/// Arrow-key gateway choice (Quick Tunnel default, or LAN), drawn in place
/// in raw mode like the `opencode pair --remote` prompt. No terminal means
/// no menu: the Quick default is taken silently.
pub(crate) fn choose_gateway_arrow() -> String {
    if !interactive() {
        return "quick".to_string();
    }
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(0, &mut orig) } != 0 {
        return "quick".to_string();
    }
    let _guard = Restore(orig);
    let mut raw = orig;
    unsafe {
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(0, libc::TCSANOW, &raw);
    }
    let keys = ["quick", "lan"];
    let mut sel = 0usize;
    let mut cancelled = false;
    let mut draw = PickerDraw {
        cols: terminal_cols(),
        prev_plain: Vec::new(),
        prev_styled: Vec::new(),
        prev_height: 0,
    };
    print!("\x1b[?25l");
    draw.draw(sel);
    loop {
        let byte = match read_byte_timeout(0, -1) {
            ByteRead::Byte(byte) => byte,
            ByteRead::Eof => {
                cancelled = true;
                break;
            }
            ByteRead::Timeout => continue,
        };
        match picker_key(byte, sel) {
            PickerKey::Done(chosen) => {
                sel = chosen;
                draw.draw(sel);
                break;
            }
            PickerKey::Cancel => {
                cancelled = true;
                break;
            }
            PickerKey::Redraw => {
                if matches!(byte, b'j' | b'J' | b'k' | b'K' | 0x1b) {
                    sel = 1 - sel;
                }
                draw.draw(sel);
            }
        }
    }
    if cancelled {
        // Restore the terminal before exiting: die() is process::exit, which
        // skips destructors and used to leave the shell in raw mode with a
        // hidden cursor.
        drop(_guard);
        die("installation cancelled before downloading anything");
    }
    println!();
    keys[sel].to_string()
}
