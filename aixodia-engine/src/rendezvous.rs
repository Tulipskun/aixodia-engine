//! Where the app finds this engine.
//!
//! A phone on the same Wi-Fi cannot guess `172.16.0.2:8787`, so the engine
//! announces itself where the same GitHub account can read it: the
//! `AIXODIA_RENDEZVOUS` variable of `<owner>/aixodia-pair`, a private
//! repository under the account `aixodia start` recorded. The app signs in with
//! GitHub, asks who it is, and reads that account's announcement.
//!
//! There is no repository in the source tree and no fixed owner: every install
//! publishes into its own account's namespace, so two people running this never
//! see one another's engine. The `gh` CLI creates the private repository when
//! needed and checks the pointer before writing. A running engine checks at
//! boot and when the gateway changes, and `aixodia publish` checks on demand.
//!
//! Only the address and engine name are published. Publishing is best-effort:
//! the browser link printed by the launcher works independently of GitHub.

use std::fs::OpenOptions;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{gateway, host};

/// The repository variable the app reads. One name, one place.
pub const VAR_NAME: &str = "AIXODIA_RENDEZVOUS";

/// The repository name, under whichever account publishes.
pub const REPO_NAME: &str = "aixodia-pair";

/// One engine's entry in the published list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rendezvous {
    /// The LAN or tunnel address the engine answers on.
    base: String,
    /// The engine's instance name, so a phone that remembers one machine can
    /// tell it from another.
    engine: String,
}

/// Everything the variable holds: every engine that ever published, one entry
/// each, plus the one session token all of them share. Several machines under
/// one account share the single variable, so a publish is a
/// read-modify-write that keeps the other entries and replaces only its own
/// — writing just itself would make the last machine to boot the only one a
/// phone can find. The token works the same way: an announced token is
/// adopted as-is, and a new one is only minted (by the guard's slot) when
/// the announcement has none yet, so the fleet converges on one credential
/// the phone can present to any of its engines.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RendezvousSet {
    engines: Vec<Rendezvous>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    session_token: String,
}

/// The entries a stored value describes. The old single-pointer shape parses
/// as a one-engine list, so a fleet mid-upgrade migrates instead of losing
/// the machines that have not updated yet; anything unparseable is no entries.
fn parse_entries(raw: &str) -> Vec<Rendezvous> {
    if let Ok(set) = serde_json::from_str::<RendezvousSet>(raw) {
        return set.engines;
    }
    serde_json::from_str::<Rendezvous>(raw)
        .map(|single| vec![single])
        .unwrap_or_default()
}

/// The shared session token a stored value carries, if it has one yet.
fn parse_session_token(raw: &str) -> Option<String> {
    let set: RendezvousSet = serde_json::from_str(raw).ok()?;
    (!set.session_token.is_empty()).then_some(set.session_token)
}

/// The set to store for one engine's publish: everyone else's entries kept,
/// this machine's entry replaced by name, ordered by name so an unchanged
/// fleet compares equal and publishes write nothing.
fn merged(current: Option<&str>, own: Rendezvous) -> RendezvousSet {
    let mut engines: Vec<Rendezvous> = current.map(parse_entries).unwrap_or_default();
    engines.retain(|entry| entry.engine != own.engine);
    engines.push(own);
    engines.sort_by(|a, b| a.engine.cmp(&b.engine));
    RendezvousSet {
        engines,
        session_token: String::new(),
    }
}

pub struct Publication {
    pub repo: String,
    pub changed: bool,
}

/// The repository this install publishes to: `aixodia-pair` under the owner.
///
/// The owner is the GitHub login `aixodia start` recorded, read without a
/// network call. `AIXODIA_PAIR_REPO` still overrides the whole `owner/name`
/// for an install that wants one repository shared by several machines.
fn repo() -> Result<String, String> {
    if let Ok(value) = std::env::var("AIXODIA_PAIR_REPO") {
        let value = value.trim().to_string();
        if !value.is_empty() {
            let valid = value.split_once('/').is_some_and(|(owner, name)| {
                let segment = |s: &str| {
                    !s.is_empty()
                        && s != "."
                        && s != ".."
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                };
                segment(owner) && segment(name) && !name.contains('/')
            });
            if !valid {
                return Err(format!(
                    "AIXODIA_PAIR_REPO '{value}' is not an owner/name pair"
                ));
            }
            return Ok(value);
        }
    }
    match host::owner_login() {
        Some(login) => Ok(format!("{login}/{REPO_NAME}")),
        None => Err(
            "no owner is recorded, so there is nobody to publish to; run 'aixodia start' \
             with gh signed in"
                .into(),
        ),
    }
}

