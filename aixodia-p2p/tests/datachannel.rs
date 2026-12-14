//! End-to-end proof that the P2P transport works: two peers in one process
//! negotiate SDP, exchange trickled ICE candidates, open a DataChannel and
//! round-trip both a text and a binary frame. No signaling Worker is involved —
//! the SDP/candidate strings are handed straight from one peer to the other,
//! which is exactly what the signaling mailbox does in production.

use std::sync::Arc;
use std::time::Duration;

use aixodia_p2p::peer::{answer, offer, send_binary, send_text, Message};
use tokio::sync::mpsc;
use webrtc::data_channel::{DataChannel, RTCDataChannelState};

type Dc = Arc<dyn DataChannel>;

/// Negotiate SDP, trickle ICE both ways, and return the `rpc` channel from each
/// side once it is open.
async fn connect_pair() -> (Dc, Dc) {
    // Host candidates only: two peers in one process connect over loopback, so
    // no STUN/TURN or internet access is needed for this test.
    let mut caller = offer(vec![]).await.expect("offer peer");
    let mut callee = answer(vec![]).await.expect("answer peer");

    // -- SDP exchange (the signaling mailbox) --
    let offer_sdp = caller.create_offer().await.expect("create offer");
    let answer_sdp = callee.accept_offer(&offer_sdp).await.expect("accept offer");
    caller
        .accept_answer(&answer_sdp)
        .await
        .expect("accept answer");

    // -- Trickle ICE + collect channels on both sides --
    // The offerer already has its four channel handles queued locally; the
    // answerer receives them via on_data_channel. We just need the `rpc` one.
    let (mut caller_cand, mut caller_chan) = caller.take_event_streams();
    let (mut callee_cand, mut callee_chan) = callee.take_event_streams();
    let mut caller_rpc: Option<Dc> = None;
    let mut callee_rpc: Option<Dc> = None;

    loop {
        tokio::select! {
            Some(c) = caller_cand.recv() => {
                callee.add_candidate(c).await.expect("caller candidate");
            }
            Some(c) = callee_cand.recv() => {
                caller.add_candidate(c).await.expect("callee candidate");
            }
            Some(ch) = caller_chan.recv() => {
                if ch.label().await.unwrap_or_default() == "rpc" && caller_rpc.is_none() {
                    caller_rpc = Some(ch);
                }
            }
            Some(ch) = callee_chan.recv() => {
                if ch.label().await.unwrap_or_default() == "rpc" && callee_rpc.is_none() {
                    callee_rpc = Some(ch);
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(15)) => {
                panic!("timed out establishing a WebRTC connection");
            }
        }
        if let (Some(a), Some(b)) = (&caller_rpc, &callee_rpc) {
            if a.ready_state().await.ok() == Some(RTCDataChannelState::Open)
                && b.ready_state().await.ok() == Some(RTCDataChannelState::Open)
            {
                break;
            }
        }
    }
    (caller_rpc.unwrap(), callee_rpc.unwrap())
}

#[tokio::test]
async fn two_peers_exchange_frames_over_a_datachannel() {
    let (caller, callee) = connect_pair().await;

    // Pump messages arriving on the callee into a channel we can assert on.
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let reader = tokio::spawn(aixodia_p2p::peer::pump_dc(callee, move |msg| {
        let _ = tx.send(msg);
    }));

    // Text frame.
    send_text(caller.as_ref(), "hello p2p")
        .await
        .expect("send text");
    let text = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("text did not time out")
        .expect("text received");
    assert!(text.is_text);
    assert_eq!(&text.data[..], b"hello p2p");

    // Binary frame (a terminal-style frame with a prefix and stream id).
    let frame = [0x02u8, 0x12, 0x34, b'h', b'i'];
    send_binary(caller.as_ref(), &frame)
        .await
        .expect("send binary");
    let binary = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("binary did not time out")
        .expect("binary received");
    assert!(!binary.is_text);
    assert_eq!(&binary.data[..], &frame);

    reader.abort();
}
