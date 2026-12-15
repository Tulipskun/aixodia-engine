//! The WebSocket surface: subscribe/greet/pump and the HTTP handlers.

use super::*;

pub(crate) fn wire_size(id: String, cols: i64, rows: i64) -> (String, u16, u16) {
    let id = if id.trim().is_empty() {
        new_id()
    } else {
        id.trim().to_string()
    };
    let c = if cols >= MIN_WIRE_COLS {
        clamp(cols)
    } else {
        0
    };
    let r = if rows >= MIN_WIRE_ROWS {
        clamp(rows)
    } else {
        0
    };
    (id, c, r)
}

/// Refuse a session that could not be acquired, saying why on the wire so the
/// phone's terminal pane can show it instead of an empty screen.
pub(crate) async fn refuse<S>(stream: S, err: std::io::Error) -> Result<(), aixodia_wsock::Error>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut conn = aixodia_wsock::ServerConn::new(stream);
    let _ = conn
        .write_message(
            OP_TEXT,
            json!({"type": "error", "error": err.to_string()})
                .to_string()
                .as_bytes(),
        )
        .await;
    Ok(())
}

/// Register this connection as a subscriber and compute what it must be shown.
pub(crate) fn subscribe(
    session: &Arc<Session>,
    eff_rows: u16,
) -> (broadcast::Receiver<Frame>, u64, Vec<u8>) {
    let (tx, rx) = broadcast::channel::<Frame>(256);
    let sub_id = session.next_sub.fetch_add(1, Ordering::SeqCst) as u64;
    let (ring, modes, alt_screen) = {
        let mut subs = session.subs.lock().unwrap_or_else(|e| e.into_inner());
        subs.push((sub_id, tx));
        let ring = session
            .ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let tracker = session.modes.lock().unwrap_or_else(|e| e.into_inner());
        (ring, tracker.replay(), tracker.alt_screen())
    };
    // The ring here is what this engine has watched since it started, which
    // under a holder includes the replay the holder handed over: the output
    // produced while no engine was connected. Replaying it back is right —
    // a reattaching phone has seen none of it. What must not happen is the
    // reset being applied to a client that is *already* at that screen. So
    // the reset opens the frame and the ring follows it once, and the ring
    // is emptied as it is sent; otherwise the same history is painted again
    // on every attach and the screen grows a blank gap between an old
    // prompt and the one the shell is actually on.
    //
    // A full-screen program is the exception. It draws by moving a cursor
    // rather than by writing lines, so the tail of the ring is not the screen
    // it is showing and no tail can be cut: this session's ring holds no
    // newlines at all, so every attach shipped the whole four megabytes of
    // cursor moves for the phone to parse before it could paint. The screen
    // that matters is the one the program can draw on demand, so the client
    // is cleared and the program is asked for it — that ask is the kick.
    let replay = if alt_screen {
        replay_reset(&modes)
    } else {
        replay_frame(None, &modes, &ring, eff_rows)
    };
    (rx, sub_id, replay)
}

/// Send `ready`, then the replay. `false` means the client went away first.
pub(crate) async fn greet<S>(
    writer: &MessageWriter<WriteHalf<S>>,
    session: &Session,
    id: &str,
    cols: u16,
    rows: u16,
    replay: &[u8],
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let ready = json!({
        "type": "ready",
        "shell": session.shell,
        "cwd": session.dir,
        "cols": cols,
        "rows": rows,
        "id": id,
        "pid": session.pid(),
    })
    .to_string();
    if writer
        .write_message(OP_TEXT, ready.as_bytes())
        .await
        .is_err()
    {
        return false;
    }
    if !replay.is_empty() && writer.write_message(OP_BINARY, replay).await.is_err() {
        return false;
    }
    true
}

/// The writer half: everything the session broadcasts, out to the phone.
pub(crate) async fn pump_writer<S>(
    writer_session: Arc<Session>,
    writer: MessageWriter<WriteHalf<S>>,
    mut rx: broadcast::Receiver<Frame>,
    eff_rows: u16,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    loop {
        match rx.recv().await {
            Ok(Frame::Binary(chunk)) => {
                if writer.write_message(OP_BINARY, &chunk).await.is_err() {
                    return;
                }
            }
            Ok(Frame::Text(text)) => {
                if writer
                    .write_message(OP_TEXT, text.as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Ok(Frame::Ping) => {
                if writer.write_message(OP_PING, &[]).await.is_err() {
                    return;
                }
            }
            // A slow link drops frames rather than growing without
            // bound, and `continue` left the client painting the rest of
            // its life from a screen that had lost a middle: the phone
            // showed a stale screen while the shell kept printing, and
            // only a resize (which asks for a repaint) put it right. So a
            // gap is repaired, not skipped: the client is cleared and
            // given the tail of the ring — the same frame an attach
            // sends — or, for a full-screen program, cleared and asked to
            // draw itself again.
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                let (resync, alt) = {
                    let ring = writer_session
                        .ring
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let tracker = writer_session
                        .modes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    resync_frame(&tracker, &ring, eff_rows)
                };
                tracing::warn!(
                    "terminal {}: the client fell {missed} frame(s) behind; resyncing its screen",
                    writer_session.id
                );
                if writer.write_message(OP_BINARY, &resync).await.is_err() {
                    return;
                }
                if alt {
                    // The screen the program draws is the only one that
                    // matters, so it is asked for rather than guessed.
                    let _ = writer_session.pty.kick();
                }
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
        if writer_session.cancel.is_cancelled() {
            return;
        }
    }
}

pub(crate) async fn websocket(State(server): State<Arc<Server>>, request: Request) -> Response {
    if !server.ticket_ok(&request) {
        return (StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    if !aixodia_wsock::is_upgrade(request.headers()) {
        return (StatusCode::BAD_REQUEST, "websocket upgrade required").into_response();
    }
    let (cols, rows) = wanted_size(request.uri().query().unwrap_or(""));
    let id = request
        .uri()
        .query()
        .unwrap_or("")
        .split('&')
        .find_map(|pair| pair.strip_prefix("id="))
        .map(percent_decode)
        .unwrap_or_default();
    let server2 = server.clone();
    aixodia_wsock::accept(request, move |conn| async move {
        let _ = server2.attach(conn.into_inner(), id, cols, rows).await;
    })
}

pub(crate) async fn ticket(
    State(server): State<Arc<Server>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !aixodia_wsock::bearer_ok(&headers, &server.token) {
        return (StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    let (ticket, expires_at) = server.issue_ticket();
    Json(json!({"ticket": ticket, "expires_at": expires_at})).into_response()
}

pub(crate) async fn list(
    State(server): State<Arc<Server>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !aixodia_wsock::bearer_ok(&headers, &server.token) {
        return (StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    let terminals: Vec<Value> = server.list().iter().map(Info::json).collect();
    Json(json!({"terminals": terminals})).into_response()
}

pub(crate) async fn close(
    State(server): State<Arc<Server>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !aixodia_wsock::bearer_ok(&headers, &server.token) {
        return (StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    let id = id.trim_matches('/').to_string();
    if id.is_empty() {
        return (StatusCode::BAD_REQUEST, "id required").into_response();
    }
    let session = server
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned();
    if let Some(session) = session {
        server.drop_session(&id, &session);
    } else {
        // Nothing in memory is not nothing on the machine: a shell outlives an
        // engine restart in its holder, so a close that only looked in the map
        // would report success and leave the shell running.
        holder::close(&id);
    }
    StatusCode::NO_CONTENT.into_response()
}
