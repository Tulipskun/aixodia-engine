//! Where the app finds this engine.
//!
//! A phone on the same Wi-Fi cannot guess `172.16.0.2:8787`, and the pairing
//! link the engine prints is only useful to whoever is standing at the
//! terminal. So the engine publishes the address, and the one-time pairing
//! code, into a repository variable on a repository the owner controls:
//! `AIXODIA_RENDEZVOUS` in [`repo`]. The app reads that variable with the
//! GitHub token it signed in with and dials the engine directly, on the LAN.
//!
//! The variable is not a secret channel and is not treated as one. It lives in
//! a private repository whose collaborators are exactly the people who may use
//! the engine, and the code in it expires in five minutes and is spent on the
//! first use. Publishing is best-effort: an engine with no `gh`, no network, or
//! a repository that refuses the write still pairs by hand, with the link the
//! operator copied.

use serde::Serialize;
use serde_json::json;

/// The repository variable the app reads. One name, one place.
pub const VAR_NAME: &str = "AIXODIA_RENDEZVOUS";

/// The repository the variable lives in, under whichever account publishes.
///
/// The repository is never a fixed one: every install publishes under its own
/// GitHub account, so two people who run this engine never meet in each
/// other's mailbox. The name is the only fixed part; the owner is the login the
/// launcher recorded, which is also the login the app signed in as.
pub const REPO_NAME: &str = "aixodia-pair";

/// What the app learns from the variable.
#[derive(Debug, Clone, Serialize)]
pub struct Rendezvous {
    /// The LAN address the engine answers on, e.g. `http://172.16.0.2:8787`.
    pub base: String,
    /// The engine's instance name, so a phone that remembers one machine can
    /// tell it from another.
    pub engine: String,
    /// The pairing path with its code, or empty when the engine published
    /// only its address.
    pub pair: String,
    /// Unix seconds after which `pair` is worthless.
    pub expires: i64,
    /// Unix seconds this row was written.
    pub updated_at: i64,
}

impl Rendezvous {
    /// The JSON the variable holds. A flat object so a hand-written value is
    /// still readable.
    pub fn to_json(&self) -> String {
        json!({
            "base": self.base,
            "engine": self.engine,
            "pair": self.pair,
            "expires": self.expires,
            "updated_at": self.updated_at,
        })
        .to_string()
    }
}

/// The repository this install publishes to: `aixodia-pair` under the owner.
///
/// The owner is the GitHub login `aixodia start` recorded, read without a
/// network call. `AIXODIA_PAIR_REPO` still overrides the whole `owner/name`
/// for an install that wants one repository shared by several machines.
pub fn repo() -> Result<String, String> {
    if let Ok(value) = std::env::var("AIXODIA_PAIR_REPO") {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Ok(value);
        }
    }
    match crate::host::owner_login() {
        Some(login) => Ok(format!("{login}/{REPO_NAME}")),
        None => Err(
            "no owner is recorded, so there is nobody to publish to; run 'aixodia start' \
             with gh signed in"
                .into(),
        ),
    }
}

/// Creates `aixodia-pair` as a private repository when it does not exist yet.
///
/// Every install does this once, on first publish. A repository that already
/// exists answers `422`, which is the success of "the namespace is ready".
/// Private is the point: the variable is readable by anyone with a token on
/// the repository, and the collaborators of this repository are exactly the
/// people who may use this engine.
fn ensure_repository(
    agent: &reqwest::blocking::Client,
    token: &str,
    repo: &str,
) -> Result<(), String> {
    let response = agent
        .post("https://api.github.com/user/repos")
        .header("User-Agent", "aixodia-engine")
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .json(&json!({
            "name": repo.rsplit('/').next().unwrap_or(REPO_NAME),
            "private": true,
            "description": "AIxodia rendezvous: where an app finds its engine (no source)",
            "auto_init": true,
        }))
        .send()
        .map_err(|err| format!("cannot reach GitHub: {err}"))?;
    match response.status().as_u16() {
        201 | 422 => Ok(()),
        status => Err(format!(
            "GitHub refused to create {repo} ({status}): {}",
            response.text().unwrap_or_default()
        )),
    }
}

