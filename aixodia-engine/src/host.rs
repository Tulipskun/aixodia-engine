//! The bits of this machine the engine has to know to be reachable on a LAN.
//!
//! Two things live here, all small and all about the host rather than the
//! engine: the owner file the launcher writes (who may sign in), and the
//! address a phone on the same network should open. None of them touch the
//! network to answer.

use std::path::PathBuf;

/// The file the launcher writes with the owner's GitHub login.
pub const OWNER_FILE: &str = "owner.json";

/// The port the engine always listens on. Every tool that talks to it — the
/// launcher's health probe, the phone app, the tunnel examples — already
/// assumes this one.
pub const PORT: u16 = 8787;

/// Where the owner file lives: `<state dir>/owner.json`.
pub fn owner_file() -> std::path::PathBuf {
    aixodia_state::path(OWNER_FILE)
}

/// The owner's GitHub login as the launcher recorded it, or none.
pub fn owner_login() -> Option<String> {
    let raw = std::fs::read_to_string(owner_file()).ok()?;
    let owner: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(
                "owner file {} is unreadable ({err}); treating as no owner",
                owner_file().display()
            );
            return None;
        }
    };
    let login = owner.get("login")?.as_str()?.trim().to_string();
    (!login.is_empty()).then_some(login)
}

/// Where the engine listens, from `AIXODIA_BIND` when it is set.
///
/// The default binds the loopback interface, which is what the old Cloudflare
/// deployment wanted: only cloudflared could reach it. A LAN deployment has to
/// be reachable from the phone on the same Wi-Fi, so `aixodia start` exports
/// `AIXODIA_BIND=0.0.0.0` unless the operator chose otherwise.
pub fn bind_address() -> String {
    let configured = std::env::var("AIXODIA_BIND")
        .unwrap_or_default()
        .trim()
        .to_string();
    if configured.is_empty() {
        "127.0.0.1".to_string()
    } else {
        configured
    }
}

/// The address a browser on this network should open, or none when no usable
/// non-loopback address can be found.
///
/// This deliberately reads the kernel's own routing table rather than asking a
/// service what the internet sees: an engine that runs without Cloudflare has
/// no reason to make an outbound request, and on a LAN the address the phone
/// needs is the one the local interface holds.
pub fn lan_address() -> Option<std::net::IpAddr> {
    // The route the kernel would use is the LAN address in almost every
    // layout, and asking costs no subprocess. The per-interface probe (one
    // `ip` spawn each) is only the fallback for what that misses.
    if let Some(ip) = default_route_address() {
        return Some(ip);
    }
    for name in ["eth0", "enp0s3", "wlan0", "wlp2s0", "ens3", "end0"] {
        if let Some(ip) = interface_address(name) {
            return Some(ip);
        }
    }
    None
}

/// The IPv4 address of one interface, if it has one.
fn interface_address(name: &str) -> Option<std::net::IpAddr> {
    let path = PathBuf::from("/sys/class/net").join(name);
    if !path.exists() {
        return None;
    }
    let raw = std::fs::read_to_string(path.join("address")).ok()?;
    if raw.trim() == "00:00:00:00:00:00" {
        return None;
    }
    // `ip -4 -o addr show <name>` is the only portable way to ask for the
    // address without adding a dependency, and the engine already shells out
    // nowhere else. If it is absent this simply answers nothing.
    let output = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", name])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let Some((_, inet)) = line.split_once(" inet ") else {
            continue;
        };
        let address = inet.split('/').next()?;
        if let Ok(ip) = address.parse::<std::net::Ipv4Addr>() {
            return Some(std::net::IpAddr::V4(ip));
        }
    }
    None
}

/// The source address the kernel would use for an outbound packet, learned
/// without sending one.
fn default_route_address() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // Connecting a UDP socket sends nothing; it only asks the kernel to pick
    // a route, which is exactly the address a phone on this network would use.
    socket.connect("192.0.2.1:9").ok()?;
    let address = socket.local_addr().ok()?.ip();
    (!address.is_loopback() && !address.is_unspecified()).then_some(address)
}

/// The base URL a browser on this network should use.
pub fn lan_base(port: u16) -> Option<String> {
    lan_address().map(|ip| format!("http://{ip}:{port}"))
}

/// The owner's GitHub login, for the sign-in page. Kept here rather than in
/// [`crate::auth`] so rendering the page does not need an `Auth`.
pub fn owner_hint() -> Option<String> {
    owner_login()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bind_defaults_to_loopback_and_follows_the_launcher() {
        let _env = crate::env_guard();
        std::env::remove_var("AIXODIA_BIND");
        assert_eq!(bind_address(), "127.0.0.1");
        std::env::set_var("AIXODIA_BIND", "0.0.0.0");
        assert_eq!(bind_address(), "0.0.0.0");
        std::env::remove_var("AIXODIA_BIND");
    }
}
