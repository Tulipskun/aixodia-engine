use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use anyhow::{bail, ensure, Result};
use axum::body::Body;
use axum::extract::ws::Message;
use axum::http::{header, HeaderName, HeaderValue, Request, Uri};
use bytes::{Bytes, BytesMut};
use futures_util::{sink, stream, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use aixodia_wsock::{ServerConn, OP_BINARY, OP_TEXT, VERIFIED_HEADER};

use crate::wire::{Channel, Control, Kind, Packet, MAX_PAYLOAD, STREAM_WINDOW};
use crate::{Config, WebSocketOut};

const MAX_STREAMS: usize = 32;
const MAX_SOCKET_INPUT: usize = aixodia_wsock::MAX_FRAME;

/// Streams are logical conversations. Switching the route does not recreate
/// a PTY, screen viewer, HTTP handler or in-flight file body.
pub(crate) struct Streams {
    channel: Channel,
    cfg: Arc<Config>,
    ws: WebSocketOut,
    output: mpsc::Sender<Packet>,
    last_id: u32,
    active: HashMap<u32, Active>,
}

struct Active {
    input: Option<mpsc::Sender<Packet>>,
    credit: Arc<Semaphore>,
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
                    Err(err) => out.send(Kind::Error, Bytes::from(err.to_string())).await,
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

struct Input {
    channel: Channel,
    id: u32,
    rx: mpsc::Receiver<Packet>,
    ws: WebSocketOut,
}

impl Input {
    async fn next(&mut self) -> Result<Option<Packet>> {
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

    fn body(self, length: Option<u64>) -> Body {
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

    async fn socket_message(&mut self) -> Result<Option<Message>> {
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
struct Output {
    id: u32,
    credit: Arc<Semaphore>,
    tx: mpsc::Sender<Packet>,
}

impl Output {
    async fn send(&self, kind: Kind, bytes: Bytes) -> Result<()> {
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

    async fn chunks(&self, mut bytes: Bytes, last: Kind) -> Result<()> {
        while bytes.len() > MAX_PAYLOAD {
            self.send(Kind::Data, bytes.split_to(MAX_PAYLOAD)).await?;
        }
        self.send(last, bytes).await
    }
}

#[derive(Deserialize)]
struct HttpOpen {
    method: String,
    path: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    body: bool,
}

async fn http(
    cfg: Arc<Config>,
    channel: Channel,
    metadata: &[u8],
    input: Input,
    out: &Output,
) -> Result<()> {
    let opening: HttpOpen = serde_json::from_slice(metadata)?;
    let uri: Uri = opening.path.parse()?;
    let path = uri.path();
    let files = path == "/api/files" || path.starts_with("/api/files/");
    ensure!(
        uri.scheme().is_none() && uri.authority().is_none() && !path.starts_with("//"),
        "room requires an engine path"
    );
    ensure!(
        files == (channel == Channel::Files),
        "request on the wrong room channel"
    );
    ensure!(
        path.starts_with("/api/") || matches!(path, "/healthz" | "/restart"),
        "path is unavailable in the room"
    );

    let mut request = Request::builder().method(opening.method.as_str()).uri(uri);
    let mut length = None;
    for (name, value) in opening.headers {
        let name = HeaderName::try_from(name)?;
        if name == header::CONTENT_LENGTH {
            ensure!(length.is_none(), "duplicate content length");
            length = Some(value.parse()?);
        }
        if matches!(
            name,
            header::ACCEPT
                | header::CONTENT_TYPE
                | header::CONTENT_LENGTH
                | header::RANGE
                | header::IF_MATCH
                | header::IF_NONE_MATCH
                | header::IF_MODIFIED_SINCE
        ) {
            request = request.header(name, HeaderValue::from_str(&value)?);
        }
    }
    // Only this authenticated connection can vouch for a request. The
    // client cannot inject the verification header or replace its identity.
    let request = request.header(VERIFIED_HEADER, "1").body(if opening.body {
        input.body(length)
    } else {
        Body::empty()
    })?;
    let response = cfg
        .api
        .clone()
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {});
    let (parts, body) = response.into_parts();
    // Non-UTF8 header values are dropped with a log line, not silently: the
    // phone otherwise sees headers vanish with no trace anywhere.
    let mut headers: Vec<_> = Vec::new();
    for (name, value) in parts.headers.iter() {
        match value.to_str() {
            Ok(value) => headers.push((name.as_str(), value)),
            Err(_) => {
                tracing::warn!(header = %name, "room http: dropping a non-UTF8 response header")
            }
        }
    }
    out.send(
        Kind::Open,
        serde_json::to_vec(&json!({"status": parts.status.as_u16(), "headers": headers}))?.into(),
    )
    .await?;
    let mut bytes = body.into_data_stream();
    while let Some(chunk) = bytes.next().await {
        out.chunks(chunk?, Kind::Data).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct TermOpen {
    id: String,
    cols: i64,
    rows: i64,
}

async fn terminal(cfg: Arc<Config>, metadata: &[u8], mut input: Input, out: &Output) -> Result<()> {
    let opening: TermOpen = serde_json::from_slice(metadata)?;
    let (term, relay) = tokio::io::duplex(64 * 1024);
    let mut conn = tokio::spawn(async move {
        cfg.term
            .attach_stream(term, opening.id, opening.cols, opening.rows)
            .await
    });
    let (mut reader, writer) = ServerConn::new(relay).split();
    let to_shell = async {
        while let Some(message) = input.socket_message().await? {
            match message {
                Message::Text(text) => writer.write_message(OP_TEXT, text.as_bytes()).await?,
                Message::Binary(bytes) => writer.write_message(OP_BINARY, &bytes).await?,
                _ => {}
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let from_shell = async {
        loop {
            let (op, bytes) = match reader.read_message().await {
                Ok(message) => message,
                Err(aixodia_wsock::Error::Closed) => return Ok(()),
                Err(aixodia_wsock::Error::Io(err))
                    if err.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(())
                }
                Err(err) => return Err(err.into()),
            };
            match op {
                OP_TEXT => out.chunks(bytes.into(), Kind::Text).await?,
                OP_BINARY => out.chunks(bytes.into(), Kind::Binary).await?,
                _ => {}
            }
        }
    };
    // Drop both relay halves on cancellation. EOF lets attach detach its PTY
    // subscriber; the underlying shell lives on for the next viewer.
    tokio::select! {
        result = to_shell => result,
        result = from_shell => result,
        result = &mut conn => {
            result??;
            Ok(())
        }
    }
}

#[derive(Deserialize)]
struct ScreenOpen {
    query: String,
}

async fn screen(cfg: Arc<Config>, metadata: &[u8], input: Input, out: Output) -> Result<()> {
    let opening: ScreenOpen = serde_json::from_slice(metadata)?;
    let source = stream::try_unfold(input, |mut input| async move {
        Ok::<_, anyhow::Error>(
            input
                .socket_message()
                .await?
                .map(|message| (message, input)),
        )
    });
    let sink = sink::unfold(out, |out, message| async move {
        match message {
            Message::Text(text) => out.chunks(text.into(), Kind::Text).await?,
            Message::Binary(bytes) => out.chunks(bytes.into(), Kind::Binary).await?,
            _ => {}
        }
        Ok::<_, anyhow::Error>(out)
    });
    aixodia_screen::server::attach(
        cfg.screen.clone(),
        &opening.query,
        Box::pin(sink),
        Box::pin(source),
    )
    .await;
    Ok(())
}