/// The token to publish with: the one `gh` already holds. `aixodia start`
/// required a `gh` login to record the owner, so this is normally present.
pub fn token() -> Option<String> {
    let output = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!token.is_empty()).then_some(token)
}

/// Writes the rendezvous into the repository variable.
///
/// GitHub answers `201` for a create and `204` for an update; the variable is
/// created once and then updated, so both are success. Everything else is
/// reported as text for the operator, never retried: a wrong token or a wrong
/// repository is not fixed by asking again.
pub fn publish(rendezvous: &Rendezvous) -> Result<(), String> {
    let Some(token) = token() else {
        return Err("gh is not signed in, so the app cannot be told where this engine is".into());
    };
    let repo = repo()?;
    let payload = rendezvous.to_json();
    let url = format!("https://api.github.com/repos/{repo}/actions/variables/{VAR_NAME}");
    let agent = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|err| format!("cannot build the GitHub client: {err}"))?;

    // A clear of the one-time code only: the address stays, because the app
    // still needs somewhere to dial after the code has been spent.
    let patch = agent
        .patch(&url)
        .header("User-Agent", "aixodia-engine")
        .bearer_auth(&token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .json(&json!({"name": VAR_NAME, "value": payload}))
        .send()
        .map_err(|err| format!("cannot reach GitHub: {err}"))?;

    match patch.status().as_u16() {
        204 => Ok(()),
        // Either the variable does not exist yet (no row) or the repository has
        // never been created (a fresh account). Both are first-run states: make
        // the namespace, then the variable.
        404 | 403 => {
            if repo_is_missing(&agent, &token, &repo)? {
                ensure_repository(&agent, &token, &repo)?;
            }
            create(&agent, &token, &repo, &payload)
        }
        status => Err(format!(
            "GitHub refused the update ({status}): {}",
            patch.text().unwrap_or_default()
        )),
    }
}

/// True when the repository itself is absent, rather than only its variable.
fn repo_is_missing(
    agent: &reqwest::blocking::Client,
    token: &str,
    repo: &str,
) -> Result<bool, String> {
    let response = agent
        .get(format!("https://api.github.com/repos/{repo}"))
        .header("User-Agent", "aixodia-engine")
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .map_err(|err| format!("cannot reach GitHub: {err}"))?;
    match response.status().as_u16() {
        200 => Ok(false),
        404 => Ok(true),
        status => Err(format!(
            "GitHub refused to look up {repo} ({status}): {}",
            response.text().unwrap_or_default()
        )),
    }
}

/// The first publish of a fresh repository: the variable does not exist yet,
/// so the update answers 404 and a create is what is wanted.
fn create(
    agent: &reqwest::blocking::Client,
    token: &str,
    repo: &str,
    payload: &str,
) -> Result<(), String> {
    let url = format!("https://api.github.com/repos/{repo}/actions/variables");
    let response = agent
        .post(&url)
        .header("User-Agent", "aixodia-engine")
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .json(&json!({"name": VAR_NAME, "value": payload}))
        .send()
        .map_err(|err| format!("cannot reach GitHub: {err}"))?;
    match response.status().as_u16() {
        201 => Ok(()),
        status => Err(format!(
            "GitHub refused the create ({status}): {}",
            response.text().unwrap_or_default()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_payload_names_the_address_and_the_code() {
        let rendezvous = Rendezvous {
            base: "http://172.16.0.2:8787".into(),
            engine: "m-63887f74".into(),
            pair: "/auth/connect?code=abc".into(),
            expires: 100,
            updated_at: 50,
        };
        let json: serde_json::Value = serde_json::from_str(&rendezvous.to_json()).unwrap();
        assert_eq!(json["base"], "http://172.16.0.2:8787");
        assert_eq!(json["pair"], "/auth/connect?code=abc");
        assert_eq!(json["expires"], 100);
        assert_eq!(json["updated_at"], 50);
    }

    /// The repository is found under the account that signed in, so two people
    /// running this engine never publish into one another's namespace.
    #[test]
    fn the_repository_belongs_to_whoever_signed_in() {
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
