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
//!   cookie.
//! * That session cookie, on every request after.
//! * The shared session token, presented directly as a bearer. One token
//!   serves every engine this account owns: an engine keeps it in its
//!   state directory, publishes it in the rendezvous announcement beside
//!   its address, and adopts the announced value whenever another engine
//!   published one first. The phone reads it from that announcement and
//!   presents it here — it never sends its GitHub token to an engine, so
//!   a token that expires eight hours after issue (as GitHub App user
//!   tokens do) can no longer lock the phone out of its own machines.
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

/// The file holding this account's shared session token.
pub const SESSION_TOKEN_FILE: &str = "session-token";

/// The signed-in state a request is judged by.
pub struct Auth {
    /// See [`OwnerFile`]. Empty means nobody may sign in, which is what a
    /// state directory with no owner file means: the launcher has not run.
    allowed: Vec<String>,
    /// The secret that signs the session cookie. Kept beside the owner file,
    /// created on first use so a restarted engine does not sign everyone out.
    secret: Vec<u8>,
    /// The shared session token, in a slot the rendezvous publish can
    /// update when it adopts the announced value from another engine.
    session_token: Arc<std::sync::Mutex<String>>,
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
            session_token: session_token_slot()?,
        })
    }

    /// The shared slot holding the session token, for the rendezvous
    /// publish to adopt an announced token into.
    pub fn session_tokens(&self) -> Arc<std::sync::Mutex<String>> {
        self.session_token.clone()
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

/// A fresh slot holding this account's shared session token, creating
/// and persisting one on first use. The one-shot `publish` command uses
/// this without loading the whole guard.
pub fn session_token_slot() -> anyhow::Result<Arc<std::sync::Mutex<String>>> {
    Ok(Arc::new(std::sync::Mutex::new(
        load_or_create_session_token()?,
    )))
}

/// The persisted shared session token, generating and storing a new one
/// when this machine has never had one. Adoption from the announcement
/// (see the rendezvous publish) overwrites both the slot and the file.
pub fn load_or_create_session_token() -> anyhow::Result<String> {
    if let Some(token) = stored_session_token() {
        return Ok(token);
    }
    let token = generate_session_token()?;
    store_session_token(&token)
        .map_err(|err| anyhow::anyhow!("cannot write the session token: {err}"))?;
    Ok(token)
}

/// The shared session token as this machine last stored it, if any.
pub fn stored_session_token() -> Option<String> {
    let raw = std::fs::read_to_string(aixodia_state::path(SESSION_TOKEN_FILE)).ok()?;
    let token = raw.trim().to_string();
    (!token.is_empty()).then_some(token)
}

/// Persists the shared session token owner-only, replacing any before it.
pub fn store_session_token(token: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = aixodia_state::path(SESSION_TOKEN_FILE);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(token.as_bytes())
}

fn generate_session_token() -> anyhow::Result<String> {
    use std::io::Read as _;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(hex(&bytes))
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

/// The router the pairing exchange is mounted on. It is merged before the
/// guard so it can be reached without a session.
pub fn router(auth: Arc<Auth>) -> Router {
    Router::new()
        .route(PAIR_PATH, get(connect))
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
    if path == "/healthz" || path == PAIR_PATH {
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
    if allowed_caller(&auth, request.headers(), crate::gateway::is_public()) {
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
fn allowed_caller(auth: &Auth, headers: &HeaderMap, public: bool) -> bool {
    if let Some(session) = cookie(headers, SESSION_COOKIE) {
        if auth.session_login(&session).is_some() {
            return true;
        }
    }
    // A bearer carries the shared session token, or on the machine's own
    // network a bare login.
    //
    // The session token is the way in for the app: it reads the token from
    // the rendezvous announcement this account's engines publish, so the
    // phone never presents its GitHub token to an engine. A session value
    // minted for a browser is not a bearer here: sessions are cookies from
    // pairing, checked above, and nothing else presents them.
    //
    // A bare login is what the CLI presents on a LAN. It is compared as a
    // login rather than verified as a token, so nothing has to call
    // GitHub to answer — and for that same reason it is not accepted while
    // a tunnel exposes the engine, where the login is public knowledge
    // rather than a secret.
    let presented = bearer(headers);
    if presented.is_empty() {
        return false;
    }
    let held_hash = {
        use sha2::Digest as _;
        auth.session_token.lock().map(|held| {
            let matches = crate::http::constant_time_eq(held.as_bytes(), presented.as_bytes());
            (
                matches,
                hex(&sha2::Sha256::digest(held.as_bytes()))[..12].to_string(),
            )
        })
    };
    if let Ok((true, _)) = held_hash {
        return true;
    }
    if !public && auth.is_owner(presented) {
        return true;
    }
    // Hashes only, never a credential: enough to tell a blank bearer, the
    // shared token, and some other token apart from the log line alone.
    {
        use sha2::Digest as _;
        let presented_hash = hex(&sha2::Sha256::digest(presented.as_bytes()));
        tracing::warn!(
            "auth: rejected bearer len={} sha256={} held_sha256={}",
            presented.len(),
            &presented_hash[..12],
            held_hash.map(|(_, hash)| hash).unwrap_or_default(),
        );
    }
    false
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
            session_token: Arc::new(std::sync::Mutex::new("test-session-token".to_string())),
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

    #[test]
    fn a_bare_login_opens_the_lan_but_not_a_tunnel() {
        let auth = auth(&["owner"]);
        let mut bare = HeaderMap::new();
        bare.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer owner"),
        );
        assert!(
            allowed_caller(&auth, &bare, false),
            "the CLI's login is enough on the machine's own network"
        );
        assert!(
            !allowed_caller(&auth, &bare, true),
            "a public GitHub login proves nothing once a tunnel exposes the engine"
        );

        // A session value minted for a browser cookie is not a bearer: the
        // app presents the shared session token instead, and a cookie
        // string presented as one is just a different unknown token.
        let cookie = auth.session_cookie("owner", crate::tunnel::now_unix() + 60);
        let mut signed = HeaderMap::new();
        signed.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {cookie}")).unwrap(),
        );
        assert!(
            !allowed_caller(&auth, &signed, true),
            "a pairing session presented as a bearer opens nothing"
        );
    }

    /// The shared session token presented directly opens the door — and
    /// nothing else does: a GitHub-shaped token in particular is refused,
    /// so the tunnel path cannot be opened by a credential this engine
    /// never issued.
    #[tokio::test]
    async fn the_session_token_opens_the_door_without_an_exchange() {
        use tower::ServiceExt as _;

        let auth = Arc::new(auth(&["owner"]));
        let door = Router::new()
            .route("/secret", axum::routing::get(|| async { "open" }))
            .layer(axum::middleware::from_fn_with_state(auth.clone(), guard))
            .merge(router(auth.clone()));

        for token in ["test-session-token", "test-session-token"] {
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
                "the shared session token opens the door directly"
            );
        }

        for token in ["ghp_owner-token", "wrong-token", ""] {
            let refused = door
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
                refused.status(),
                StatusCode::UNAUTHORIZED,
                "anything but the shared session token is refused"
            );
        }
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

    #[test]
    fn healthz_and_pairing_are_reachable_without_a_session() {
        assert!(is_public("/healthz", None));
        assert!(is_public(PAIR_PATH, Some("code=x")));
        assert!(
            !is_public("/auth/token", None),
            "there is no token exchange to reach without a credential"
        );
        assert!(is_public("/terminal", Some("ticket=abc")));
        assert!(!is_public("/api/settings", None));
        assert!(!is_public("/terminal", Some("cols=80")));
    }
}
