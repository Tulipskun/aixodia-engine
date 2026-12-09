//! The engine side of the P2P transport.
//!
//! This is the phone's path in, replacing the Cloudflare tunnel. It does three
//! things, in order:
//!
//! 1. Poll the signaling Worker's mailbox for a phone's SDP offer.
//! 2. Run the pairing gate — the phone signs a nonce with its paired Ed25519
//!    key before any DataChannel is allowed. An unpaired device is refused here.
//! 3. Exchange SDP (non-trickle: candidates are embedded in the SDP), then
//!    bridge each opened DataChannel into the existing `aixodia_relay::Session`,
//!    which serves the same RPC/terminal/files API the WebSocket `/room` did.
//!    Nothing above the transport changes.
//!
//! There is deliberately no fallback to the tunnel: if P2P cannot connect
//! (symmetric NAT with no TURN configured), the attempt fails. The operator
//! configures TURN; the engine never silently reverts.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use aixodia_p2p::peer::{self, DataChannelHandle, Message};
use aixodia_p2p::signaling::{Client as SignalingClient, Signal, SignalKind};
use aixodia_p2p::{admit, Allowlist, Config, IceServer, Identity};

/// Everything the service needs from the rest of the engine.
pub struct P2pContext {
    pub config: Config,
    pub relay_cfg: Arc<aixodia_relay::Config>,
    pub identity: Arc<Identity>,
    pub allowlist: Arc<Allowlist>,
}

/// Run the accept loop until cancelled. Each accepted peer is handled in its
/// own task, so a slow handshake cannot block the next phone.
pub async fn run(ctx: P2pContext, cancel: CancellationToken) -> anyhow::Result<()> {
    let signal = SignalingClient::new(&ctx.config.signal_url, &ctx.config.signal_token)?;
    let inbox = ctx.identity.public_base64();
    info!("p2p signaling ready; inbox {}", short(&inbox));

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        let messages = match signal.poll(&inbox).await {
            Ok(messages) => messages,
            Err(err) => {
                warn!("p2p signaling poll: {err}");
                continue;
            }
        };
        for message in messages {
            if message.kind != SignalKind::Offer {
                continue;
            }
            let ctx = PeerContext {
                signal: signal.clone(),
                relay_cfg: ctx.relay_cfg.clone(),
                identity: ctx.identity.clone(),
                allowlist: ctx.allowlist.clone(),
                ice: ctx.config.ice_servers.clone(),
                phone_inbox: message.from.clone(),
                engine_inbox: inbox.clone(),
                offer_sdp: message.payload.clone(),
                cancel: cancel.child_token(),
            };
            let phone_inbox = ctx.phone_inbox.clone();
            tokio::spawn(async move {
                if let Err(err) = handle_peer(ctx).await {
                    warn!("p2p connection from {} refused: {err}", short(&phone_inbox));
                }
            });
        }
    }
}

/// Everything one incoming phone offer needs, gathered so the handler can be
/// one argument and one future.
struct PeerContext {
    signal: SignalingClient,
    relay_cfg: Arc<aixodia_relay::Config>,
    identity: Arc<Identity>,
    allowlist: Arc<Allowlist>,
    ice: Vec<IceServer>,
    phone_inbox: String,
    engine_inbox: String,
    offer_sdp: String,
    cancel: CancellationToken,
}

async fn handle_peer(ctx: PeerContext) -> anyhow::Result<()> {
    let PeerContext {
        signal,
        relay_cfg,
        identity,
        allowlist,
        ice,
        phone_inbox,
        engine_inbox,
        offer_sdp,
        cancel,
    } = ctx;
    let phone_inbox = phone_inbox.as_str();
    let engine_inbox = engine_inbox.as_str();
    let offer_sdp = offer_sdp.as_str();
    // 1. Prove possession before negotiating. No paired key, no WebRTC at all.
    let admission = admit(
        &signal,
        &identity,
        &allowlist,
        phone_inbox,
        engine_inbox,
        Duration::from_millis(300),
        100,
    )
    .await
    .map_err(|err| anyhow::anyhow!("pairing gate: {err}"))?;
    info!(
        "paired {} via SAS {}, key {}",
        short(phone_inbox),
        admission.sas,
        short(&admission.public_key)
    );

    // 2. Negotiate. The engine answers the phone's offer. Non-trickle ICE means
    //    the answer SDP carries the engine's candidates in one message.
    let mut peer = peer::answer(ice).await?;
    let _answer_sdp = peer.accept_offer(offer_sdp).await?;
    peer.wait_gather_complete().await;
    let answer_sdp = peer.local_sdp().await?;
    signal
        .send(&Signal {
            to: phone_inbox.to_string(),
            from: engine_inbox.to_string(),
            kind: SignalKind::Answer,
            payload: answer_sdp,
        })
        .await?;

    // 3. Collect the four channels and bridge each into the relay session.
    let (_cand_rx, mut chan_rx) = peer.take_event_streams();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                peer.close().await;
                return Ok(());
            }
            Some(dc) = chan_rx.recv() => {
                let label = dc.label().await.unwrap_or_default();
                if is_channel(&label) {
                    spawn_bridge(dc, relay_cfg.clone());
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                peer.close().await;
                anyhow::bail!("timed out waiting for data channels");
            }
        }
    }
}

fn is_channel(label: &str) -> bool {
    aixodia_p2p::peer::CHANNELS.iter().any(|c| c.label == label)
}

fn spawn_bridge(dc: Arc<dyn DataChannelHandle>, relay_cfg: Arc<aixodia_relay::Config>) {
    tokio::spawn(async move {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
        let session = aixodia_relay::Session::new((*relay_cfg).clone(), out_tx);
        // Writer: relay output frames go back to the phone on this channel.
        let writer_dc = dc.clone();
        let writer = tokio::spawn(async move {
            while let Some((_op, payload)) = out_rx.recv().await {
                if peer::send_text(writer_dc.as_ref(), &String::from_utf8_lossy(&payload))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        // Reader: phone frames feed the relay session.
        peer::pump_dc(dc, move |msg: Message| {
            if msg.is_text {
                let s = session.clone();
                tokio::spawn(async move { s.text(&msg.data).await });
            } else {
                let s = session.clone();
                let data = msg.data.to_vec();
                tokio::spawn(async move { s.binary(&data).await });
            }
        })
        .await;
        writer.abort();
    });
}

fn short(value: &str) -> &str {
    if value.len() > 12 {
        &value[..12]
    } else {
        value
    }
}
