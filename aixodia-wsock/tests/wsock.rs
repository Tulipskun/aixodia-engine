//! Port of the Go `io/wsock` tests.
//!
//! The Go tests drive the handshake and the frame bytes end to end over a real
//! `httptest` server; these do the same over a real axum server on
//! `127.0.0.1:0`, so what is asserted is the wire, not the wrapper.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use aixodia_wsock::{
    accept, accept_value, bearer_ok, read_frame, ticket_of, write_frame, Error, ServerConn,
    UpgradedStream, OP_BINARY, OP_CLOSE, OP_PING, OP_PONG, OP_TEXT,
};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, Request, StatusCode};
use axum::response::IntoResponse;
use axum::Router;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Serves one WebSocket endpoint on an ephemeral port and returns its
/// `ws://127.0.0.1:<port>` URL. `handler` owns the connection, exactly as the
/// Go handlers do.
async fn spawn_server<F>(handler: F) -> String
where
    F: Fn(ServerConn<UpgradedStream>) -> BoxFuture + Send + Sync + Clone + 'static,
{
    let app = Router::new().fallback(move |request: Request<Body>| {
        let handler = handler.clone();
        // `accept` wants an `FnOnce` that owns its state, so the clone has to be
        // moved into a closure; `&handler` would not outlive this block.
        #[allow(clippy::redundant_closure)]
        async move {
            accept(request, move |conn| handler(conn))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("ws://{addr}")
}

/// Serves a plain HTTP endpoint that answers everything with one status, which
/// is what the Go test's rejected-handshake server is.
async fn spawn_status_server(status: StatusCode) -> String {
    let app =
        Router::new().fallback(move || async move { (status, "token rejected").into_response() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

/// A minimal masked client for driving the server half end to end. (The
/// shipped client implementation was deleted as unused; what the tests need
/// from a peer is a handshake and masked frames, written here directly.)
struct RawClient {
    stream: TcpStream,
}

impl RawClient {
    async fn dial(url: &str, headers: &[(&str, &str)]) -> Result<RawClient, String> {
        let addr = url
            .trim_start_matches("ws://")
            .trim_start_matches("http://");
        let mut stream = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
        let mut request = format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
        );
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") && response.len() < 16384 {
            match stream.read(&mut byte).await {
                Ok(0) => break,
                Ok(_) => response.push(byte[0]),
                Err(e) => return Err(e.to_string()),
            }
        }
        let status = String::from_utf8_lossy(&response)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        if !status.contains("101") {
            return Err(status);
        }
        Ok(Self { stream })
    }

    async fn write_message(&mut self, op: u8, payload: &[u8]) -> Result<(), Error> {
        // Masked, as an RFC 6455 client must send.
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = vec![0x80 | op];
        match payload.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n if n < 65536 => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.stream.write_all(&frame).await?;
        Ok(())
    }

    async fn read_message(&mut self) -> Result<(u8, Vec<u8>), Error> {
        loop {
            let (op, payload) = read_frame(&mut self.stream).await?;
            match op {
                OP_PING => {
                    self.write_message(OP_PONG, &payload).await?;
                }
                OP_PONG => {}
                OP_CLOSE => return Err(Error::Closed),
                other => return Ok((other, payload)),
            }
        }
    }
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            value.parse().expect("header value"),
        );
    }
    map
}

// ---------------------------------------------------------------------------
// wsock_test.go
// ---------------------------------------------------------------------------

#[test]
fn verified_header_needs_the_guards_value() {
    let stamped = headers(&[("x-aixodia-verified", "1")]);
    assert!(bearer_ok(&stamped, ""), "the guard's own stamp vouches");
    let forged = headers(&[("x-aixodia-verified", "yes")]);
    assert!(
        !bearer_ok(&forged, ""),
        "any other value is a client talking"
    );
    let forged_on_token_engine = headers(&[
        ("x-aixodia-verified", "1"),
        ("Authorization", "Bearer nope"),
    ]);
    assert!(bearer_ok(&forged_on_token_engine, "good"));
}

#[test]
fn ticket_of_survives_multibyte_query_text() {
    // %E2%82%AC is the euro sign; decoding it must not panic on a
    // non-char-boundary slice (it did, aborting the process).
    let euro = Request::builder()
        .uri("/terminal?ticket=%E2%82%AC")
        .body(Body::empty())
        .expect("request");
    assert_eq!(ticket_of(&euro), "\u{20ac}");
}

#[test]
fn bearer_ok_matches_the_go_table() {
    let cases: [(&str, &str, &str, bool); 6] = [
        ("matching token", "Bearer good", "good", true),
        ("wrong token", "Bearer bad", "good", false),
        ("no header", "", "good", false),
        ("engine has no token", "Bearer good", "", false),
        (
            "extra text after the token",
            "Bearer good extra",
            "good",
            false,
        ),
        // The scheme is optional here because /ws never required it: the header
        // is compared after trimming `Bearer `, so a bare token matched before
        // this package existed and must keep matching.
        ("bare token, no scheme", "good", "good", true),
    ];
    for (name, header, token, want) in cases {
        let map = if header.is_empty() {
            HeaderMap::new()
        } else {
            headers(&[("Authorization", header)])
        };
        assert_eq!(bearer_ok(&map, token), want, "case {name}");
    }
}

#[test]
fn is_upgrade_needs_the_whole_handshake() {
    assert!(!aixodia_wsock::is_upgrade(&HeaderMap::new()));
    assert!(!aixodia_wsock::is_upgrade(&headers(&[(
        "Upgrade",
        "websocket"
    )])));
    let full = headers(&[
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Version", "13"),
        ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
    ]);
    assert!(aixodia_wsock::is_upgrade(&full));
    // A version other than 13 is not this protocol.
    let mut wrong = full.clone();
    wrong.insert("sec-websocket-version", "8".parse().expect("value"));
    assert!(!aixodia_wsock::is_upgrade(&wrong));
}

#[tokio::test]
async fn accept_rejects_a_plain_request() {
    // Nothing has been written to the response when the request is not an
    // upgrade, so the caller can still answer with a plain error.
    let request = Request::builder()
        .uri("/terminal")
        .body(Body::empty())
        .expect("request");
    let response = accept(request, |_| async {});
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn accept_writes_the_handshake() {
    let url = spawn_server(|mut conn| {
        Box::pin(async move {
            let _ = conn.close().await;
        })
    })
    .await;
    let addr = url.trim_start_matches("ws://").to_string();

    let mut stream = TcpStream::connect(&addr).await.expect("dial");
    // The RFC 6455 example key, whose accept value is fixed by the spec.
    let request = "GET /terminal HTTP/1.1\r\n\
        Host: engine\r\n\
        Upgrade: websocket\r\n\
        Connection: Upgrade\r\n\
        Sec-WebSocket-Version: 13\r\n\
        Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write handshake");

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte).await.expect("read response");
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&head).to_string();
    assert!(
        head.starts_with("HTTP/1.1 101 "),
        "status line = {:?}",
        head.lines().next().unwrap_or_default()
    );
    // Header names come back lower-cased from hyper, so compare case-insensitively.
    assert!(
        head.to_lowercase()
            .contains("sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo="),
        "handshake response lacks the RFC example accept value:\n{head}"
    );
}

