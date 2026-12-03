//! Model discovery: what each configured provider offers.
//!
//! Port of the Go `io/gateway/models.go`.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use aixodia_config::Provider as ConfigProvider;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use crate::gateway::{write_error, write_json, CachedModels, Gateway};

pub const MODEL_CACHE_TTL: Duration = Duration::from_secs(60);

/// One shared client, like the Go package's `provider.HTTP`.
pub(crate) fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| aixodia_net::client_builder().build().expect("http client"))
}

#[derive(Debug, Default, Deserialize)]
pub struct ModelsQuery {
    #[serde(default)]
    provider: Option<String>,
}

pub async fn list_models(
    State(g): State<std::sync::Arc<Gateway>>,
    Query(query): Query<ModelsQuery>,
) -> Response {
    let only = query.provider.unwrap_or_default().trim().to_string();
    let providers = aixodia_config::get_providers();

    let filtered: Vec<ConfigProvider> = providers
        .into_iter()
        .filter(|provider| only.is_empty() || provider.name.eq_ignore_ascii_case(&only))
        .collect();
    if !only.is_empty() && filtered.is_empty() {
        return write_error(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("unknown provider {only:?}"),
        );
    }

    let fetched = futures_util::future::join_all(filtered.iter().cloned().map(|cfg| {
        let gateway = g.clone();
        async move {
            let ids = gateway.provider_models(&cfg).await;
            (cfg, ids)
        }
    }))
    .await;

    let mut models: Vec<(String, String)> = Vec::new();
    let mut failed: BTreeMap<String, String> = BTreeMap::new();
    for (cfg, result) in fetched {
        match result {
            Ok(ids) => {
                for id in ids {
                    models.push((cfg.name.clone(), id));
                }
            }
            Err(err) => {
                // Which client we claimed is part of the evidence: the edge
                // refuses a client it does not serve, and the identity is the one
                // thing that differs between attempts that fail the same way.
                let identity = if aixodia_provider::openai::is_agentrouter(&cfg.api_url) {
                    aixodia_provider::openai::agentrouter_ua(Some(&cfg.user_agent))
                } else {
                    aixodia_provider::USER_AGENT.to_string()
                };
                tracing::warn!(
                    provider = %cfg.name,
                    endpoint = %cfg.api_url,
                    user_agent = %identity,
                    "gateway: model list failed: {err}"
                );
                failed.insert(cfg.name.clone(), err.to_string());
            }
        }
    }
    models.sort();

    let list: Vec<serde_json::Value> = models
        .into_iter()
        .map(|(provider, id)| json!({"id": id, "provider": provider}))
        .collect();
    let mut payload = json!({"models": list});
    if !failed.is_empty() {
        payload["errors"] = serde_json::to_value(failed).unwrap_or_else(|_| json!({}));
    }
    write_json(StatusCode::OK, payload)
}

impl Gateway {
    pub(crate) async fn provider_models(
        &self,
        cfg: &ConfigProvider,
    ) -> anyhow::Result<Vec<String>> {
        {
            let cache = self.model_list.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.get(&cfg.name) {
                if cached.fetched.elapsed() < MODEL_CACHE_TTL {
                    return Ok(cached.ids.clone());
                }
            }
        }

        let ids = fetch_models(cfg).await?;

        self.model_list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                cfg.name.clone(),
                CachedModels {
                    fetched: Instant::now(),
                    ids: ids.clone(),
                },
            );
        Ok(ids)
    }
}

