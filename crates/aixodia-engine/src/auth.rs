//! Who may use this engine when it is not behind Cloudflare Access.
//!
//! The engine used to lean on two services to decide that: Cloudflare Access
//! put a sign-in page in front of its hostname, and an auth Worker issued the
//! bearer tokens the middleware then asked about. Both are gone here. What
//! remains is the operator surface on a LAN, and the question the guard has to
//! answer is the same one every time: is the caller the person who owns this
//! machine?
//!
//! Two credentials can answer yes.
//!
//! * A pairing link. `aixodia start` mints a short-lived single-use code into
//!   the engine's state directory and prints the link that carries it for a
//!   browser to open.
//!   The exchange endpoint spends the code and hands back a signed session
//!   cookie. The app can get the same session from `/auth/token` by presenting
//!   its GitHub token.
//! * That session cookie, on every request after.
//! * The GitHub token itself, presented directly as a bearer. The app signs
//!   in with GitHub once and holds that token on the phone; every engine it
//!   owns belongs to that same account, so presenting the token proves the
//!   caller to all of them without an exchange per engine. The first
//!   presentation is checked against GitHub and the answer is cached, so
//!   later requests cost no network at all.
//!
//! Both are checked here rather than in a router layer so that nothing is
//! reachable before the owner is known, and `/healthz` stays public because the
//! launcher itself asks it to decide whether the engine is up.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use axum::Router;
use serde::Deserialize;
use serde_json::json;

use crate::host;

/// The cookie a browser holds once it has exchanged a pairing code.
pub const SESSION_COOKIE: &str = "aixodia_session";

/// How long a browser session earned through a pairing link lasts. This is the
/// engine's own credential, not a third-party session: the owner is on the same
/// LAN, and asking them to pair again every few minutes would make the link the
/// only thing they ever use.
pub const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The path a browser is sent to before it is given the dashboard.
pub const PAIR_PATH: &str = "/auth/connect";

/// The file `aixodia start` writes its code and expiry into.
pub const PAIR_FILE: &str = "pair.code";

/// Where the app trades the GitHub token it signed in with for this engine's
/// own session. Public, because holding a valid GitHub token *is* the
/// credential; the answer is a cookie value, not a GitHub token.
pub const TOKEN_PATH: &str = "/auth/token";

/// The owner's GitHub login and the extra logins allowed beside it, as the
/// launcher recorded them.
#[derive(Debug, Clone, Deserialize)]
pub struct OwnerFile {
    /// The GitHub login `gh auth status` reported when `aixodia start` ran.
    pub login: String,
    /// Extra logins allowed in, comma-separated, from `AIXODIA_ALLOWED_USERS`.
    #[serde(default)]
    pub allowed: String,
}

impl OwnerFile {
    /// Every login allowed in, lower-cased, in the order they were written.
    pub fn allowed_logins(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for login in std::iter::once(self.login.as_str()).chain(self.allowed.split(',')) {
            let login = login
                .trim()
                .trim_start_matches('@')
                .trim()
                .to_ascii_lowercase();
            if !login.is_empty() && !out.contains(&login) {
                out.push(login);
            }
        }
        out
    }
}

/// How long a GitHub token accepted directly stays accepted without asking
/// GitHub again. Long enough that a screen streaming over the room does not
/// become a GitHub API client, short enough that a revoked token stops
/// working within minutes.
const GITHUB_CACHE_TTL: Duration = Duration::from_secs(300);

/// The signed-in state a request is judged by.
pub struct Auth {
    /// See [`OwnerFile`]. Empty means nobody may sign in, which is what a
    /// state directory with no owner file means: the launcher has not run.
    allowed: Vec<String>,
    /// The secret that signs the session cookie. Kept beside the owner file,
    /// created on first use so a restarted engine does not sign everyone out.
    secret: Vec<u8>,
    /// GitHub tokens already proven to belong to an allowed login, keyed by
    /// the hash of the token (never the token itself), with when the proof
    /// stops being trusted.
    github_cache: std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
    /// Where GitHub is asked who a token belongs to. A field rather than an
    /// environment read per call, so the tests can point it at a local fake
    /// without leaking state into parallel tests.
    github_base: String,
}

