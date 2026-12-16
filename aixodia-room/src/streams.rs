use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{bail, ensure, Result};
use axum::body::Body;
use axum::extract::ws::Message;
use bytes::{Bytes, BytesMut};
use futures_util::stream;
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::adapters::{http, screen, terminal};
use crate::wire::{Channel, Control, Kind, Packet, MAX_PAYLOAD, STREAM_WINDOW};
use crate::{Config, WebSocketOut};

const MAX_STREAMS: usize = 32;
const MAX_SOCKET_INPUT: usize = aixodia_wsock::MAX_FRAME;

/// Streams are logical conversations. Switching the route does not recreate
/// a PTY, screen viewer, HTTP handler or in-flight file body.
pub(crate) struct Streams {
    pub(crate) channel: Channel,
    cfg: Arc<Config>,
    pub(crate) ws: WebSocketOut,
    output: mpsc::Sender<Packet>,
    last_id: u32,
    active: HashMap<u32, Active>,
}

struct Active {
    input: Option<mpsc::Sender<Packet>>,
    pub(crate) credit: Arc<Semaphore>,
    cancel: CancellationToken,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Streams {
    pub fn new(
        channel: Channel,
        cfg: Arc<Config>,
        ws: WebSocketOut,
    ) -> (Self, mpsc::Receiver<Packet>) {
        let (output, receive) = mpsc::channel(8);
        (
            Self {
                channel,
                cfg,
                ws,
                output,
                last_id: 0,
                active: HashMap::new(),
            },
            receive,
        )
    }

    pub fn credit(&self, stream: u32) -> Result<()> {
        if let Some(active) = self.active.get(&stream) {
            if active.credit.available_permits() >= STREAM_WINDOW {
                // Clamp instead of erroring: an overflow here used to abort
                // the whole session for every channel.
                tracing::debug!(stream, "room stream credit overflow clamped");
                return Ok(());
            }
            active.credit.add_permits(1);
        }
        Ok(())
    }

    pub fn accept_output(&mut self, packet: &Packet) -> bool {
        if matches!(packet.kind, Kind::End | Kind::Error) {
            return self.active.remove(&packet.stream).is_some();
        }
        self.active.contains_key(&packet.stream)
    }

    pub fn receive(&mut self, packet: Packet) -> Result<()> {
        let id = packet.stream;
        if packet.kind == Kind::Open {
            ensure!(
                id > self.last_id && self.active.len() < MAX_STREAMS,
                "invalid room stream id or too many streams"
            );
            self.last_id = id;
            self.open(id, packet.bytes);
            return Ok(());
        }
        if packet.kind == Kind::Cancel {
            self.active.remove(&id);
            return Ok(());
        }
        let receiver_gone = if let Some(active) = self.active.get_mut(&id) {
            let end = packet.kind == Kind::End;
            let mut gone = false;
            if let Some(input) = &active.input {
                match input.try_send(packet) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        bail!("room stream receive window exceeded")
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        // The consumer hung up: retire the stream instead of
                        // silently dropping packets the sender thinks landed.
                        tracing::debug!(stream = id, "room stream receiver closed");
                        gone = true;
                    }
                }
            }
            if end {
                active.input.take();
            }
            gone
        } else {
            false
        };
        if receiver_gone {
            self.active.remove(&id);
        }
        Ok(())
    }

    fn open(&mut self, id: u32, metadata: Bytes) {
        // One extra slot for EOF. Only body data uses stream credit.
        let (tx, rx) = mpsc::channel(STREAM_WINDOW + 1);
        let credit = Arc::new(Semaphore::new(STREAM_WINDOW));
        let cancel = CancellationToken::new();
        self.active.insert(
            id,
            Active {
                input: Some(tx),
                credit: credit.clone(),
                cancel: cancel.clone(),
            },
        );
        let cfg = self.cfg.clone();
        let channel = self.channel;
        let input = Input {
            channel,
            id,
            rx,
            ws: self.ws.clone(),
        };
        let out = Output {
            id,
            credit,
            tx: self.output.clone(),
        };
        tokio::spawn(async move {
            let work = async {
                let result = match channel {
                    Channel::Rpc | Channel::Files => {
                        http(cfg, channel, &metadata, input, &out).await
                    }
                    Channel::Term => terminal(cfg, &metadata, input, &out).await,
                    Channel::Screen => screen(cfg, &metadata, input, out.clone()).await,
                };
                let end = match result {
                    Ok(()) => out.send(Kind::End, Bytes::new()).await,
                    Err(err) => {
                        // The error text goes to the phone as the stream
                        // error; log it here too or the server log stays
                        // silent while the client shows the failure.
                        tracing::warn!(?channel, %err, "room stream failed");
                        out.send(Kind::Error, Bytes::from(err.to_string())).await
                    }
                };
                if let Err(err) = end {
                    tracing::debug!(%err, ?channel, "room stream closed");
                }
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = work => {}
            }
        });
    }
}