pub async fn fetch_models(cfg: &ConfigProvider) -> anyhow::Result<Vec<String>> {
    // Non-login mode: a provider with no keys is asked unauthenticated, which is
    // how a keyless free tier or a local server is reached. A provider that does
    // need a key answers 401 and that is reported as its own error.
    let endpoint = models_endpoint(cfg)?;

    // Headers are built in one map first: reqwest appends what `header()`
    // passes, so setting User-Agent twice would put two values on the wire and
    // the edge would read the engine's own name instead of the client's.
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("Accept", "application/json".parse()?);
    headers.insert("User-Agent", aixodia_provider::USER_AGENT.parse()?);
    if let Some(key) = cfg.keys.first() {
        headers.insert("Authorization", format!("Bearer {key}").parse()?);
    }
    // Listing models goes through the same edge as a chat, so it needs the same
    // client fingerprint or AgentRouter refuses it as an unknown client.
    if aixodia_provider::openai::is_agentrouter(&endpoint) {
        for (name, value) in aixodia_provider::openai::agentrouter_headers(Some(&cfg.user_agent)) {
            headers.insert(name.parse::<reqwest::header::HeaderName>()?, value.parse()?);
        }
    }

    let request = http_client()
        .get(&endpoint)
        .timeout(Duration::from_secs(15))
        .headers(headers);

    let response = request.send().await?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let body = response.bytes().await?;
    if !status.is_success() {
        return Err(aixodia_provider::APIError::new(
            status.as_u16(),
            aixodia_provider::error_message(&body),
        )
        .into_anyhow());
    }

    // A provider behind a bot check answers 200 with a page instead of a
    // catalogue, and that is not an "unexpected payload" — it is a wall, and it
    // has a name. Measured: AgentRouter answers text/html, an Aliyun WAF
    // challenge, for both /v1/models and /v1/chat/completions from this host.
    if let Some(wall) = not_a_catalogue(&content_type, &body) {
        return Err(anyhow::anyhow!(
            "{} answered {wall} from {endpoint}",
            cfg.name
        ));
    }

    parse_models(&body).map_err(|err| {
        // The parse error alone does not say what arrived; the first of the body
        // does, and it is worth the line.
        anyhow::anyhow!("{}: {err} ({})", cfg.name, opening(&body))
    })
}

/// What a provider answered that is not a model list, or None when it is one.
///
/// A JSON content type settles it without reading the body, and a body that opens
/// with `{` or `[` is read as JSON whatever the header said — a provider that
/// mislabels its own catalogue is still a catalogue.
fn not_a_catalogue(content_type: &str, body: &[u8]) -> Option<String> {
    let body_text = String::from_utf8_lossy(body);
    let trimmed = body_text.trim_start();
    let looks_like_json = trimmed.starts_with('{') || trimmed.starts_with('[');
    if looks_like_json {
        return None;
    }
    if content_type.contains("json") && trimmed.is_empty() {
        return None;
    }
    let what = if content_type.is_empty() {
        "a page".to_string()
    } else {
        content_type.to_string()
    };
    // The wall names itself: the challenge page carries its vendor's marker.
    if body_text.contains("aliyun_waf") {
        Some(format!(
            "{what}, a bot check (Aliyun WAF), not a model list"
        ))
    } else if body_text.contains("cf-chl") || body_text.contains("challenge-platform") {
        Some(format!(
            "{what}, a bot check (Cloudflare), not a model list"
        ))
    } else {
        Some(format!("{what}, not a model list"))
    }
}

/// The first of a body, on one line, short enough for a message.
fn opening(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let cut: String = line.chars().take(120).collect();
    cut
}

/// Reads a catalog in either shape: the OpenAI envelope (`{"data": [...]}`) or a
/// bare array. A bare entry may name the model `id` (OpenAI) or `name`
/// (Pollinations), so both are accepted.
fn parse_models(body: &[u8]) -> anyhow::Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Item {
        #[serde(default)]
        id: String,
        #[serde(default)]
        name: String,
    }
    impl Item {
        fn into_id(self) -> String {
            if self.id.is_empty() {
                self.name
            } else {
                self.id
            }
        }
    }
    #[derive(Deserialize)]
    struct Parsed {
        #[serde(default)]
        data: Vec<Item>,
    }

    let unexpected = || anyhow::anyhow!("provider returned an unexpected /models payload");
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|_| unexpected())?;
    let items: Vec<Item> = match value {
        serde_json::Value::Array(_) => serde_json::from_value(value).map_err(|_| unexpected())?,
        serde_json::Value::Object(_) => {
            serde_json::from_value::<Parsed>(value)
                .map_err(|_| unexpected())?
                .data
        }
        _ => return Err(unexpected()),
    };

    Ok(items
        .into_iter()
        .map(Item::into_id)
        .filter(|id| !id.is_empty())
        .collect())
}

