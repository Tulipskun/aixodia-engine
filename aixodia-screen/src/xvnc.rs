//! Pure-Rust Xvnc (TigerVNC) + openbox backend with zero X11 library links.

use std::io::{self, IsTerminal, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::frame::{Button, Frame, ScreenError};

const RFB_VERSION: &[u8; 12] = b"RFB 003.008\n";
const SECURITY_NONE: u8 = 1;
const MSG_SET_PIXEL_FORMAT: u8 = 0;
const MSG_SET_ENCODINGS: u8 = 2;
const MSG_FB_UPDATE_REQUEST: u8 = 3;
const MSG_KEY_EVENT: u8 = 4;
const MSG_POINTER_EVENT: u8 = 5;
const ENCODING_RAW: i32 = 0;
const ENCODING_CURSOR: i32 = -239;

pub(crate) fn encode_pixel_format_bgrx() -> [u8; 20] {
    [
        MSG_SET_PIXEL_FORMAT,
        0,
        0,
        0,
        32,
        24,
        0,
        1,
        0,
        255,
        0,
        255,
        0,
        255,
        16,
        8,
        0,
        0,
        0,
        0,
    ]
}

fn encode_set_encodings() -> [u8; 12] {
    let mut b = [0u8; 12];
    b[0] = MSG_SET_ENCODINGS;
    b[2..4].copy_from_slice(&2u16.to_be_bytes());
    b[4..8].copy_from_slice(&ENCODING_RAW.to_be_bytes());
    b[8..12].copy_from_slice(&ENCODING_CURSOR.to_be_bytes());
    b
}

fn cursor_rect_byte_len(w: u16, h: u16) -> usize {
    let w = w as usize;
    let h = h as usize;
    w * h * 4 + w.div_ceil(8) * h
}

fn encode_fb_update_request(inc: bool, x: u16, y: u16, w: u16, h: u16) -> [u8; 10] {
    let mut b = [0u8; 10];
    b[0] = MSG_FB_UPDATE_REQUEST;
    b[1] = u8::from(inc);
    b[2..4].copy_from_slice(&x.to_be_bytes());
    b[4..6].copy_from_slice(&y.to_be_bytes());
    b[6..8].copy_from_slice(&w.to_be_bytes());
    b[8..10].copy_from_slice(&h.to_be_bytes());
    b
}

pub(crate) fn encode_pointer_event(x: u16, y: u16, mask: u8) -> [u8; 6] {
    let mut b = [0u8; 6];
    b[0] = MSG_POINTER_EVENT;
    b[1] = mask;
    b[2..4].copy_from_slice(&x.to_be_bytes());
    b[4..6].copy_from_slice(&y.to_be_bytes());
    b
}

pub(crate) fn encode_key_event(keysym: u32, down: bool) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[0] = MSG_KEY_EVENT;
    b[1] = u8::from(down);
    b[4..8].copy_from_slice(&keysym.to_be_bytes());
    b
}

pub(crate) struct RawRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

pub(crate) fn apply_raw_rect(fb: &mut [u8], fb_w: u32, fb_h: u32, rect: RawRect, data: &[u8]) {
    let (rx, ry, rw, rh) = (
        rect.x as usize,
        rect.y as usize,
        rect.w as usize,
        rect.h as usize,
    );
    let (fb_w, fb_h) = (fb_w as usize, fb_h as usize);
    for row in 0..rh {
        let dy = ry + row;
        if dy >= fb_h || rx >= fb_w {
            break;
        }
        let copy_len = rw.min(fb_w - rx) * 4;
        let src = row * rw * 4;
        let dst = (dy * fb_w + rx) * 4;
        if src + copy_len <= data.len() && dst + copy_len <= fb.len() {
            fb[dst..dst + copy_len].copy_from_slice(&data[src..src + copy_len]);
        }
    }
}

fn button_mask(button: Button) -> u8 {
    match button {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 4,
        Button::WheelUp => 8,
        Button::WheelDown => 16,
        Button::WheelLeft => 32,
        Button::WheelRight => 64,
    }
}

