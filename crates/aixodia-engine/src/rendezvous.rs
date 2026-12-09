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
//! see one another's engine. `aixodia start` creates the repository and sets the
//! variable with the `gh` CLI it already required; the `gh` token, the request
//! and its retries are the CLI's business, not this process's.
//!
//! The variable is not a secret channel and is not treated as one. It lives in a
//! private repository whose collaborators are exactly the people who may use the
//! engine, and the pairing code in it expires in five minutes and is spent on
//! the first use. Publishing is best-effort: an engine with no `gh`, no network,
//! or a repository that refuses the write still pairs by hand with the link the
//! launcher printed.

use serde::Serialize;
use serde_json::json;

/// The repository variable the app reads. One name, one place.
pub const VAR_NAME: &str = "AIXODIA_RENDEZVOUS";

/// The repository name, under whichever account publishes.
pub const REPO_NAME: &str = "aixodia-pair";

/// What the app learns from the variable.
#[derive(Debug, Clone, Serialize)]
pub struct Rendezvous {
    /// The LAN address the engine answers on, e.g. `http://172.16.0.2:8787`.
    pub base: String,
    /// The engine's instance name, so a phone that remembers one machine can
    /// tell it from another.
    pub engine: String,
    /// The pairing path with its code, or empty when no live code exists.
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
/// A repository that already exists makes `gh repo create` fail with "Name
/// already exists", which is the success of "the namespace is ready". Private is
/// the point: the variable is readable by anyone with a token on the repository,
/// and the collaborators of this repository are exactly the people who may use
/// this engine.
fn ensure_repository(repo: &str) -> Result<(), String> {
    match gh(&[
        "repo",
        "create",
        repo,
        "--private",
        "--description",
        "AIxodia rendezvous: where an app finds its engine (no source)",
    ]) {
        Ok(_) => Ok(()),
        Err(err) if err.contains("already exists") => Ok(()),
        Err(err) => Err(err),
    }
}

/// Runs `gh` with the given arguments and returns its stdout, or its stderr as
/// the error. One place, so a missing CLI is one message everywhere.
fn gh(args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("gh")
        .args(args)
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

/// Writes the rendezvous into the repository variable.
///
/// This is called by `aixodia start` once the engine is up: the browser the
/// launcher would have told to run `aixodia pair` is not there, and a phone
/// signed in with the same account is. The repository is created on the first
/// publish and the variable is set over it every time — `gh variable set`
/// creates a variable that is absent and replaces one that is present, which is
/// the whole of the publish policy.
pub fn publish(rendezvous: &Rendezvous) -> Result<(), String> {
    let repo = repo()?;
    ensure_repository(&repo)?;
    gh(&[
        "variable",
        "set",
        VAR_NAME,
        "--repo",
        &repo,
        "--body",
        &rendezvous.to_json(),
    ])
    .map(|_| ())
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