#[test]
fn the_accept_value_is_the_rfc_example() {
    assert_eq!(
        accept_value("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
}

#[tokio::test]
async fn read_write_frame_round_trip() {
    for len in [5usize, 200, 70000] {
        let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let mut buffer: Vec<u8> = Vec::new();
        write_frame(&mut buffer, OP_BINARY, &payload)
            .await
            .unwrap_or_else(|err| panic!("write len={len}: {err}"));
        let (op, got) = read_frame(&mut &buffer[..])
            .await
            .unwrap_or_else(|err| panic!("read len={len}: {err}"));
        assert_eq!(op, OP_BINARY, "len={len}");
        assert_eq!(got, payload, "payload round trip differs at len={len}");
    }
}

#[tokio::test]
async fn read_frame_unmasks_client_frames() {
    let payload = b"hello masked";
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut buffer: Vec<u8> = Vec::new();
    buffer.push(0x80 | OP_BINARY);
    buffer.push(0x80 | payload.len() as u8);
    buffer.extend_from_slice(&mask);
    for (index, byte) in payload.iter().enumerate() {
        buffer.push(byte ^ mask[index % 4]);
    }
    let (op, got) = read_frame(&mut &buffer[..]).await.expect("read frame");
    assert_eq!(op, OP_BINARY);
    assert_eq!(got, payload.to_vec());
}

// ---------------------------------------------------------------------------
// client_test.go
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_network_connection_requires_masked_frames_but_a_relay_does_not() {
    // Default: an unmasked client frame is rejected (RFC 6455 §5.1).
    let (mut client_end, server_end) = tokio::io::duplex(4096);
    let mut strict = ServerConn::new(server_end);
    write_frame(&mut client_end, OP_TEXT, b"hello")
        .await
        .expect("write unmasked");
    let err = strict
        .read_message()
        .await
        .expect_err("unmasked must be refused");
    assert!(err.to_string().contains("unmasked"), "err = {err}");

    // Relay: the peer is our own server-style writer, so unmasked is the
    // only thing it ever sends — accepted when the caller opts out.
    let (mut relay_end, server_end) = tokio::io::duplex(4096);
    let mut relaxed = ServerConn::new(server_end);
    relaxed.set_require_mask(false);
    write_frame(&mut relay_end, OP_TEXT, b"hello")
        .await
        .expect("write unmasked");
    let (op, payload) = relaxed.read_message().await.expect("relay frame reads");
    assert_eq!(op, OP_TEXT);
    assert_eq!(payload, b"hello");
}

#[tokio::test]
async fn client_echoes_with_masked_frames_and_auth_header() {
    let url = spawn_server(|mut conn| {
        Box::pin(async move {
            loop {
                match conn.read_message().await {
                    Err(Error::Closed) => return,
                    Err(_) => return,
                    Ok((op, payload)) => {
                        if conn.write_message(op, &payload).await.is_err() {
                            return;
                        }
                    }
                }
            }
        })
    })
    .await;

    let mut client = RawClient::dial(&url, &[("Authorization", "Bearer secret")])
        .await
        .expect("dial");
    client
        .write_message(OP_TEXT, br#"{"ch":"chat"}"#)
        .await
        .expect("write");
    let (op, payload) = client.read_message().await.expect("read");
    assert_eq!(op, OP_TEXT);
    assert_eq!(payload, br#"{"ch":"chat"}"#);

    let blob: Vec<u8> = (0..4096u32).map(|i| i as u8).collect();
    client
        .write_message(OP_BINARY, &blob)
        .await
        .expect("write binary");
    let (op, payload) = client.read_message().await.expect("read binary");
    assert_eq!(op, OP_BINARY);
    assert_eq!(payload, blob);
}

#[tokio::test]
async fn client_answers_a_server_ping() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let url = spawn_server(move |mut conn| {
        let tx = tx.clone();
        Box::pin(async move {
            if conn.write_message(OP_PING, b"hi").await.is_err() {
                return;
            }
            loop {
                match read_frame(conn.stream_mut()).await {
                    Ok((OP_PONG, payload)) => {
                        let _ = tx.send(payload);
                        return;
                    }
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
        })
    })
    .await;

    let mut client = RawClient::dial(&url, &[]).await.expect("dial");
    let reader = tokio::spawn(async move {
        let _ = client.read_message().await;
    });
    let payload = tokio::time::timeout(Duration::from_secs(4), rx.recv())
        .await
        .expect("client did not answer the ping")
        .expect("pong");
    assert_eq!(payload, b"hi");
    reader.await.expect("read task");
}

#[tokio::test]
async fn client_close_is_eof() {
    let url = spawn_server(|mut conn| {
        Box::pin(async move {
            let _ = conn.write_message(OP_CLOSE, &[]).await;
            let _ = conn.close().await;
        })
    })
    .await;

    let mut client = RawClient::dial(&url, &[]).await.expect("dial");
    let err = client.read_message().await.expect_err("close is an end");
    assert!(err.is_eof(), "close = {err}, want an end-of-stream");
}

#[tokio::test]
async fn client_rejects_an_unauthorized_handshake() {
    let url = spawn_status_server(StatusCode::UNAUTHORIZED).await;
    let ws_url = format!("ws{}", url.trim_start_matches("http"));
    let err = match RawClient::dial(&ws_url, &[]).await {
        Ok(_) => panic!("a 401 must not dial"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("401"),
        "dial error = {err}, want a 401"
    );
}
