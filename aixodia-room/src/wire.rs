use anyhow::{bail, ensure, Result};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

use aixodia_p2p::peer::RTCIceCandidateInit;

pub(crate) const WINDOW: usize = 32;
pub(crate) const STREAM_WINDOW: usize = 32;
pub(crate) const MAX_PAYLOAD: usize = 16 * 1024;
const HEADER: usize = 14;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub(crate) enum Channel {
    Rpc = 0,
    Term = 1,
    Screen = 2,
    Files = 3,
}

/// How many application channels a session carries.
pub(crate) const CHANNELS: usize = Channel::ALL.len();

impl Channel {
    pub const ALL: [Self; 4] = [Self::Rpc, Self::Term, Self::Screen, Self::Files];

    pub fn label(self) -> &'static str {
        match self {
            Self::Rpc => "rpc",
            Self::Term => "term",
            Self::Screen => "screen",
            Self::Files => "files",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Control {
    Hello {
        version: u8,
    },
    Ack {
        ch: Channel,
        seq: u64,
    },
    Credit {
        ch: Channel,
        stream: u32,
    },
    Offer {
        ch: Channel,
        attempt: u32,
        sdp: String,
    },
    Answer {
        ch: Channel,
        attempt: u32,
        sdp: String,
    },
    Ice {
        ch: Channel,
        attempt: u32,
        candidate: RTCIceCandidateInit,
    },
    Down {
        ch: Channel,
        attempt: u32,
    },
    /// Engine-to-phone only: our public direct-UDP endpoint, sent once
    /// per room session so the phone can dial it without any discovery.
    UdpEndpoint {
        addr: String,
    },
    /// Phone-to-engine only: the phone's own STUN-mapped direct-UDP
    /// endpoint, learned by the phone from its data socket. The engine
    /// primes this exact endpoint instead of guessing ports.
    UdpPeer {
        ch: Channel,
        addr: String,
    },
}

impl Control {
    pub fn client_channel(&self) -> Option<Channel> {
        match *self {
            Self::Ack { ch, .. }
            | Self::Credit { ch, .. }
            | Self::Offer { ch, .. }
            | Self::Ice { ch, .. }
            | Self::Down { ch, .. }
            | Self::UdpPeer { ch, .. } => Some(ch),
            Self::Hello { .. } | Self::Answer { .. } | Self::UdpEndpoint { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Kind {
    Open = 1,
    Data = 2,
    Text = 3,
    Binary = 4,
    End = 5,
    Error = 6,
    Cancel = 7,
}

impl Kind {
    pub fn uses_credit(self) -> bool {
        matches!(self, Self::Data | Self::Text | Self::Binary)
    }
}

/// A 14-byte header (channel, kind, sequence u64, stream u32, big endian)
/// followed by at most 16 KiB. `Data` is a body chunk for HTTP and a
/// continuation for terminal/screen; `Text` or `Binary` ends a socket message.
#[derive(Debug)]
pub(crate) struct Packet {
    pub kind: Kind,
    pub stream: u32,
    pub bytes: Bytes,
}

impl Packet {
    pub fn decode(mut bytes: Bytes) -> Result<(Channel, u64, Self)> {
        ensure!(
            (HEADER..=HEADER + MAX_PAYLOAD).contains(&bytes.len()),
            "invalid room packet size"
        );
        let channel = *Channel::ALL
            .get(bytes.get_u8() as usize)
            .ok_or_else(|| anyhow::anyhow!("unknown room channel"))?;
        let kind = match bytes.get_u8() {
            1 => Kind::Open,
            2 => Kind::Data,
            3 => Kind::Text,
            4 => Kind::Binary,
            5 => Kind::End,
            6 => Kind::Error,
            7 => Kind::Cancel,
            _ => bail!("unknown room packet kind"),
        };
        let seq = bytes.get_u64();
        let stream = bytes.get_u32();
        ensure!(seq > 0 && stream > 0, "zero sequence or stream id");
        Ok((
            channel,
            seq,
            Self {
                kind,
                stream,
                bytes,
            },
        ))
    }

    pub fn encode(self, channel: Channel, seq: u64) -> Bytes {
        debug_assert!(self.bytes.len() <= MAX_PAYLOAD);
        let mut out = BytesMut::with_capacity(HEADER + self.bytes.len());
        out.put_u8(channel as u8);
        out.put_u8(self.kind as u8);
        out.put_u64(seq);
        out.put_u32(self.stream);
        out.extend_from_slice(&self.bytes);
        out.freeze()
    }
}
