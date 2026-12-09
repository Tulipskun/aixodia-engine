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

/// The repository the variable lives in, unless `AIXODIA_PAIR_REPO` names
/// another. Deliberately not the source repository: the rendezvous is a
/// per-install announcement, not a thing to commit beside the code.
pub const DEFAULT_REPO: &str = "Tulipskun/aixodia-pair";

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

/// The repository this install publishes to.
pub fn repo() -> String {
    std::env::var("AIXODIA_PAIR_REPO")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_REPO.to_string())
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
    let repo = repo();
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
        404 => create(&agent, &token, &repo, &payload),
        status => Err(format!(
            "GitHub refused the update ({status}): {}",
            patch.text().unwrap_or_default()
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

    #[test]
    fn the_repository_is_the_dedicated_one_unless_overridden() {
        std::env::remove_var("AIXODIA_PAIR_REPO");
        assert_eq!(repo(), DEFAULT_REPO);
        std::env::set_var("AIXODIA_PAIR_REPO", "someone/elsewhere");
        assert_eq!(repo(), "someone/elsewhere");
        std::env::set_var("AIXODIA_PAIR_REPO", "  ");
        assert_eq!(repo(), DEFAULT_REPO);
        std::env::remove_var("AIXODIA_PAIR_REPO");
    }
}
