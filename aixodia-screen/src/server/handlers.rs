//! HTTP handlers for the screen socket: ticket, info, and the upgrade.

use super::attach::attach;
use super::*;

/// The screen socket, and the one endpoint that says whether it will work.
pub fn router(hub: Arc<ScreenHub>) -> Router {
    Router::new()
        .route("/api/screen", get(socket))
        .route("/api/screen/info", get(info))
        .route("/api/screen/ticket", axum::routing::post(ticket))
        .route("/api/screen/deps", get(deps))
        .route(
            "/api/screen/deps/install",
            axum::routing::post(deps_install),
        )
        .with_state(hub)
}

/// Issues a ticket for a socket dial. A WebSocket upgrade cannot carry a header
/// from the clients this serves, so the signed-in request happens here and the
/// dial carries only the ticket.
async fn ticket(State(hub): State<Arc<ScreenHub>>, headers: axum::http::HeaderMap) -> Response {
    if !aixodia_wsock::bearer_ok(&headers, &hub.token) {
        return (axum::http::StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    let (ticket, expires_at) = hub.tickets.issue();
    axum::Json(serde_json::json!({ "ticket": ticket, "expires_at": expires_at })).into_response()
}

#[derive(Serialize)]
struct Info {
    available: bool,
    width: u32,
    height: u32,
    fps: u32,
    tile: u32,
    quality: u8,
    shm: bool,
    /// Why the screen cannot be shown, when it cannot.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// Answers whether this machine has a display the app can look at, without
/// opening a socket. The app asks once so it can hide the feature instead of
/// showing a screen that will never fill.
async fn info(State(hub): State<Arc<ScreenHub>>, headers: axum::http::HeaderMap) -> Response {
    // Same credential as the ticket endpoint: this used to answer (and even
    // open the compositor via ensure_screen) with no check of its own,
    // relying entirely on middleware composition the router never stated.
    if !aixodia_wsock::bearer_ok(&headers, &hub.token) {
        return (axum::http::StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    let settings = hub.settings_now();
    match hub.ensure_screen() {
        Ok(()) => {
            let (width, height, shm) = hub.describe();
            axum::Json(Info {
                available: true,
                width,
                height,
                fps: settings.fps,
                tile: settings.encode.tile,
                quality: settings.encode.quality,
                shm,
                reason: None,
            })
            .into_response()
        }
        Err(reason) => axum::Json(Info {
            available: false,
            width: settings.width,
            height: settings.height,
            fps: settings.fps,
            tile: settings.encode.tile,
            quality: settings.encode.quality,
            shm: false,
            reason: Some(reason),
        })
        .into_response(),
    }
}

async fn socket(
    ws: WebSocketUpgrade,
    State(hub): State<Arc<ScreenHub>>,
    request: axum::extract::Request,
) -> Response {
    // Either a bearer (a browser or the CLI) or the single-use ticket the app
    // fetched a moment ago. The middleware in front of this has already let a
    // ticket-bearing dial through, so this is where it is actually spent.
    if !hub.tickets.admits(&request, &hub.token) {
        return (axum::http::StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    let query = request.uri().query().unwrap_or_default().to_owned();
    ws.on_upgrade(move |socket| async move {
        let (sink, source) = socket.split();
        attach(hub, &query, sink, source).await;
    })
}

/// The cursor, as a viewer reads it: its pixels, its hot spot, and what it says
/// about the thing under the pointer.
///
/// One builder for both the first message of a connection and every change
/// afterwards, so a viewer can never be told two different things about the
/// same shape.
pub(crate) fn cursor_message(cursor: &cursor::Now, at: Option<(i32, i32)>) -> serde_json::Value {
    serde_json::json!({
        "type": "cursor",
        "width": cursor.width,
        "height": cursor.height,
        "hot_x": cursor.hot_x,
        "hot_y": cursor.hot_y,
        // Where the pointer was when this shape was read, in the picture's own
        // pixels. Without it the shape is an answer with no question.
        "x": at.map(|(x, _)| x),
        "y": at.map(|(_, y)| y),
        // Whether a tap here lands in something text can be typed into, which
        // is what brings a phone's keyboard up — and puts it away again.
        "role": cursor.role().as_str(),
        "rgba": base64::engine::general_purpose::STANDARD.encode(&cursor.rgba),
    })
}

/// One query parameter, or `None` when it is missing or cannot be parsed.
pub(crate) fn query_param<T: std::str::FromStr>(query: &str, name: &str) -> Option<T> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| value.parse().ok())
}

async fn deps(
    State(hub): State<Arc<ScreenHub>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    if !aixodia_wsock::bearer_ok(&headers, &hub.token) {
        return (axum::http::StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    let has_xvnc = crate::xvnc::available();
    let has_openbox = crate::xvnc::available_wm();
    let missing = crate::xvnc::missing_bins();
    let backend = if crate::pane::use_xvnc() {
        "xvnc"
    } else {
        "wayland"
    };
    axum::Json(serde_json::json!({ "backend": backend, "hasXvnc": has_xvnc, "hasOpenbox": has_openbox, "missing": missing })).into_response()
}

async fn deps_install(
    State(hub): State<Arc<ScreenHub>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    if !aixodia_wsock::bearer_ok(&headers, &hub.token) {
        return (axum::http::StatusCode::UNAUTHORIZED, "token rejected").into_response();
    }
    match tokio::task::spawn_blocking(crate::xvnc::install_missing).await { Ok(Ok(_)) => axum::Json(serde_json::json!({ "ok": true, "hasXvnc": crate::xvnc::available(), "hasOpenbox": crate::xvnc::available_wm(), "missing": crate::xvnc::missing_bins() })).into_response(), Ok(Err(err)) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(serde_json::json!({ "ok": false, "error": err }))).into_response(), Err(join_err) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(serde_json::json!({ "ok": false, "error": format!("install task failed: {join_err}") }))).into_response() }
}