fn find_free_display() -> Option<u32> {
    for n in 90..=199 {
        let lock = format!("/tmp/.X{n}-lock");
        let sock = format!("/tmp/.X11-unix/X{n}");
        if !Path::new(&lock).exists() && !Path::new(&sock).exists() {
            return Some(n);
        }
    }
    None
}

fn pick_free_port() -> io::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn char_to_keysym(c: char) -> u32 {
    let cp = c as u32;
    match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        _c if (0x20..=0x7e).contains(&cp) => cp,
        _ => 0x0100_0000 | cp,
    }
}

fn key_name_to_keysym(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    let sym = match lower.as_str() {
        "return" | "enter" => 0xff0d,
        "escape" | "esc" => 0xff1b,
        "backspace" => 0xff08,
        "tab" => 0xff09,
        "space" => 0x0020,
        "delete" | "del" => 0xffff,
        "home" => 0xff50,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "pageup" | "page_up" => 0xff55,
        "pagedown" | "page_down" => 0xff56,
        "end" => 0xff57,
        "ctrl" | "control" => 0xffe3,
        "shift" => 0xffe1,
        "alt" => 0xffe9,
        "super" | "meta" => 0xffeb,
        _ if name.chars().count() == 1 => return name.chars().next().map(char_to_keysym),
        _ => return None,
    };
    Some(sym)
}

fn rfb_handshake(stream: &mut TcpStream) -> io::Result<(u16, u16)> {
    let mut ver = [0u8; 12];
    stream.read_exact(&mut ver)?;
    stream.write_all(RFB_VERSION)?;
    let mut ntypes = [0u8; 1];
    stream.read_exact(&mut ntypes)?;
    if ntypes[0] == 0 {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf)?;
        let mut msg = vec![0u8; u32::from_be_bytes(len_buf) as usize];
        stream.read_exact(&mut msg)?;
        return Err(io::Error::other(String::from_utf8_lossy(&msg).into_owned()));
    }
    let mut types = vec![0u8; ntypes[0] as usize];
    stream.read_exact(&mut types)?;
    if !types.contains(&SECURITY_NONE) {
        return Err(io::Error::other("Xvnc did not offer SecurityType None"));
    }
    stream.write_all(&[SECURITY_NONE])?;
    let mut sec_res = [0u8; 4];
    stream.read_exact(&mut sec_res)?;
    if u32::from_be_bytes(sec_res) != 0 {
        return Err(io::Error::other("RFB security handshake rejected"));
    }
    stream.write_all(&[1])?;
    let mut init = [0u8; 24];
    stream.read_exact(&mut init)?;
    let w = u16::from_be_bytes([init[0], init[1]]);
    let h = u16::from_be_bytes([init[2], init[3]]);
    let name_len = u32::from_be_bytes([init[20], init[21], init[22], init[23]]) as usize;
    let mut name = vec![0u8; name_len];
    stream.read_exact(&mut name)?;
    stream.write_all(&encode_pixel_format_bgrx())?;
    stream.write_all(&encode_set_encodings())?;
    stream.flush()?;
    Ok((w, h))
}

pub struct Pane {
    width: u32,
    height: u32,
    display: String,
    writer: Arc<Mutex<TcpStream>>,
    framebuffer: Arc<Mutex<Vec<u8>>>,
    pointer: Mutex<(i32, i32, u8)>,
    xvnc: Child,
    openbox: Option<Child>,
}

impl Drop for Pane {
    fn drop(&mut self) {
        if let Some(mut ob) = self.openbox.take() {
            let _ = ob.kill();
            let _ = ob.wait();
        }
        let _ = self.xvnc.kill();
        let _ = self.xvnc.wait();
    }
}