/// The catalog URL for a provider: `models_url` when it says the catalog is
/// somewhere other than the chat base.
fn models_endpoint(cfg: &ConfigProvider) -> anyhow::Result<String> {
    let base = if cfg.models_url.trim().is_empty() {
        &cfg.api_url
    } else {
        &cfg.models_url
    };
    // AgentRouter's bare host answers its captcha page instead of a catalogue;
    // the API host is where the list actually lives.
    let base = aixodia_provider::openai::agentrouter_api_url(base);
    aixodia_provider::endpoint(&base, "/v1/models", "/models")
}

#[cfg(test)]
mod tests {
    use super::{models_endpoint, not_a_catalogue, parse_models};
    use aixodia_config::Provider as ConfigProvider;

    #[test]
    fn catalog_falls_back_to_the_chat_base() {
        let cfg = ConfigProvider {
            api_url: "https://alpha.test/v1".to_string(),
            ..ConfigProvider::default()
        };
        assert_eq!(
            models_endpoint(&cfg).unwrap(),
            "https://alpha.test/v1/models"
        );
    }

    #[test]
    fn catalog_uses_models_url_when_given() {
        // Zen's shape: chat under …/openai/v1, catalog under …/v1.
        let cfg = ConfigProvider {
            api_url: "https://opencode.ai/inference/openai/v1".to_string(),
            models_url: "https://opencode.ai/inference/v1".to_string(),
            ..ConfigProvider::default()
        };
        assert_eq!(
            models_endpoint(&cfg).unwrap(),
            "https://opencode.ai/inference/v1/models"
        );
    }

    /// The address the integration guides print answers a captcha page, so the
    /// catalogue is asked for on the host AgentRouter documents.
    #[test]
    fn catalog_asks_agentrouter_on_the_api_host() {
        let cfg = ConfigProvider {
            api_url: "https://agentrouter.org/v1".to_string(),
            ..ConfigProvider::default()
        };
        assert_eq!(
            models_endpoint(&cfg).unwrap(),
            "https://co.agentrouter.org/v1/models"
        );
    }

    #[test]
    fn catalog_accepts_the_openai_envelope() {
        let ids = parse_models(br#"{"data":[{"id":"m1"},{"id":"m2"}]}"#).unwrap();
        assert_eq!(ids, vec!["m1".to_string(), "m2".to_string()]);
    }

    #[test]
    fn catalog_accepts_a_bare_array_named_like_pollinations() {
        let ids = parse_models(br#"[{"name":"openai-fast"},{"id":"m2"}]"#).unwrap();
        assert_eq!(ids, vec!["openai-fast".to_string(), "m2".to_string()]);
    }

    #[test]
    fn catalog_rejects_an_unexpected_payload() {
        assert!(parse_models(b"\"nope\"").is_err());
    }

    /// The disease this answers: a wall answers 200, so a client that only reads
    /// the status calls the page a payload and says nothing a reader can act on.
    #[test]
    fn a_wall_is_named_as_a_wall() {
        let wall = br#"<!doctype html><meta name="aliyun_waf_aa" content="x"><title></title>"#;
        let named = not_a_catalogue("text/html; charset=utf-8", wall).unwrap();
        assert!(named.contains("text/html"), "{named}");
        assert!(named.contains("Aliyun WAF"), "{named}");
        assert!(named.contains("not a model list"), "{named}");
    }

    #[test]
    fn a_catalogue_is_not_a_wall() {
        assert_eq!(
            not_a_catalogue("application/json", br#"{"data":[{"id":"m1"}]}"#),
            None
        );
        // A mislabelled catalogue is still a catalogue: the body decides.
        assert_eq!(not_a_catalogue("text/plain", br#"[{"id":"m1"}]"#), None);
        // And an empty body with a JSON type is a parse problem, not a wall.
        assert_eq!(not_a_catalogue("application/json", b""), None);
    }
}
