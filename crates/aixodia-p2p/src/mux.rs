//! The frame multiplexer that runs over a DataChannel.
//!
//! This is the protocol the phone and engine already spoke over `/room`: text
//! frames carrying JSON envelopes with a `ch` field, and binary frames for
//! terminal streams. Transporting it over WebRTC means the application handlers
//! above do not change — only the bytes below them do.
//!
//! Unlike the WebSocket relay, this mux is transport-independent. A caller
//! feeds it bytes from a DataChannel and writes the returned frames back.

use base64::Engine as _;
use serde_json::{json, Map, Value};

/// Terminal binary frames are prefixed with this channel byte and a two-byte
/// stream id.
pub const CH_TERM: u8 = 0x02;

/// A frame the mux wants written to the DataChannel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outbound {
    Text(String),
    Binary(Vec<u8>),
}

/// Routes one incoming text frame and returns the frames to send back.
///
/// `handle_rpc` is supplied by the caller so this module stays free of the
/// engine's router: the engine passes a closure that runs the RPC in-process.
pub fn on_text<F>(payload: &[u8], handle_rpc: F) -> Vec<Outbound>
where
    F: FnOnce(Value) -> Option<Value>,
{
    let envelope: Value = match serde_json::from_slice(payload) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!("p2p mux: unreadable frame: {err}");
            return Vec::new();
        }
    };
    if envelope
        .get("ctl")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return Vec::new();
    }
    let ch = envelope.get("ch").and_then(Value::as_str).unwrap_or("");
    match ch {
        "rpc" => handle_rpc(envelope)
            .map(|reply| vec![Outbound::Text(reply.to_string())])
            .unwrap_or_default(),
        "ctl" | "term" => {
            // Control and terminal text frames are handled by the terminal
            // server, which owns its own stream table. The engine wires those
            // closures in; here they are a no-op so the mux can be tested alone.
            Vec::new()
        }
        other => {
            tracing::warn!("p2p mux: unknown channel {other:?}");
            Vec::new()
        }
    }
}

/// Decodes a terminal binary frame into `(stream id, payload)`. Returns `None`
/// for a frame that is not terminal traffic.
pub fn on_binary(payload: &[u8]) -> Option<(u16, &[u8])> {
    if payload.len() < 3 || payload[0] != CH_TERM {
        return None;
    }
    let sid = u16::from_be_bytes([payload[1], payload[2]]);
    Some((sid, &payload[3..]))
}

/// Builds a terminal binary frame from a stream id and payload.
pub fn terminal_frame(sid: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(3 + payload.len());
    frame.push(CH_TERM);
    frame.extend_from_slice(&sid.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Builds the legacy-shaped RPC reply, so the phone's existing parser works
/// unchanged on the new transport.
pub fn rpc_reply(
    rid: &str,
    status: u16,
    headers: Option<&[(String, String)]>,
    body: &[u8],
) -> Value {
    let mut out = json!({"ch": "rpc", "rid": rid, "s": status});
    if let Some(headers) = headers {
        if !headers.is_empty() {
            let mut flat = Map::new();
            for (key, value) in headers {
                flat.insert(key.clone(), Value::String(value.clone()));
            }
            out["h"] = Value::Object(flat);
        }
    }
    out["b"] = Value::String(base64::engine::general_purpose::STANDARD.encode(body));
    out
}

/// A role-note frame is a leftover from the chat app and is dropped. Kept so a
/// phone still running the old client does not desynchronize the mux.
pub fn is_role_note(payload: &[u8]) -> bool {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(payload) else {
        return false;
    };
    map.contains_key("role") && !map.contains_key("ch") && !map.contains_key("type")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_frames_round_trip_with_their_stream_id() {
        let frame = terminal_frame(0x1234, b"hello");
        assert_eq!(on_binary(&frame), Some((0x1234, b"hello".as_slice())));
    }

    #[test]
    fn a_non_terminal_frame_is_ignored() {
        assert_eq!(on_binary(b"not a terminal frame"), None);
    }

    #[test]
    fn rpc_frames_are_dispatched_to_the_handler() {
        let payload = br#"{"ch":"rpc","rid":"r1","m":"GET","p":"/healthz","b":""}"#;
        let replies = on_text(payload, |envelope| {
            let rid = envelope["rid"].as_str().unwrap_or_default();
            Some(rpc_reply(rid, 200, None, b"ok"))
        });
        assert_eq!(replies.len(), 1);
        let Outbound::Text(text) = &replies[0] else {
            panic!("expected a text frame");
        };
        let value: Value = serde_json::from_str(text).unwrap();
        assert_eq!(value["ch"], "rpc");
        assert_eq!(value["rid"], "r1");
        assert_eq!(value["s"], 200);
    }

    #[test]
    fn control_frames_do_not_reach_the_rpc_handler() {
        let payload = br#"{"ch":"ctl","act":"open","sid":1}"#;
        let replies = on_text(payload, |_| {
            panic!("control frames must not be dispatched as RPC");
        });
        assert!(replies.is_empty());
    }

    #[test]
    fn role_notes_are_recognized() {
        assert!(is_role_note(br#"{"role":"user"}"#));
        assert!(!is_role_note(br#"{"ch":"rpc","role":"user"}"#));
    }
}