fn skip_server_message(reader: &mut TcpStream, msg_type: u8) -> bool {
    match msg_type {
        0 => return true,
        1 => {
            let mut hdr = [0u8; 5];
            if reader.read_exact(&mut hdr).is_err() {
                return false;
            }
            let count = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
            let mut skip = vec![0u8; count * 6];
            if !skip.is_empty() && reader.read_exact(&mut skip).is_err() {
                return false;
            }
            return true;
        }
        2 => return true,
        3 => {
            let mut hdr = [0u8; 7];
            if reader.read_exact(&mut hdr).is_err() {
                return false;
            }
            let mut remaining = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
            let mut buf = vec![0u8; remaining.min(64 * 1024)];
            while remaining > 0 {
                let chunk = remaining.min(buf.len());
                if reader.read_exact(&mut buf[..chunk]).is_err() {
                    return false;
                }
                remaining -= chunk;
            }
            return true;
        }
        other => {
            tracing::warn!(msg_type = other, "xvnc: unknown RFB server message");
            return false;
        }
    }
}

fn set_root_background(display: &str) {
    let dpy = display;
    match Command::new("xsetroot")
        .args(["-solid", "#12151B"])
        .env("DISPLAY", display)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut c) => {
            let _ = c.wait();
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => tracing::debug!(
            display = %dpy,
            "xsetroot not found in PATH"
        ),
        Err(e) => {
            tracing::warn!(display = %dpy, error = %e, "failed to run xsetroot")
        }
    }
}

fn spawn_fb_reader(
    mut reader: TcpStream,
    req_writer: Arc<Mutex<TcpStream>>,
    fb_bg: Arc<Mutex<Vec<u8>>>,
    w: u32,
    h: u32,
    srv_w: u16,
    srv_h: u16,
) {
    thread::spawn(move || {
        {
            let Ok(mut w) = req_writer.lock() else {
                return;
            };
            if let Err(err) = w
                .write_all(&encode_fb_update_request(false, 0, 0, srv_w, srv_h))
                .and_then(|()| w.flush())
            {
                tracing::warn!(%err, "vnc: write failed");
                return;
            }
        }
        let mut msg = [0u8; 1];
        let mut scratch: Vec<u8> = Vec::new();
        let mut batch: Vec<u8> = Vec::new();
        let mut pending: Vec<(RawRect, usize, usize)> = Vec::new();
        while reader.read_exact(&mut msg).is_ok() {
            if msg[0] != 0 {
                if skip_server_message(&mut reader, msg[0]) {
                    continue;
                }
                break;
            }
            let mut hdr = [0u8; 3];
            if reader.read_exact(&mut hdr).is_err() {
                break;
            }
            let nrects = u16::from_be_bytes([hdr[1], hdr[2]]);
            batch.clear();
            pending.clear();
            for _ in 0..nrects {
                let mut rhdr = [0u8; 12];
                if reader.read_exact(&mut rhdr).is_err() {
                    return;
                }
                let rx = u16::from_be_bytes([rhdr[0], rhdr[1]]);
                let ry = u16::from_be_bytes([rhdr[2], rhdr[3]]);
                let rw = u16::from_be_bytes([rhdr[4], rhdr[5]]);
                let rh = u16::from_be_bytes([rhdr[6], rhdr[7]]);
                let enc = i32::from_be_bytes([rhdr[8], rhdr[9], rhdr[10], rhdr[11]]);
                if enc == ENCODING_RAW {
                    let need = (rw as usize).saturating_mul(rh as usize).saturating_mul(4);
                    if need == 0 {
                        tracing::debug!(rx, ry, rw, rh, "xvnc: dropping empty raw rect");
                        continue;
                    }
                    if scratch.len() < need {
                        scratch.resize(need, 0);
                    }
                    if reader.read_exact(&mut scratch[..need]).is_err() {
                        tracing::debug!(rx, ry, rw, rh, need, "xvnc: failed reading raw rect");
                        return;
                    }
                    let off = batch.len();
                    batch.extend_from_slice(&scratch[..need]);
                    pending.push((
                        RawRect {
                            x: rx,
                            y: ry,
                            w: rw,
                            h: rh,
                        },
                        off,
                        need,
                    ));
                } else if enc == ENCODING_CURSOR {
                    let skip = cursor_rect_byte_len(rw, rh);
                    if skip > 0 {
                        if scratch.len() < skip {
                            scratch.resize(skip, 0);
                        }
                        if reader.read_exact(&mut scratch[..skip]).is_err() {
                            return;
                        }
                    }
                } else {
                    tracing::debug!(rx, ry, rw, rh, enc, "xvnc: unsupported encoding");
                    return;
                }
            }
            if !pending.is_empty() {
                if let Ok(mut buf) = fb_bg.lock() {
                    for (rect, off, len) in pending.drain(..) {
                        apply_raw_rect(&mut buf, w, h, rect, &batch[off..off + len]);
                    }
                }
            }
            {
                let Ok(mut w) = req_writer.lock() else {
                    break;
                };
                if let Err(err) = w
                    .write_all(&encode_fb_update_request(true, 0, 0, srv_w, srv_h))
                    .and_then(|()| w.flush())
                {
                    tracing::warn!(%err, "vnc: write failed");
                    break;
                }
            }
        }
    });
}

