//! STUN public-endpoint discovery for the direct UDP socket.

use std::net::SocketAddr;
use std::time::Duration;

use rand::RngCore as _;
use tokio::net::UdpSocket;

/// LAN fallback when STUN is unreachable: the egress address toward
/// the internet on a throwaway socket. Never an unspecified address —
/// publishing 0.0.0.0 would send the phone nowhere.
pub(crate) fn egress_public_fallback(local_port: u16) -> Option<SocketAddr> {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("8.8.8.8:80").ok()?;
    let local = probe.local_addr().ok()?;
    if local.ip().is_unspecified() {
        return None;
    }
    Some(SocketAddr::new(local.ip(), local_port))
}

pub(crate) async fn discover_public(socket: &UdpSocket) -> Option<SocketAddr> {
    let mut txn = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut txn);
    let mut request = Vec::with_capacity(20);
    request.extend_from_slice(&0x0001u16.to_be_bytes());
    request.extend_from_slice(&0u16.to_be_bytes());
    request.extend_from_slice(&0x2112A442u32.to_be_bytes());
    request.extend_from_slice(&txn);
    socket
        .send_to(&request, ("stun.l.google.com", 19302))
        .await
        .ok()?;
    let mut buf = [0u8; 1024];
    // Only our own transaction's response counts: the first datagram from
    // any sender used to be accepted as the published endpoint.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let (n, _) = tokio::time::timeout(remaining, socket.recv_from(&mut buf))
            .await
            .ok()?
            .ok()?;
        let message = &buf[..n];
        let ours = message.len() >= 20
            && u16::from_be_bytes([message[0], message[1]]) == 0x0101
            && message[8..20] == txn;
        if ours {
            return parse_xor_mapped(message);
        }
    }
}

pub(crate) fn parse_xor_mapped(message: &[u8]) -> Option<SocketAddr> {
    let mut off = 20;
    while off + 4 <= message.len() {
        let typ = u16::from_be_bytes([message[off], message[off + 1]]);
        let len = u16::from_be_bytes([message[off + 2], message[off + 3]]) as usize;
        off += 4;
        if typ == 0x0020 && len >= 8 && off + 8 <= message.len() {
            let xport = u16::from_be_bytes([message[off + 2], message[off + 3]]) ^ 0x2112;
            let xip = u32::from_be_bytes([
                message[off + 4],
                message[off + 5],
                message[off + 6],
                message[off + 7],
            ]) ^ 0x2112A442;
            return Some(SocketAddr::from((std::net::Ipv4Addr::from(xip), xport)));
        }
        off += len + ((4 - len % 4) % 4);
    }
    None
}