/// Checks the repository first rather than attempting a create on every publish.
fn ensure_repository(repo: &str) -> Result<(), String> {
    let endpoint = format!("repos/{repo}");
    let private = match gh_get(&endpoint, ".private")? {
        Some(private) => Some(private),
        None => match gh(&[
            "repo",
            "create",
            repo,
            "--private",
            "--description",
            "AIxodia rendezvous: where an app finds its engine (no source)",
        ]) {
            Ok(_) => return Ok(()),
            // Another engine can create the repository between the GET and
            // the create. Check that the repository we can see is private.
            Err(err) if err.contains("already exists") => gh_get(&endpoint, ".private")?,
            Err(err) => return Err(err),
        },
    };
    match private.as_deref() {
        Some("true") => Ok(()),
        Some("false") => Err(format!(
            "{repo} must be private to publish the engine address"
        )),
        _ => Err(format!("cannot verify that {repo} is private")),
    }
}

fn gh_get(endpoint: &str, field: &str) -> Result<Option<String>, String> {
    match gh(&["api", endpoint, "--jq", field]) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.ends_with("(HTTP 404)") => Ok(None),
        Err(err) => Err(err),
    }
}

/// Runs `gh` with the given arguments and returns its stdout, or its stderr as
/// the error. One place, so a missing CLI is one message everywhere.
fn gh(args: &[&str]) -> Result<String, String> {
    // A hung gh must not wedge publish (and its flock) forever: bound the
    // call with coreutils `timeout` when it is around.
    let mut command = std::process::Command::new("gh");
    if ["/usr/bin/timeout", "/bin/timeout"]
        .iter()
        .any(|path| std::path::Path::new(path).exists())
    {
        command = std::process::Command::new("timeout");
        command.args(["60", "gh"]);
    }
    let output = command
        .args(args)
        .env("GH_HOST", "github.com")
        .output()
        .map_err(|err| format!("cannot run gh: {err}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if message.is_empty() {
            format!("gh {} exited with {}", args.join(" "), output.status)
        } else {
            message
        })
    }
}

/// Checks GitHub once and writes the pointer if it is missing or different.
///
/// `tokens` is the guard's shared session-token slot: an announced token
/// is adopted into it (and persisted) so every engine of the account
/// converges on the one credential the phone presents, and when the
/// announcement has none yet, the slot's own token is the one published.
pub fn publish(
    engine: &str,
    tunnel_base: impl FnOnce() -> Option<String>,
    tokens: &std::sync::Arc<std::sync::Mutex<String>>,
) -> Result<Publication, String> {
    let repo = repo()?;
    // A manual publish and the running keeper share this state directory.
    // Serialize the read and write, and sample the address only after we get
    // the lock, so simultaneous starts do not publish the same pointer twice.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(aixodia_state::path("rendezvous.lock"))
        .map_err(|err| format!("cannot open rendezvous lock: {err}"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!(
            "cannot lock rendezvous: {}",
            std::io::Error::last_os_error()
        ));
    }
    let base = tunnel_base()
        .or_else(|| host::lan_base(host::PORT))
        .ok_or("this machine has no LAN address and no tunnel is up")?;
    let own = Rendezvous {
        base,
        engine: engine.to_string(),
    };
    ensure_repository(&repo)?;
    let endpoint = format!("repos/{repo}/actions/variables/{VAR_NAME}");
    let current = gh_get(&endpoint, ".value")?;
    let announced = current.as_deref().and_then(parse_session_token);
    let token = match &announced {
        Some(token) => {
            if let Err(err) = crate::auth::store_session_token(token) {
                tracing::warn!("rendezvous: cannot persist the session token: {err}");
            }
            let mut held = tokens.lock().unwrap_or_else(|e| e.into_inner());
            *held = token.clone();
            drop(held);
            token.clone()
        }
        None => {
            let held = tokens.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if held.is_empty() {
                // Never publish an empty token: skip_serializing_if would
                // silently strip the shared credential from the announcement.
                return Err("no session token to publish".to_string());
            }
            held
        }
    };
    let mut set = merged(current.as_deref(), own);
    set.session_token = token.clone();
    if current.as_deref().is_some_and(|raw| {
        parse_entries(raw) == set.engines
            && parse_session_token(raw).as_deref() == Some(token.as_str())
    }) {
        return Ok(Publication {
            repo,
            changed: false,
        });
    }

    let value = serde_json::to_string(&set).map_err(|err| err.to_string())?;
    if current.is_some() {
        // The GET already told us the variable exists. PATCH directly instead
        // of letting `gh variable set` attempt a create that would get a 409.
        gh(&[
            "api",
            &endpoint,
            "--method",
            "PATCH",
            "-f",
            &format!("value={value}"),
        ])?;
    } else {
        gh(&[
            "variable", "set", VAR_NAME, "--repo", &repo, "--body", &value,
        ])?;
    }
    Ok(Publication {
        repo,
        changed: true,
    })
}