impl Auth {
    /// Reads the owner the launcher recorded, or answers with an empty
    /// allowlist when it has not recorded one yet.
    pub fn load() -> anyhow::Result<Auth> {
        let owner = read_owner()?;
        let allowed = owner.allowed_logins();
        if allowed.is_empty() {
            tracing::warn!(
                "auth: no owner is recorded; run 'aixodia start' so gh can name one, \
                 or set AIXODIA_ALLOWED_USERS"
            );
        }
        Ok(Auth {
            allowed,
            secret: host::session_secret()?,
            github_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            github_base: github_api_base(),
        })
    }

    /// The logins allowed in, as the guard reports them.
    pub fn allowed_logins(&self) -> &[String] {
        &self.allowed
    }

    /// Signs a value so a cookie cannot be altered by whoever holds it.
    fn sign(&self, value: &str) -> String {
        use hmac::Mac as _;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&self.secret)
            .expect("hmac accepts any key length");
        mac.update(value.as_bytes());
        hex(&mac.finalize().into_bytes())
    }

    /// The cookie value for `login` that expires `expires` unix seconds.
    pub fn session_cookie(&self, login: &str, expires: i64) -> String {
        let payload = format!("{login}.{expires}");
        format!("{payload}.{}", self.sign(&payload))
    }

    /// The login a cookie vouches for, or none when the cookie is forged,
    /// expired or not the owner.
    pub fn session_login(&self, cookie: &str) -> Option<String> {
        let (rest, signature) = cookie.rsplit_once('.')?;
        if !crate::http::constant_time_eq(self.sign(rest).as_bytes(), signature.as_bytes()) {
            return None;
        }
        let (login, expires) = rest.rsplit_once('.')?;
        let expires: i64 = expires.parse().ok()?;
        if expires <= crate::tunnel::now_unix() {
            return None;
        }
        let login = login.to_ascii_lowercase();
        self.allowed
            .iter()
            .any(|allowed| allowed == &login)
            .then_some(login)
    }

    /// Whether `login` is one of the logins allowed in.
    pub fn is_owner(&self, login: &str) -> bool {
        let login = login.trim_start_matches('@').to_ascii_lowercase();
        self.allowed.iter().any(|allowed| allowed == &login)
    }

    /// The login a GitHub token presented directly belongs to, when it is an
    /// allowed one — asked of GitHub once, then remembered for
    /// [`GITHUB_CACHE_TTL`]. Keyed by the token's hash, so the cache never
    /// holds a credential a memory dump could lift. A token GitHub refuses,
    /// or an account outside the allowlist, is not cached: the next
    /// presentation asks again, which is what lets a re-sign-in take effect
    /// without restarting the engine.
    async fn github_login_cached(&self, token: &str) -> Option<String> {
        use sha2::Digest as _;
        let key = hex(&sha2::Sha256::digest(token.as_bytes()));
        let now = std::time::Instant::now();
        if let Ok(cache) = self.github_cache.lock() {
            if let Some((login, until)) = cache.get(&key) {
                if *until > now {
                    return Some(login.clone());
                }
            }
        }
        let login = github_login_at(&self.github_base, token).await.ok()?;
        if !self.is_owner(&login) {
            return None;
        }
        if let Ok(mut cache) = self.github_cache.lock() {
            cache.insert(key, (login.clone(), now + GITHUB_CACHE_TTL));
        }
        Some(login)
    }

    /// Spends a pairing code, answering whether it was live.
    ///
    /// The code lives in a file the launcher wrote, not in this process's
    /// memory: `aixodia start` and the engine are two processes, and the code
    /// has to survive both of them. A live code is removed as it is spent, so
    /// a link works once even if two browsers race for it.
    pub fn spend_code(&self, code: &str) -> bool {
        let path = pair_file();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return false;
        };
        let mut lines = raw.lines();
        let Some(held) = lines.next().map(str::trim) else {
            return false;
        };
        let expires = lines
            .next()
            .map(str::trim)
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let live = expires > crate::tunnel::now_unix();
        let matched = live && crate::http::constant_time_eq(held.as_bytes(), code.as_bytes());
        if matched {
            let _ = std::fs::remove_file(&path);
        }
        matched
    }
}

fn pair_file() -> PathBuf {
    aixodia_state::path(PAIR_FILE)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Reads the owner file the launcher wrote, or a blank one.
pub fn read_owner() -> anyhow::Result<OwnerFile> {
    let path = aixodia_state::path(host::OWNER_FILE);
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            let owner: OwnerFile = serde_json::from_str(&raw).map_err(|err| {
                anyhow::anyhow!(
                    "{} is not the owner file the launcher writes: {err}",
                    path.display()
                )
            })?;
            Ok(owner)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(OwnerFile {
            login: String::new(),
            allowed: String::new(),
        }),
        Err(err) => Err(anyhow::anyhow!("cannot read {}: {err}", path.display())),
    }
}

