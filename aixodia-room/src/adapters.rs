//! Stream adapters: HTTP-over-room, terminal relay, and screen relay.
//! Each turns one opened stream's metadata + input into its protocol.

use std::io;
use std::sync::Arc;

use aixodia_wsock::{ServerConn, OP_BINARY, OP_TEXT, VERIFIED_HEADER};

use crate::streams::{Input, Output};
use anyhow::{ensure, Result};
use axum::body::Body;
use axum::extract::ws::Message;
use axum::http::{header, HeaderName, HeaderValue, Request, Uri};
use futures_util::{sink, stream, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tower::ServiceExt as _;

use crate::wire::{Channel, Kind};
use crate::Config;

#[derive(Deserialize)]
struct HttpOpen {
    method: String,
    path: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    body: bool,
}

pub(crate) async fn http(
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

pub(crate) async fn terminal(
    cfg: Arc<Config>,
    metadata: &[u8],
    mut input: Input,
    out: &Output,
) -> Result<()> {
    let opening: TermOpen = serde_json::from_slice(metadata)?;
    let (term, relay) = tokio::io::duplex(64 * 1024);
    let mut conn = tokio::spawn(async move {
        cfg.term
            .attach_stream(term, opening.id, opening.cols, opening.rows)
            .await
    });
    // Both ends of this relay are our own server-style writers, which write
    // frames unmasked by design; the reader on this end must accept them or
    // every terminal frame is refused as "client frame arrived unmasked"
    // (the error then travels back to the phone as the stream error text,
    // with nothing logged here). Masking is a network-client rule; this
    // duplex never leaves the process.
    let mut relay_conn = ServerConn::new(relay);
    relay_conn.set_require_mask(false);
    let (mut reader, writer) = relay_conn.split();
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

pub(crate) async fn screen(
    cfg: Arc<Config>,
    metadata: &[u8],
    input: Input,
    out: Output,
) -> Result<()> {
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