pub(crate) struct Input {
    pub(crate) channel: Channel,
    pub(crate) id: u32,
    pub(crate) rx: mpsc::Receiver<Packet>,
    pub(crate) ws: WebSocketOut,
}

impl Input {
    pub(crate) async fn next(&mut self) -> Result<Option<Packet>> {
        let packet = self
            .rx
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("room stream cancelled"))?;
        if packet.kind == Kind::End {
            return Ok(None);
        }
        ensure!(packet.kind.uses_credit(), "invalid room stream input");
        self.ws
            .control(Control::Credit {
                ch: self.channel,
                stream: self.id,
            })
            .await?;
        Ok(Some(packet))
    }

    pub(crate) fn body(self, length: Option<u64>) -> Body {
        Body::from_stream(stream::try_unfold(
            (self, length),
            |(mut input, mut left)| async move {
                match input.next().await? {
                    Some(packet) => {
                        ensure!(packet.kind == Kind::Data, "expected HTTP body");
                        if let Some(left) = &mut left {
                            let size = packet.bytes.len() as u64;
                            ensure!(size <= *left, "HTTP body exceeds content length");
                            *left -= size;
                        }
                        Ok::<_, anyhow::Error>(Some((packet.bytes, (input, left))))
                    }
                    None => {
                        ensure!(left.is_none_or(|left| left == 0), "incomplete HTTP body");
                        Ok(None)
                    }
                }
            },
        ))
    }

    pub(crate) async fn socket_message(&mut self) -> Result<Option<Message>> {
        let mut parts = BytesMut::new();
        while let Some(packet) = self.next().await? {
            ensure!(
                parts.len() + packet.bytes.len() <= MAX_SOCKET_INPUT,
                "socket message too large"
            );
            parts.extend_from_slice(&packet.bytes);
            match packet.kind {
                Kind::Text => return Ok(Some(Message::Text(String::from_utf8(parts.to_vec())?))),
                Kind::Binary => return Ok(Some(Message::Binary(parts.to_vec()))),
                Kind::Data => {}
                _ => bail!("invalid socket message"),
            }
        }
        Ok(None)
    }
}

#[derive(Clone)]
pub(crate) struct Output {
    pub(crate) id: u32,
    pub(crate) credit: Arc<Semaphore>,
    pub(crate) tx: mpsc::Sender<Packet>,
}

impl Output {
    pub(crate) async fn send(&self, kind: Kind, bytes: Bytes) -> Result<()> {
        ensure!(bytes.len() <= MAX_PAYLOAD, "room packet payload too large");
        let permit = if kind.uses_credit() {
            Some(self.credit.acquire().await?)
        } else {
            None
        };
        self.tx
            .send(Packet {
                kind,
                stream: self.id,
                bytes,
            })
            .await?;
        if let Some(permit) = permit {
            permit.forget();
        }
        Ok(())
    }

    pub(crate) async fn chunks(&self, mut bytes: Bytes, last: Kind) -> Result<()> {
        while bytes.len() > MAX_PAYLOAD {
            self.send(Kind::Data, bytes.split_to(MAX_PAYLOAD)).await?;
        }
        self.send(last, bytes).await
    }
}