fn on_path(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(bin).is_file())
}

/// Returns true when the `Xvnc` binary is available on `PATH`.
pub fn available() -> bool {
    on_path("Xvnc")
}

/// Returns true when the `openbox` window manager binary is available on `PATH`.
pub fn available_wm() -> bool {
    on_path("openbox")
}

/// Returns `(program, args)` to install missing `Xvnc` / `openbox` packages.
pub(crate) fn install_command(
    pm: &str,
    need_xvnc: bool,
    need_openbox: bool,
) -> Option<(&'static str, Vec<&'static str>)> {
    if !need_xvnc && !need_openbox {
        return None;
    }
    let (mut args, xvnc_pkg): (Vec<&str>, &str) = match pm {
        "apt-get" => (
            vec!["install", "-y", "--no-install-recommends"],
            "tigervnc-standalone-server",
        ),
        "dnf" => (vec!["install", "-y"], "tigervnc-server"),
        "pacman" => (vec!["-Sy", "--noconfirm", "--needed"], "tigervnc"),
        "apk" => (vec!["add", "--no-cache"], "tigervnc"),
        _ => return None,
    };
    if need_xvnc {
        args.push(xvnc_pkg);
    }
    if need_openbox {
        args.push("openbox");
    }
    let prog = match pm {
        "apt-get" => "apt-get",
        "dnf" => "dnf",
        "pacman" => "pacman",
        "apk" => "apk",
        _ => return None,
    };
    Some((prog, args))
}

fn install_allowed_value(val: Option<&str>) -> bool {
    val == Some("1")
}

fn install_allowed() -> bool {
    install_allowed_value(std::env::var("AIXODIA_SCREEN_INSTALL").ok().as_deref())
}

fn is_yes_response(input: &str) -> bool {
    matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn stderr_tail(stderr: &[u8], max_lines: usize) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn prompt_confirm_install(pm: &str) -> Result<bool, String> {
    print!("Install Xvnc and openbox via {pm}? [y/N]: ");
    io::stdout()
        .flush()
        .map_err(|e| format!("failed to flush install prompt: {e}"))?;
    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .map_err(|e| format!("failed to read install confirmation: {e}"))?;
    Ok(is_yes_response(&input))
}

fn run_pkg_cmd(
    use_sudo: bool,
    prog: &str,
    args: &[&str],
    noninteractive: bool,
) -> Result<(), String> {
    let mut cmd = if use_sudo {
        let mut c = Command::new("sudo");
        c.arg(prog);
        c
    } else {
        Command::new(prog)
    };
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if noninteractive {
        cmd.env("DEBIAN_FRONTEND", "noninteractive");
    }
    let cmd_label = if use_sudo {
        format!("sudo {prog} {}", args.join(" "))
    } else {
        format!("{prog} {}", args.join(" "))
    };
    let output = cmd.output().map_err(|e| {
        let msg = if e.kind() == io::ErrorKind::PermissionDenied {
            format!("failed to spawn `{cmd_label}`: permission denied ({e})")
        } else {
            format!("failed to spawn `{cmd_label}`: {e}")
        };
        tracing::warn!(cmd = %cmd_label, error = %e, "failed to spawn package install command");
        msg
    })?;
    if output.status.success() {
        return Ok(());
    }
    let tail = stderr_tail(&output.stderr, 5);
    let code = output
        .status
        .code()
        .map_or_else(|| "signal".to_string(), |c| c.to_string());
    let detail = if tail.is_empty() {
        "no stderr output".to_string()
    } else {
        tail
    };
    tracing::warn!(cmd = %cmd_label, exit_code = %code, stderr = %detail, "package manager command failed");
    Err(format!(
        "package manager command `{cmd_label}` failed (exit {code}): {detail}"
    ))
}

/// Checks whether `Xvnc` and `openbox` are available and optionally installs them
/// once per process when explicitly opted in (`AIXODIA_SCREEN_INSTALL=1`) or confirmed
/// interactively in a terminal.
pub fn missing_bins() -> Vec<&'static str> {
    missing_bins_from(available(), available_wm())
}