// --- the pairing exchange ------------------------------------------------

/// Query of the exchange endpoint.
#[derive(Debug, Deserialize)]
pub struct ConnectQuery {
    /// The code `aixodia start` minted.
    pub code: String,
    /// Where to go once the code has been spent.
    #[serde(default)]
    pub next: String,
}

/// The exchange route: spends the code, sets the session cookie, redirects to
/// the surface the browser asked for.
async fn connect(State(auth): State<Arc<Auth>>, request: Request) -> Response {
    let query = match axum::extract::Query::<ConnectQuery>::try_from_uri(request.uri()) {
        Ok(query) => query.0,
        Err(_) => return (StatusCode::BAD_REQUEST, "a pairing code is required").into_response(),
    };
    let login = auth
        .allowed
        .first()
        .cloned()
        .unwrap_or_else(|| "owner".to_string());
    if !auth.spend_code(&query.code) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "pairing link expired or already used"})),
        )
            .into_response();
    }
    let cookie = auth.session_cookie(
        &login,
        crate::tunnel::now_unix() + SESSION_TTL.as_secs() as i64,
    );
    let next = next_path(&query.next);
    let cookie_header = format!(
        "{SESSION_COOKIE}={cookie}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        SESSION_TTL.as_secs()
    );
    (
        StatusCode::SEE_OTHER,
        [
            (
                header::LOCATION,
                HeaderValue::from_str(&next).unwrap_or_else(|_| HeaderValue::from_static("/")),
            ),
            (
                header::SET_COOKIE,
                HeaderValue::from_str(&cookie_header)
                    .unwrap_or_else(|_| HeaderValue::from_static("")),
            ),
        ],
    )
        .into_response()
}

/// Where the exchange may send a browser. Only a path on this engine, never an
/// absolute URL: a link that bounces to another origin would hand the cookie
/// away.
fn next_path(next: &str) -> String {
    let next = next.trim();
    if next.starts_with('/') && !next.starts_with("//") {
        next.to_string()
    } else {
        "/".to_string()
    }
}

/// Body of the token exchange: the GitHub access token the app holds.
#[derive(Debug, Deserialize)]
pub struct TokenBody {
    /// A `gho_`/`ghu_`/`ghp_` token, or the login itself when the caller has
    /// already proved who it is some other way (the CLI).
    pub token: String,
}

/// Answers with this engine's session value for a caller who can prove they
/// are the owner.
///
/// The proof is a GitHub token: `GET https://api.github.com/user` with it names
/// an account, and that account has to be on the allowlist. The token is not
/// stored and never leaves this function — what the app keeps is the signed
/// session value, which the engine can check without any network at all. So
/// signing in needs GitHub once, and every request afterwards is offline.
async fn exchange(State(auth): State<Arc<Auth>>, Json(body): Json<TokenBody>) -> Response {
    let presented = body.token.trim().to_string();
    if presented.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "a token is required"})),
        )
            .into_response();
    }

    // A login (not a token) is accepted directly on the engine's own network:
    // the CLI signs in with `gh` and already knows who it is. Once a tunnel
    // makes the engine public, a login is a name anyone can read from GitHub,
    // so only a real token — checked against GitHub below — is proof.
    if !crate::gateway::is_public() && auth.is_owner(&presented) {
        return session_answer(&auth, &presented);
    }

    match github_login(&presented).await {
        Ok(login) if auth.is_owner(&login) => session_answer(&auth, &login),
        Ok(login) => (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "not the owner", "login": login})),
        )
            .into_response(),
        Err(err) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "GitHub refused the token", "detail": err})),
        )
            .into_response(),
    }
}

fn session_answer(auth: &Auth, login: &str) -> Response {
    let expires = crate::tunnel::now_unix() + SESSION_TTL.as_secs() as i64;
    Json(json!({
        "login": login.to_ascii_lowercase(),
        "token": auth.session_cookie(login, expires),
        "expires_at": expires,
    }))
    .into_response()
}

/// The login a token belongs to, or the reason it could not be asked.
async fn github_login(token: &str) -> Result<String, String> {
    github_login_at(&github_api_base(), token).await
}

