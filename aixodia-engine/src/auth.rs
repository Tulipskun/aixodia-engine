//! Who may use this engine when it is not behind Cloudflare Access.
//!
//! The engine used to lean on two services to decide that: Cloudflare Access
//! put a sign-in page in front of its hostname, and an auth Worker issued the
//! bearer tokens the middleware then asked about. Both are gone here. What
//! remains is the operator surface on a LAN, and the question the guard has to
//! answer is the same one every time: is the caller the person who owns this
//! machine?
//!
//! One credential answers yes: the shared session token, presented directly
//! as a bearer. One token serves every engine this account owns: an engine
//! keeps it in its state directory, publishes it in the rendezvous
//! announcement beside its address, and adopts the announced value whenever
//! another engine published one first. The phone reads it from that
//! announcement and presents it here — it never sends its GitHub token to an
//! engine, so a token that expires eight hours after issue (as GitHub App
//! user tokens do) can no longer lock the phone out of its own machines.
//!
//! On the machine's own network the owner's bare login, presented as a
//! bearer by the CLI, also answers yes. It is compared as a login rather
//! than verified as a token, so nothing has to call GitHub to answer — and
//! for that same reason it is refused while a tunnel exposes the engine,
//! where the login is public knowledge rather than a secret.
//!
//! The check lives here rather than in a router layer so that nothing is
//! reachable before the owner is known, and `/healthz` stays public because
//! the launcher itself asks it to decide whether the engine is up.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::host;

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

    /// Whether `login` is one of the logins allowed in.
    pub fn is_owner(&self, login: &str) -> bool {
        let login = login.trim_start_matches('@').to_ascii_lowercase();
        self.allowed.iter().any(|allowed| allowed == &login)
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
    // create_new on the final path: if another process won the first-boot
    // race, adopt its token instead of diverging in memory.
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = aixodia_state::path(SESSION_TOKEN_FILE);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut file) => {
            file.write_all(token.as_bytes())?;
            Ok(token)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => stored_session_token()
            .ok_or_else(|| anyhow::anyhow!("session token appeared but is unreadable")),
        Err(err) => Err(anyhow::anyhow!("cannot write the session token: {err}")),
    }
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
    // Write a fresh 0600 temp in the same directory and rename it over the
    // target: the mode then always applies (truncating an existing file kept
    // its wider mode), and a symlink at the target is replaced, not followed.
    let path = aixodia_state::path(SESSION_TOKEN_FILE);
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{SESSION_TOKEN_FILE}.{}", std::process::id()));
    let write = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write
}

fn generate_session_token() -> anyhow::Result<String> {
    use std::io::Read as _;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(hex(&bytes))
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

// --- the guard -----------------------------------------------------------

/// The header the guard sets once it has accepted a caller.
const VERIFIED_HEADER: &str = "x-aixodia-verified";

fn bearer(headers: &HeaderMap) -> &str {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim();
    // One scheme, case-insensitive (RFC 7235): "bearer x" is the same
    // credential as "Bearer x", and "Bearer Bearer x" is not stripped twice.
    match auth.get(..7) {
        Some(scheme) if scheme.eq_ignore_ascii_case("Bearer ") => auth[7..].trim(),
        _ => auth,
    }
}

/// Paths the guard lets through without a credential.
///
/// `/healthz` has to be public: the launcher asks it to decide whether the
/// engine is up, and a machine that cannot say it is alive cannot be started.
/// A socket dial that carries a ticket is let through here because only the
/// handler that minted the ticket can spend it.
fn is_public(path: &str, query: Option<&str>) -> bool {
    if path == "/healthz" {
        return true;
    }
    // A real `ticket=` pair with a value: the old substring check also let
    // `?noticket=abc` and `?x=ticket=` skip the owner guard entirely.
    matches!(path, "/terminal" | "/api/screen")
        && query.is_some_and(|q| {
            q.split('&').any(|pair| {
                pair.split_once('=')
                    .is_some_and(|(key, value)| key == "ticket" && !value.is_empty())
            })
        })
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
    // A bearer carries the shared session token, or on the machine's own
    // network a bare login.
    //
    // The session token is the way in for the app: it reads the token from
    // the rendezvous announcement this account's engines publish, so the
    // phone never presents its GitHub token to an engine.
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
        // Recover a poisoned lock: the held token stays usable instead of
        // every request failing with an empty held hash in the log.
        let held = auth.session_token.lock().unwrap_or_else(|e| e.into_inner());
        let matches = crate::http::constant_time_eq(held.as_bytes(), presented.as_bytes());
        let digest = hex(&sha2::Sha256::digest(held.as_bytes()));
        (matches, digest[..12].to_string())
    };
    if held_hash.0 {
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
            held_hash.1,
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
        let login = login
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;");
        page.push_str(&format!(
            "<p>Sign in as <strong>{login}</strong> in the app that talks to this engine, or \
             open it from the machine that runs it:</p><p><code>aixodia status</code></p>"
        ));
    } else {
        page.push_str(
            "<p>No owner is recorded. On the machine that runs the engine run \
             <code>aixodia start</code> to record one.</p>",
        );
    }
    page.push_str("</body>");
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;

    fn auth(allowed: &[&str]) -> Auth {
        Auth {
            allowed: allowed.iter().map(|l| l.to_ascii_lowercase()).collect(),
            session_token: Arc::new(std::sync::Mutex::new("test-session-token".to_string())),
        }
    }

    #[test]
    fn only_a_real_ticket_pair_opens_the_public_path() {
        assert!(is_public("/terminal", Some("ticket=abc")));
        assert!(is_public("/api/screen", Some("x=1&ticket=abc")));
        assert!(!is_public("/terminal", Some("noticket=abc")));
        assert!(!is_public("/terminal", Some("x=ticket=")));
        assert!(!is_public("/terminal", Some("ticket=")));
        assert!(!is_public("/terminal", None));
        assert!(!is_public("/api/logs", Some("ticket=abc")));
    }

    #[test]
    fn bearer_scheme_is_case_insensitive_and_stripped_once() {
        let lower = {
            let mut h = HeaderMap::new();
            h.insert(
                header::AUTHORIZATION,
                HeaderValue::from_static("bearer tok"),
            );
            bearer(&h).to_string()
        };
        assert_eq!(lower, "tok");
        let doubled = {
            let mut h = HeaderMap::new();
            h.insert(
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer Bearer tok"),
            );
            bearer(&h).to_string()
        };
        assert_eq!(
            doubled, "Bearer tok",
            "the scheme is stripped once, not repeatedly"
        );
    }

    #[test]
    fn a_login_outside_the_allowlist_is_refused() {
        let auth = auth(&["owner"]);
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
    }

    /// The shared session token presented directly opens the door — and
    /// nothing else does: a GitHub-shaped token in particular is refused,
    /// so the tunnel path cannot be opened by a credential this engine
    /// never issued.
    #[tokio::test]
    async fn the_session_token_opens_the_door_directly() {
        use tower::ServiceExt as _;

        let auth = Arc::new(auth(&["owner"]));
        let door = Router::new()
            .route("/secret", axum::routing::get(|| async { "open" }))
            .layer(axum::middleware::from_fn_with_state(auth, guard));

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
    fn healthz_is_reachable_without_a_session() {
        assert!(is_public("/healthz", None));
        assert!(
            !is_public("/auth/token", None),
            "there is no token exchange to reach without a credential"
        );
        assert!(is_public("/terminal", Some("ticket=abc")));
        assert!(!is_public("/api/settings", None));
        assert!(!is_public("/terminal", Some("cols=80")));
    }
}