fn missing_bins_from(has_xvnc: bool, has_openbox: bool) -> Vec<&'static str> {
    let mut m = Vec::new();
    if !has_xvnc {
        m.push("Xvnc");
    }
    if !has_openbox {
        m.push("openbox");
    }
    m
}

pub fn install_missing() -> Result<bool, String> {
    let (nx, no) = (!available(), !available_wm());
    if !nx && !no {
        return Ok(true);
    }
    let Some(pm) = ["apt-get", "dnf", "pacman", "apk"]
        .into_iter()
        .find(|p| on_path(p))
    else {
        let msg = "cannot install Xvnc/openbox: no supported package manager found".to_string();
        tracing::warn!(nx, no, "{msg}");
        return Err(msg);
    };
    let use_sudo = if unsafe { libc::geteuid() } == 0 {
        false
    } else if on_path("sudo") {
        true
    } else {
        let msg = "cannot install Xvnc/openbox: permission denied (not root and sudo not found)"
            .to_string();
        tracing::warn!(nx, no, "{msg}");
        return Err(msg);
    };
    let Some((prog, args)) = install_command(pm, nx, no) else {
        return Ok(available());
    };
    tracing::info!(
        pm,
        nx,
        no,
        use_sudo,
        "installing missing screen backend packages"
    );
    let ni = pm == "apt-get";
    if ni {
        run_pkg_cmd(use_sudo, "apt-get", &["update"], true)?;
    }
    run_pkg_cmd(use_sudo, prog, &args, ni)?;
    tracing::info!(pm, "install of Xvnc/openbox succeeded");
    Ok(available())
}

pub fn ensure_installed() -> Result<bool, String> {
    if available() && available_wm() {
        return Ok(true);
    }
    if std::env::var("AIXODIA_SCREEN_BACKEND").is_ok_and(|v| v.eq_ignore_ascii_case("wayland")) {
        return Ok(false);
    }
    static ATTEMPTED: OnceLock<Result<bool, String>> = OnceLock::new();
    ATTEMPTED.get_or_init(|| {
        let (need_xvnc, need_openbox) = (!available(), !available_wm());
        if !need_xvnc && !need_openbox { return Ok(true); }
        let env_allowed = install_allowed();
        if !env_allowed && !io::stdin().is_terminal() {
            tracing::info!("Xvnc/openbox missing; set AIXODIA_SCREEN_INSTALL=1 or run interactively to install, using wayland backend");
            return Ok(false);
        }
        let Some(pm) = ["apt-get", "dnf", "pacman", "apk"].into_iter().find(|p| on_path(p)) else {
            let msg = "cannot install Xvnc/openbox: no supported package manager found".to_string();
            tracing::warn!(need_xvnc, need_openbox, "{msg}");
            return Err(msg);
        };
        if !env_allowed && !prompt_confirm_install(pm)? {
            tracing::info!(pm, "user declined Xvnc/openbox install; using wayland backend");
            return Ok(false);
        }
        let use_sudo = if unsafe { libc::geteuid() } == 0 { false } else if on_path("sudo") { true } else {
            let msg = "cannot install Xvnc/openbox: permission denied (not root and sudo not found)".to_string();
            tracing::warn!(need_xvnc, need_openbox, "{msg}");
            return Err(msg);
        };
        let Some((prog, args)) = install_command(pm, need_xvnc, need_openbox) else { return Ok(available()); };
        tracing::info!(pm, need_xvnc, need_openbox, use_sudo, "installing missing screen backend packages");
        let noninteractive = pm == "apt-get";
        if noninteractive { run_pkg_cmd(use_sudo, "apt-get", &["update"], true)?; }
        run_pkg_cmd(use_sudo, prog, &args, noninteractive)?;
        tracing::info!(pm, "install of Xvnc/openbox succeeded");
        Ok(available())
    }).clone()
}