/// Where GitHub is asked. Overridable so the tests can answer locally
/// instead of calling the real API with a fake token.
fn github_api_base() -> String {
    std::env::var("AIXODIA_GITHUB_API_BASE")
        .unwrap_or_else(|_| "https://api.github.com".to_string())
}

async fn github_login_at(base: &str, token: &str) -> Result<String, String> {
    let response = reqwest::Client::new()
        .get(format!("{}/user", base.trim_end_matches('/')))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "aixodia-engine")
        .bearer_auth(token)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|err| err.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let body: serde_json::Value = response.json().await.map_err(|err| err.to_string())?;
    body.get("login")
        .and_then(|value| value.as_str())
        .map(|login| login.to_string())
        .ok_or_else(|| "the answer did not name a login".to_string())
}

/// The router the pairing exchange is mounted on. It is merged before the
/// guard so it can be reached without a session.
pub fn router(auth: Arc<Auth>) -> Router {
    Router::new()
        .route(PAIR_PATH, get(connect))
        .route(TOKEN_PATH, axum::routing::post(exchange))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(auth)
}

// --- the guard -----------------------------------------------------------

/// The header the guard sets once it has accepted a caller.
const VERIFIED_HEADER: &str = "x-aixodia-verified";

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}

fn bearer(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .trim_start_matches("Bearer ")
        .trim()
}

/// Paths the guard lets through without a credential.
///
/// `/healthz` has to be public: the launcher asks it to decide whether the
/// engine is up, and a machine that cannot say it is alive cannot be started.
/// The exchange itself is public because holding a valid code *is* the
/// credential. A socket dial that carries a ticket is let through here because
/// only the handler that minted the ticket can spend it.
fn is_public(path: &str, query: Option<&str>) -> bool {
    if path == "/healthz" || path == PAIR_PATH || path == TOKEN_PATH {
        return true;
    }
    matches!(path, "/terminal" | "/api/screen") && query.is_some_and(|q| q.contains("ticket="))
}

/// Every route behind this answers only the owner.
pub async fn guard(State(auth): State<Arc<Auth>>, mut request: Request, next: Next) -> Response {
    request.headers_mut().remove(VERIFIED_HEADER);
    if is_public(request.uri().path(), request.uri().query()) {
        return next.run(request).await;
    }
    if allowed_caller(&auth, request.headers(), crate::gateway::is_public()).await {
        request
            .headers_mut()
            .insert(VERIFIED_HEADER, HeaderValue::from_static("1"));
        return next.run(request).await;
    }
    if wants_html(request.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            )],
            Body::from(sign_in_page()),
        )
            .into_response();
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "unauthorized", "code": "PAIR_REQUIRED"})),
    )
        .into_response()
}

/// Whether the request carries a credential this engine accepts.
async fn allowed_caller(auth: &Auth, headers: &HeaderMap, public: bool) -> bool {
    if let Some(session) = cookie(headers, SESSION_COOKIE) {
        if auth.session_login(&session).is_some() {
            return true;
        }
    }
    // A bearer can carry either of the two things this engine mints.
    //
    // The session value is what `/auth/token` answers with, and every transport
    // in the app sends it as `Authorization: Bearer`. It is the same signed
    // value the cookie holds, so it is checked the same way — signature,
    // expiry, allowlist — and a token issued for a browser cannot outlive the
    // account it names.
    //
    // A bare login is what the CLI presents on a LAN. It is compared as a login
    // rather than verified as a token, so nothing has to call GitHub to answer
    // — and for that same reason it is not accepted while a tunnel exposes the
    // engine, where the login is public knowledge rather than a secret.
    //
    // A GitHub token presented directly is the third way in: the app signs in
    // with GitHub once and holds that token on the phone, and every engine
    // the account owns can verify it the same way the exchange does. The
    // first presentation costs one call to GitHub; the cache in
    // [`Auth::github_login_cached`] carries the rest.
    let presented = bearer(headers);
    if presented.is_empty() {
        return false;
    }
    if auth.session_login(presented).is_some() || (!public && auth.is_owner(presented)) {
        return true;
    }
    auth.github_login_cached(presented).await.is_some()
}

fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"))
}

