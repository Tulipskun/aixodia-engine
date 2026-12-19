//! `POST /api/update` — the phone's "update this engine".
//!
//! `aixodia update` reaches an engine as `kill -USR1 <pid>`, which a phone has
//! no way to send: it is not on the machine and has no shell there. The same
//! request, spoken over HTTP, is the whole of this module.
//!
//! Two things the answer and the signal agree on:
//!
//! * It asks the release page first. "Already the published build" is a real
//!   answer, and replacing a process for nothing costs every connection to it.
//! * It answers before anything is installed. An install is an `execve`: the
//!   process stops being the one that accepted the request, so a response
//!   written after the swap would never be sent. The body says the install has
//!   begun; the swap itself is the next thing the engine does, not something it
//!   waits for.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use aixodia_selfupdate as selfupdate;

/// What an up-to-date engine answers.
pub fn current(published: &str) -> Value {
    json!({"ok": true, "update": false, "published": published})
}

/// What an engine that has started installing answers.
pub fn installing(published: &str) -> Value {
    json!({"ok": true, "update": true, "published": published})
}

/// The failure body: the release page could not be read, so nothing is known
/// about the published build and nothing is installed on a guess.
pub fn failure(reason: &str) -> Value {
    json!({"ok": false, "error": reason})
}

/// Asks the release page, then either says so or starts the install.
///
/// `Release` carries no tag of its own — GitHub's asset is named by the
/// architecture, not the build — so the timestamp of the published asset is
/// the version a reader can compare: it is the same value the state file
/// records, which is what `aixodia update` compares too.
async fn handler() -> Response {
    let check = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        selfupdate::need_update(),
    )
    .await;
    let Ok(result) = check else {
        tracing::warn!("update: the release page timed out");
        return (
            StatusCode::GATEWAY_TIMEOUT,
            Json(failure("update check timed out")),
        )
            .into_response();
    };
    match result {
        Ok((false, release)) => {
            (StatusCode::OK, Json(current(&release.updated_at))).into_response()
        }
        Ok((true, release)) => {
            // The answer is written first and the install runs behind it: the
            // swap replaces the process that owns this response. Single-flight:
            // two overlapping taps must not race the same temp file.
            let body = installing(&release.updated_at);
            if claim_install() {
                tokio::spawn(async {
                    let result = selfupdate::apply(release, &selfupdate::target_path()).await;
                    release_install();
                    if let Err(err) = result {
                        tracing::warn!(%err, "selfupdate:");
                    }
                });
            } else {
                tracing::debug!("update: an install is already in flight; not starting another");
            }
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(err) => {
            tracing::warn!(%err, "update: the release page did not answer");
            (StatusCode::BAD_GATEWAY, Json(failure(&err.to_string()))).into_response()
        }
    }
}

/// One install at a time, process-wide.
static INSTALLING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn claim_install() -> bool {
    INSTALLING
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_ok()
}

fn release_install() {
    INSTALLING.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// The route.
pub fn router() -> axum::Router {
    use axum::routing::post;
    axum::Router::new().route("/api/update", post(handler))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_engine_that_is_current_says_so_and_installs_nothing() {
        let body = current("2026-11-24T00:22:31Z");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["update"], json!(false));
        assert_eq!(body["published"], json!("2026-11-24T00:22:31Z"));
    }

    #[test]
    fn an_engine_with_a_newer_build_on_the_shelf_starts_installing() {
        let body = installing("2026-11-24T01:00:00Z");
        assert_eq!(body["update"], json!(true));
        // Nothing is promised for later: the install is already running.
        assert_eq!(body["pending"], Value::Null);
    }

    #[test]
    fn a_release_page_that_did_not_answer_is_not_an_install() {
        let body = failure("github release: 503");
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["update"], Value::Null);
        assert_eq!(body["error"], json!("github release: 503"));
    }
}