impl Pane {
    pub fn open(width: u32, height: u32) -> Result<Self, ScreenError> {
        let display_num = find_free_display()
            .ok_or_else(|| ScreenError::Open("no free X display in :90..:199".into()))?;
        let port =
            pick_free_port().map_err(|e| ScreenError::Open(format!("pick RFB port: {e}")))?;
        let display = format!(":{display_num}");
        let geom = format!("{width}x{height}");
        let port_str = port.to_string();
        let mut xvnc = Command::new("Xvnc")
            .args([
                &display,
                "-geometry",
                &geom,
                "-depth",
                "24",
                "-rfbport",
                &port_str,
                "-localhost",
                "-SecurityTypes",
                "None",
                "-nolisten",
                "tcp",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| ScreenError::Open(format!("spawn Xvnc: {e}")))?;
        let addr = format!("127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match TcpStream::connect(&addr) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                Err(e) => {
                    let _ = xvnc.kill();
                    let _ = xvnc.wait();
                    return Err(ScreenError::Open(format!("connect Xvnc {addr}: {e}")));
                }
            }
        };
        let _ = stream.set_nodelay(true);
        let (srv_w, srv_h) = rfb_handshake(&mut stream).map_err(|e| {
            let _ = xvnc.kill();
            let _ = xvnc.wait();
            ScreenError::Open(format!("RFB handshake: {e}"))
        })?;
        let (w, h) = (srv_w as u32, srv_h as u32);
        let mut init_fb = vec![0u8; (w * h * 4) as usize];
        for px in init_fb.chunks_exact_mut(4) {
            px.copy_from_slice(&[0x1B, 0x15, 0x12, 0xFF]);
        }
        let fb = Arc::new(Mutex::new(init_fb));
        let reader = stream.try_clone().map_err(|e| {
            let _ = xvnc.kill();
            let _ = xvnc.wait();
            ScreenError::Open(format!("clone RFB stream: {e}"))
        })?;
        let writer = Arc::new(Mutex::new(stream.try_clone().map_err(|e| {
            let _ = xvnc.kill();
            let _ = xvnc.wait();
            ScreenError::Open(format!("clone RFB writer: {e}"))
        })?));
        spawn_fb_reader(
            reader,
            Arc::clone(&writer),
            Arc::clone(&fb),
            w,
            h,
            srv_w,
            srv_h,
        );
        set_root_background(&display);
        let dpy = &display;
        let openbox = match Command::new("openbox")
            .env("DISPLAY", &display)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                tracing::info!(
                    pid = child.id(),
                    display = %dpy,
                    "launched openbox"
                );
                Some(child)
            }
            Err(e) => {
                tracing::warn!(display = %dpy, error = %e, "failed to spawn openbox");
                None
            }
        };
        if openbox.is_some() {
            thread::sleep(Duration::from_millis(150));
        }
        Ok(Self {
            width: w,
            height: h,
            display,
            writer,
            framebuffer: fb,
            pointer: Mutex::new((0, 0, 0)),
            xvnc,
            openbox,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn display_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    pub fn display(&self) -> &str {
        &self.display
    }

    pub fn frame(&self) -> Result<Frame, ScreenError> {
        let pixels = self
            .framebuffer
            .lock()
            .map_err(|_| ScreenError::Gone)?
            .clone();
        Ok(Frame {
            width: self.width,
            height: self.height,
            pixels,
        })
    }

    fn send(&self, bytes: &[u8]) {
        if let Ok(mut w) = self.writer.lock() {
            if let Err(err) = w.write_all(bytes).and_then(|()| w.flush()) {
                tracing::warn!(%err, "vnc: write failed");
            }
        }
    }

    pub fn move_pointer(&self, x: i32, y: i32) {
        let cx = x.clamp(0, self.width.saturating_sub(1) as i32);
        let cy = y.clamp(0, self.height.saturating_sub(1) as i32);
        let mask = if let Ok(mut p) = self.pointer.lock() {
            p.0 = cx;
            p.1 = cy;
            p.2
        } else {
            0
        };
        self.send(&encode_pointer_event(cx as u16, cy as u16, mask));
    }

    pub fn pointer_position(&self) -> Option<(i32, i32)> {
        self.pointer.lock().ok().map(|p| (p.0, p.1))
    }

    pub fn button(&self, button: Button, pressed: bool) {
        let bit = button_mask(button);
        let (cx, cy, mask) = if let Ok(mut p) = self.pointer.lock() {
            if pressed {
                p.2 |= bit;
            } else {
                p.2 &= !bit;
            }
            (p.0, p.1, p.2)
        } else {
            return;
        };
        self.send(&encode_pointer_event(cx as u16, cy as u16, mask));
    }

    pub fn keysym(&self, keysym: u32, pressed: bool) {
        self.send(&encode_key_event(keysym, pressed));
    }

    pub fn key(&self, name: &str, mods: &[String]) {
        let mod_syms: Vec<u32> = mods.iter().filter_map(|m| key_name_to_keysym(m)).collect();
        for &m in &mod_syms {
            self.keysym(m, true);
        }
        if let Some(sym) = key_name_to_keysym(name) {
            self.keysym(sym, true);
            self.keysym(sym, false);
        }
        for &m in mod_syms.iter().rev() {
            self.keysym(m, false);
        }
    }

    pub fn type_text(&self, text: &str) {
        for ch in text.chars() {
            let sym = char_to_keysym(ch);
            self.keysym(sym, true);
            self.keysym(sym, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_pixel_format_bgrx() {
        let m = encode_pixel_format_bgrx();
        assert_eq!(m.len(), 20);
        assert_eq!(m[0], 0);
        assert_eq!(m[4], 32);
        assert_eq!(m[5], 24);
        assert_eq!(m[6], 0);
        assert_eq!(m[7], 1);
        assert_eq!(&m[14..17], &[16, 8, 0]);
    }

    #[test]
    fn test_encode_pointer_event() {
        let m = encode_pointer_event(320, 240, 1 | 4);
        assert_eq!(m.len(), 6);
        assert_eq!(m, [5, 5, 0x01, 0x40, 0x00, 0xf0]);
    }

    #[test]
    fn test_encode_key_event() {
        let m = encode_key_event(0x0100_0e01, true);
        assert_eq!(m.len(), 8);
        assert_eq!(m, [4, 1, 0, 0, 0x01, 0x00, 0x0e, 0x01]);
    }

    #[test]
    fn test_apply_raw_rect() {
        let mut fb = vec![0u8; 4 * 4 * 4];
        let rect = [1u8, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255];
        apply_raw_rect(
            &mut fb,
            4,
            4,
            RawRect {
                x: 1,
                y: 1,
                w: 2,
                h: 2,
            },
            &rect,
        );
        assert_eq!(&fb[(1 * 4 + 1) * 4..(1 * 4 + 3) * 4], &rect[0..8]);
        assert_eq!(&fb[(2 * 4 + 1) * 4..(2 * 4 + 3) * 4], &rect[8..16]);
        assert_eq!(&fb[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn test_install_command_apt_get() {
        assert_eq!(
            install_command("apt-get", true, true),
            Some((
                "apt-get",
                vec![
                    "install",
                    "-y",
                    "--no-install-recommends",
                    "tigervnc-standalone-server",
                    "openbox"
                ]
            ))
        );
        assert_eq!(
            install_command("apt-get", true, false),
            Some((
                "apt-get",
                vec![
                    "install",
                    "-y",
                    "--no-install-recommends",
                    "tigervnc-standalone-server"
                ]
            ))
        );
        assert_eq!(
            install_command("apt-get", false, true),
            Some((
                "apt-get",
                vec!["install", "-y", "--no-install-recommends", "openbox"]
            ))
        );
    }
    #[test]
    fn test_install_command_dnf() {
        assert_eq!(
            install_command("dnf", true, true),
            Some(("dnf", vec!["install", "-y", "tigervnc-server", "openbox"]))
        );
    }
    #[test]
    fn test_install_command_pacman() {
        assert_eq!(
            install_command("pacman", true, true),
            Some((
                "pacman",
                vec!["-Sy", "--noconfirm", "--needed", "tigervnc", "openbox"]
            ))
        );
    }
    #[test]
    fn test_install_command_apk() {
        assert_eq!(
            install_command("apk", true, true),
            Some(("apk", vec!["add", "--no-cache", "tigervnc", "openbox"]))
        );
    }
    #[test]
    fn test_install_command_unknown_and_empty() {
        assert_eq!(install_command("zypper", true, true), None);
        assert_eq!(install_command("brew", true, false), None);
        assert_eq!(install_command("apt-get", false, false), None);
    }

    #[test]
    fn test_encode_set_encodings_requests_raw_and_cursor() {
        let pkt = encode_set_encodings();
        assert_eq!(pkt.len(), 12);
        assert_eq!(pkt[0], MSG_SET_ENCODINGS);
        assert_eq!(pkt[1], 0);
        assert_eq!(u16::from_be_bytes([pkt[2], pkt[3]]), 2);
        assert_eq!(
            i32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]),
            ENCODING_RAW
        );
        assert_eq!(
            i32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]),
            ENCODING_CURSOR
        );
    }

    #[test]
    fn test_cursor_rect_byte_len() {
        assert_eq!(cursor_rect_byte_len(0, 0), 0);
        assert_eq!(cursor_rect_byte_len(1, 1), 5);
        assert_eq!(cursor_rect_byte_len(8, 8), 264);
        assert_eq!(cursor_rect_byte_len(9, 10), 380);
        assert_eq!(cursor_rect_byte_len(16, 16), 1056);
        assert_eq!(cursor_rect_byte_len(24, 24), 2376);
    }

    #[test]
    fn install_allowed_checks_env_flag() {
        assert!(install_allowed_value(Some("1")));
        assert!(!install_allowed_value(Some("0")));
        assert!(!install_allowed_value(Some("true")));
        assert!(!install_allowed_value(Some("")));
        assert!(!install_allowed_value(None));
    }

    #[test]
    fn is_yes_response_parses_y_and_yes_only() {
        assert!(is_yes_response("y"));
        assert!(is_yes_response("Y"));
        assert!(is_yes_response("yes\n"));
        assert!(is_yes_response(" YES "));
        assert!(!is_yes_response("n"));
        assert!(!is_yes_response("no"));
        assert!(!is_yes_response(""));
        assert!(!is_yes_response("maybe"));
    }

    #[test]
    fn missing_bins_reports_only_absent_binaries() {
        assert_eq!(missing_bins_from(true, true), Vec::<&str>::new());
        assert_eq!(missing_bins_from(false, true), vec!["Xvnc"]);
        assert_eq!(missing_bins_from(true, false), vec!["openbox"]);
        assert_eq!(missing_bins_from(false, false), vec!["Xvnc", "openbox"]);
    }

    #[test]
    fn stderr_tail_keeps_last_n_lines() {
        let data = b"line1\nline2\nline3\nline4\n";
        assert_eq!(stderr_tail(data, 2), "line3\nline4");
        assert_eq!(stderr_tail(b"   \n  ", 5), "");
    }
}