/// Publishes once at boot, then wakes only when the gateway reports an address.
pub async fn watch_gateway(
    mut address: watch::Receiver<gateway::Address>,
    engine: String,
    tokens: std::sync::Arc<std::sync::Mutex<String>>,
    cancel: CancellationToken,
) {
    while !cancel.is_cancelled() {
        // Mark the current version seen. If the address changes during the
        // GitHub call, the watch receiver wakes immediately for the new one.
        drop(address.borrow_and_update());
        let latest = address.clone();
        let engine = engine.clone();
        let tokens = tokens.clone();
        let publish = tokio::task::spawn_blocking(move || {
            publish(
                &engine,
                || match &*latest.borrow() {
                    gateway::Address::Tunnel(url) => Some(url.clone()),
                    gateway::Address::Lan | gateway::Address::Starting => None,
                },
                &tokens,
            )
        });
        match publish.await {
            Ok(Ok(result)) if result.changed => {
                tracing::info!(repo = %result.repo, "rendezvous: engine address published");
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => tracing::warn!("rendezvous: {err}"),
            Err(err) => tracing::warn!("rendezvous: {err}"),
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            changed = address.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(base: &str, engine: &str) -> Rendezvous {
        Rendezvous {
            base: base.into(),
            engine: engine.into(),
        }
    }

    #[test]
    fn the_published_value_lists_every_engine() {
        let set = RendezvousSet {
            engines: vec![entry("http://172.16.0.2:8787", "m-63887f74")],
            session_token: String::new(),
        };
        assert_eq!(
            serde_json::to_value(&set).unwrap(),
            serde_json::json!({"engines": [{"base": "http://172.16.0.2:8787", "engine": "m-63887f74"}]})
        );
    }

    #[test]
    fn publishing_keeps_other_engines_and_replaces_its_own() {
        let current = r#"{"engines":[{"base":"http://172.16.0.2:8787","engine":"m-aaaa"},{"base":"http://172.16.0.3:8787","engine":"m-bbbb"}]}"#;
        assert_eq!(
            merged(Some(current), entry("http://172.16.0.9:8787", "m-bbbb")).engines,
            vec![
                entry("http://172.16.0.2:8787", "m-aaaa"),
                entry("http://172.16.0.9:8787", "m-bbbb"),
            ]
        );
        assert_eq!(
            merged(Some(current), entry("http://172.16.0.4:8787", "m-cccc")).engines,
            vec![
                entry("http://172.16.0.2:8787", "m-aaaa"),
                entry("http://172.16.0.3:8787", "m-bbbb"),
                entry("http://172.16.0.4:8787", "m-cccc"),
            ]
        );
    }

    #[test]
    fn a_legacy_single_pointer_migrates_into_the_list() {
        let legacy = r#"{"base":"http://172.16.0.2:8787","engine":"m-aaaa"}"#;
        assert_eq!(
            parse_entries(legacy),
            vec![entry("http://172.16.0.2:8787", "m-aaaa")]
        );
        assert_eq!(
            merged(Some(legacy), entry("http://172.16.0.3:8787", "m-bbbb")).engines,
            vec![
                entry("http://172.16.0.2:8787", "m-aaaa"),
                entry("http://172.16.0.3:8787", "m-bbbb"),
            ]
        );
        assert_eq!(parse_entries("not json"), Vec::<Rendezvous>::new());
        // The shared token reads back out of a set value, and stays absent
        // (rather than erroring) in legacy shapes that predate it.
        assert_eq!(
            parse_session_token(r#"{"engines":[],"session_token":"shared-secret"}"#).as_deref(),
            Some("shared-secret")
        );
        assert_eq!(parse_session_token(legacy), None);
        assert_eq!(parse_session_token("not json"), None);
        assert_eq!(
            merged(None, entry("http://172.16.0.3:8787", "m-bbbb"))
                .engines
                .len(),
            1
        );
    }

    /// The repository is found under the account that signed in, so two people
    /// running this engine never publish into one another's namespace.
    #[test]
    fn the_repository_belongs_to_whoever_signed_in() {
        let _env = crate::env_guard();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("AIXODIA_STATE_DIR", dir.path());
        std::env::remove_var("AIXODIA_PAIR_REPO");
        std::fs::write(
            dir.path().join("owner.json"),
            r#"{"login":"alice","allowed":""}"#,
        )
        .unwrap();
        assert_eq!(repo().unwrap(), "alice/aixodia-pair");

        std::fs::write(
            dir.path().join("owner.json"),
            r#"{"login":"bob","allowed":""}"#,
        )
        .unwrap();
        assert_eq!(repo().unwrap(), "bob/aixodia-pair");

        // Nobody recorded means nowhere to publish, which is a report to the
        // operator rather than a fallback into somebody else's repository.
        std::fs::write(dir.path().join("owner.json"), "{}").unwrap();
        assert!(repo().is_err());

        // An explicit repository still wins, for a machine shared by a team.
        std::env::set_var("AIXODIA_PAIR_REPO", "team/poby");
        assert_eq!(repo().unwrap(), "team/poby");
        std::env::remove_var("AIXODIA_PAIR_REPO");
        std::env::remove_var("AIXODIA_STATE_DIR");
    }
}