fn sign_in_page() -> String {
    let mut page = String::from(
        "<!doctype html><meta charset=\"utf-8\"><title>aixodia</title>\
         <style>body{font:16px system-ui;max-width:36rem;margin:12vh auto;padding:0 1.5rem;color:#111}\
         code{background:#f4f4f5;padding:.15rem .35rem;border-radius:.25rem}\
         a{color:#2563eb}</style>\
         <h1>Sign in to aixodia</h1><p>This engine is private. Sign in with the account that owns it.</p>",
    );
    if let Some(login) = host::owner_hint() {
        page.push_str(&format!(
            "<p>Sign in as <strong>{login}</strong> on the machine that runs the engine, then \
             open the pairing link it printed:</p><p><code>aixodia start</code></p>"
        ));
    } else {
        page.push_str(
            "<p>No owner is recorded. On the machine that runs the engine run \
             <code>aixodia start</code> and open the pairing link it prints.</p>",
        );
    }
    page.push_str("</body>");
    page
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(allowed: &[&str]) -> Auth {
        Auth {
            allowed: allowed.iter().map(|l| l.to_ascii_lowercase()).collect(),
            secret: b"test-secret".to_vec(),
            github_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            github_base: "https://api.github.com".to_string(),
        }
    }

    #[test]
    fn a_session_cookie_names_its_owner_and_is_checked() {
        let auth = auth(&["owner"]);
        let cookie = auth.session_cookie("Owner", crate::tunnel::now_unix() + 60);
        assert_eq!(auth.session_login(&cookie).as_deref(), Some("owner"));
    }

    #[test]
    fn a_tampered_cookie_is_refused() {
        let auth = auth(&["owner"]);
        let cookie = auth.session_cookie("owner", crate::tunnel::now_unix() + 60);
        let (rest, _) = cookie.rsplit_once('.').unwrap();
        let forged = format!("{rest}.{}", "0".repeat(64));
        assert_eq!(auth.session_login(&forged), None);
    }

    #[test]
    fn an_expired_cookie_is_refused() {
        let auth = auth(&["owner"]);
        let cookie = auth.session_cookie("owner", crate::tunnel::now_unix() - 1);
        assert_eq!(auth.session_login(&cookie), None);
    }

    #[test]
    fn a_login_outside_the_allowlist_is_refused() {
        let auth = auth(&["owner"]);
        let cookie = auth.session_cookie("other", crate::tunnel::now_unix() + 60);
        assert_eq!(auth.session_login(&cookie), None);
        assert!(!auth.is_owner("other"));
    }

    #[tokio::test]
    async fn a_bare_login_opens_the_lan_but_not_a_tunnel() {
        let auth = auth(&["owner"]);
        let mut bare = HeaderMap::new();
        bare.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer owner"),
        );
        assert!(
            allowed_caller(&auth, &bare, false).await,
            "the CLI's login is enough on the machine's own network"
        );
        assert!(
            !allowed_caller(&auth, &bare, true).await,
            "a public GitHub login proves nothing once a tunnel exposes the engine"
        );

        let cookie = auth.session_cookie("owner", crate::tunnel::now_unix() + 60);
        let mut signed = HeaderMap::new();
        signed.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {cookie}")).unwrap(),
        );
        assert!(
            allowed_caller(&auth, &signed, true).await,
            "the session the exchange mints still opens a tunnel"
        );
    }

    /// A GitHub token presented directly: proved against GitHub once, then
    /// accepted like a session — and a stranger's token refused, so the
    /// tunnel path cannot be opened by any GitHub account that can sign in.
    #[tokio::test]
    async fn a_github_token_opens_the_door_without_an_exchange() {
        use std::io::{Read as _, Write as _};
        use tower::ServiceExt as _;

        // A fake GitHub answering `/user` with whichever login the test has
        // currently chosen, so the proof runs without the real API.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let login = std::sync::Arc::new(std::sync::Mutex::new("owner".to_string()));
        let served = login.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut stream) = conn else { continue };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let name = served.lock().unwrap().clone();
                let body = format!(r#"{{"login":"{name}"}}"#);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let mut only = auth(&["owner"]);
        only.github_base = format!("http://127.0.0.1:{port}");
        let auth = Arc::new(only);
        let door = Router::new()
            .route("/secret", axum::routing::get(|| async { "open" }))
            .layer(axum::middleware::from_fn_with_state(auth.clone(), guard))
            .merge(router(auth.clone()));

        for token in ["ghp_owner-token", "ghp_owner-token"] {
            let opened = door
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/secret")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                opened.status(),
                StatusCode::OK,
                "the owner's GitHub token opens the door directly"
            );
        }

        *login.lock().unwrap() = "stranger".to_string();
        let refused = door
            .oneshot(
                Request::builder()
                    .uri("/secret")
                    .header(header::AUTHORIZATION, "Bearer ghp_stranger-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            refused.status(),
            StatusCode::UNAUTHORIZED,
            "a GitHub account outside the allowlist is refused"
        );
    }

    #[test]
    fn the_owner_file_merges_the_extra_allowlist() {
        let owner = OwnerFile {
            login: "@Alice".to_string(),
            allowed: "bob, alice,,".to_string(),
        };
        assert_eq!(owner.allowed_logins(), vec!["alice", "bob"]);
    }

    #[test]
    fn the_exchange_only_ever_redirects_inside_this_engine() {
        assert_eq!(next_path("/api/settings"), "/api/settings");
        assert_eq!(next_path("//evil.example"), "/");
        assert_eq!(next_path("https://evil.example"), "/");
        assert_eq!(next_path(""), "/");
    }

    /// The whole door, over the router a request actually meets: a code that
    /// the launcher wrote is exchanged for a cookie, and the cookie is what
    /// gets a later request past the guard.
    #[tokio::test]
    async fn a_pairing_code_is_spent_once_and_the_cookie_it_earns_opens_the_door() {
        use tower::ServiceExt as _;

        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("AIXODIA_STATE_DIR", dir.path());
        std::fs::write(
            dir.path().join(PAIR_FILE),
            format!("code123\n{}\n", crate::tunnel::now_unix() + 300),
        )
        .unwrap();

        let auth = Arc::new(auth(&["owner"]));
        let door = Router::new()
            .route("/secret", axum::routing::get(|| async { "open" }))
            .layer(axum::middleware::from_fn_with_state(auth.clone(), guard))
            .merge(router(auth.clone()));

        let closed = door
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(closed.status(), StatusCode::UNAUTHORIZED);

        let exchange = door
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/auth/connect?code=code123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(exchange.status(), StatusCode::SEE_OTHER);
        let set_cookie = exchange
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let cookie = set_cookie.split(';').next().unwrap().to_string();

        let opened = door
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/secret")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(opened.status(), StatusCode::OK);

        let again = door
            .oneshot(
                Request::builder()
                    .uri("/auth/connect?code=code123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            again.status(),
            StatusCode::UNAUTHORIZED,
            "a code is spent once"
        );

        std::env::remove_var("AIXODIA_STATE_DIR");
    }

    /// The exchange the app uses: the login it proved is traded for a cookie,
    /// and that cookie opens the door. A login outside the allowlist is
    /// refused before any cookie is minted.
    #[tokio::test]
    async fn a_proven_login_is_traded_for_a_cookie_that_opens_the_door() {
        use tower::ServiceExt as _;

        let auth = Arc::new(auth(&["owner"]));
        let door = Router::new()
            .route("/secret", axum::routing::get(|| async { "open" }))
            .layer(axum::middleware::from_fn_with_state(auth.clone(), guard))
            .merge(router(auth.clone()));

        let refused = door
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(TOKEN_PATH)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"token":"stranger"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

        let granted = door
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(TOKEN_PATH)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"token":"owner"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(granted.status(), StatusCode::OK);
        let body = axum::body::to_bytes(granted.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let session = json["token"].as_str().unwrap();
        assert_eq!(json["login"], "owner");

        let opened = door
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/secret")
                    .header(header::COOKIE, format!("{SESSION_COOKIE}={session}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(opened.status(), StatusCode::OK);

        // The app's transports carry the same value as a bearer, so it has to
        // be accepted there too — otherwise a sign-in succeeds and every
        // request after it is refused.
        let as_bearer = door
            .oneshot(
                Request::builder()
                    .uri("/secret")
                    .header(header::AUTHORIZATION, format!("Bearer {session}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            as_bearer.status(),
            StatusCode::OK,
            "the session the exchange answers with has to work as a bearer"
        );
    }

    #[test]
    fn healthz_and_the_exchange_are_reachable_without_a_session() {
        assert!(is_public("/healthz", None));
        assert!(is_public(PAIR_PATH, Some("code=x")));
        assert!(
            is_public(TOKEN_PATH, None),
            "the token exchange is the door"
        );
        assert!(is_public("/terminal", Some("ticket=abc")));
        assert!(!is_public("/api/settings", None));
        assert!(!is_public("/terminal", Some("cols=80")));
    }
}
