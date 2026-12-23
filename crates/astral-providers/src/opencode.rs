use std::collections::BTreeMap;

use astral_core::config::Account;
use astral_core::types::{ModelInfo, ModelPricing};
use http::HeaderMap;
use serde_json::Value;

use crate::identity::{credential_scope, derive_request_ids, project_id};
use crate::shape::shape_open_code_body;
use crate::{PreparedChat, PreparedGet, ProviderError, Transport};

pub const V2_VERSION: &str = "2.5.1";
const V1_VERSION: &str = "1.19.3";
const V1_BUN: &str = "1.4.4";
const SDK_CHAT: &str = "4.0.23";
const SDK_ANTHROPIC: &str = "4.0.46";
pub const DEFAULT_BASE: &str = "https://opencode.ai/inference";

fn base_for(account: &Account, configured: &str) -> String {
    account
        .base_url
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(configured)
        .trim_end_matches('/')
        .to_string()
}

fn is_v1(base: &str) -> bool {
    url::Url::parse(base)
        .ok()
        .map(|url| url.path().trim_end_matches('/') == "/zen")
        .unwrap_or(false)
}

fn endpoint(base: &str, path: &str) -> String {
    if base.ends_with(path) {
        return base.to_string();
    }
    if is_v1(base) {
        return format!("{base}{path}");
    }
    if let Ok(url) = url::Url::parse(base) {
        let pathname = url.path().trim_end_matches('/');
        if pathname.ends_with("/inference") {
            return format!("{base}/openai{path}");
        }
        if pathname.contains("/v1") {
            return format!("{}{}", base.trim_end_matches("/v1"), path);
        }
    }
    format!("{base}{path}")
}

fn user_agent(v1: bool, protocol: &str) -> String {
    if !v1 {
        return format!("opencode/latest/{V2_VERSION}/cli");
    }
    let utils = if protocol == "anthropic" {
        SDK_ANTHROPIC
    } else {
        SDK_CHAT
    };
    format!("opencode/{V1_VERSION} ai-sdk/provider-utils/{utils} runtime/bun/{V1_BUN}")
}

fn auth(account: &Account) -> String {
    format!("Bearer {}", account.credential.expose())
}

pub fn build_headers(
    account: &Account,
    headers: &HeaderMap,
    body: &Value,
    base: &str,
) -> Vec<(String, String)> {
    let v1 = is_v1(base);
    let scope = credential_scope(account.credential.expose());
    let ids = derive_request_ids(headers, body, &scope);
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    out.insert("content-type".to_string(), "application/json".to_string());
    out.insert("accept".to_string(), "*/*".to_string());
    out.insert("User-Agent".to_string(), user_agent(v1, "chat"));
    out.insert("x-opencode-client".to_string(), "cli".to_string());
    out.insert("x-opencode-project".to_string(), project_id(&ids.project));
    let mut root = ids.session.clone();
    if !ids.parent_session.is_empty() {
        root = ids.parent_session.clone();
        out.insert("x-opencode-parent-session-id".to_string(), root.clone());
        out.insert("x-parent-session-id".to_string(), root.clone());
    }
    let child = if ids.child_session.is_empty() {
        ids.session.clone()
    } else {
        ids.child_session.clone()
    };
    if v1 {
        out.insert("x-opencode-session".to_string(), ids.session.clone());
        out.insert("x-opencode-session-id".to_string(), ids.session.clone());
        out.insert("x-opencode-request".to_string(), ids.message.clone());
    } else {
        out.insert("x-opencode-session-id".to_string(), child);
        out.insert("X-Session-Id".to_string(), root.clone());
        out.insert("x-session-affinity".to_string(), root.clone());
        out.insert("x-opencode-session".to_string(), root);
    }
    out.insert("authorization".to_string(), auth(account));
    out.into_iter().collect()
}

pub fn prepare_chat(
    account: &Account,
    configured_base: &str,
    headers: &HeaderMap,
    body: &Value,
    api: Option<&str>,
) -> Result<PreparedChat, ProviderError> {
    let base = base_for(account, configured_base);
    // the upstream expects the bare model id; a `opencode/` namespace is local only.
    let mut source = body.clone();
    let upstream_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(|model| model.strip_prefix("opencode/").unwrap_or(model).to_string())
        .unwrap_or_default();
    if let Some(object) = source.as_object_mut() {
        object.insert("model".to_string(), Value::String(upstream_model.clone()));
    }
    let shaped = shape_open_code_body(&source);
    // chat-native models take the shaped chat body straight to the chat endpoint;
    // responses models keep the translation layer. this is an internal routing
    // decision and is never surfaced to the client.
    let chat_native = api == Some("chat-completions");
    let (url, encoded, stream) = if chat_native {
        (
            endpoint(&base, "/v1/chat/completions"),
            crate::shape::encode_open_code_body(&shaped.body),
            crate::StreamKind::OpenAi,
        )
    } else {
        // the responses endpoint accepts a replayed assistant turn with tool calls; the chat endpoint rejects it.
        let responses = crate::shape::chat_to_responses(&shaped.body);
        (
            endpoint(&base, "/v1/responses"),
            responses.to_string(),
            crate::StreamKind::Responses,
        )
    };
    Ok(PreparedChat {
        url,
        headers: build_headers(account, headers, body, &base),
        body: encoded.into_bytes().into(),
        upstream_model,
        transport: Transport::Bridge,
        renames: shaped.renames,
        forced_stream: shaped.forced_stream,
        stream,
    })
}

pub fn prepare_models(
    account: &Account,
    configured_base: &str,
) -> Result<PreparedGet, ProviderError> {
    let base = base_for(account, configured_base);
    let v1 = is_v1(&base);
    let url = endpoint(&base, "/v1/models");
    let scope = credential_scope(account.credential.expose());
    let ids = derive_request_ids(&HeaderMap::new(), &Value::Null, &scope);
    let mut headers = vec![
        ("accept".to_string(), "*/*".to_string()),
        ("User-Agent".to_string(), user_agent(v1, "chat")),
        ("x-opencode-client".to_string(), "cli".to_string()),
        ("x-opencode-project".to_string(), project_id(&ids.project)),
        ("authorization".to_string(), auth(account)),
    ];
    if v1 {
        headers.push(("x-opencode-session".to_string(), ids.session.clone()));
        headers.push(("x-opencode-session-id".to_string(), ids.session));
    } else {
        headers.push((
            "x-opencode-session-id".to_string(),
            if ids.child_session.is_empty() {
                ids.session.clone()
            } else {
                ids.child_session
            },
        ));
        headers.push(("X-Session-Id".to_string(), ids.session.clone()));
        headers.push(("x-session-affinity".to_string(), ids.session.clone()));
        headers.push(("x-opencode-session".to_string(), ids.session));
    }
    Ok(PreparedGet {
        url,
        headers,
        transport: Transport::Bridge,
    })
}

pub fn parse_models(payload: &Value) -> Vec<ModelInfo> {
    let raw = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for item in raw {
        let id = match &item {
            Value::String(value) => value.clone(),
            _ => item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        // only chat-completions and responses models can be served through the chat
        // gateway; messages and non-language models never enter the catalog.
        let api = match model_api(&item) {
            Some(api) if api == "chat-completions" || api == "responses" => api,
            _ => continue,
        };
        let context = item
            .get("context_window")
            .or_else(|| item.get("limit").and_then(|value| value.get("context")))
            .or_else(|| item.get("max_input_tokens"))
            .and_then(Value::as_u64);
        let output = item
            .get("max_output_tokens")
            .or_else(|| item.get("limit").and_then(|value| value.get("output")))
            .and_then(Value::as_u64);
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();
        let input_price = text_price(&item, "input");
        let output_price = text_price(&item, "output");
        let zero =
            matches!((input_price, output_price), (Some(a), Some(b)) if a == 0.0 && b == 0.0);
        let free = item.get("free").and_then(Value::as_bool).unwrap_or(false)
            || zero
            || id
                .split(['-', '_', '.'])
                .any(|part| part.eq_ignore_ascii_case("free"))
            || name.to_ascii_lowercase().contains("free");
        out.push(ModelInfo {
            id,
            object: "model".to_string(),
            owned_by: "opencode".to_string(),
            provider: astral_core::config::ProviderId::OpenCode,
            name: Some(name),
            context_window: context,
            max_output_tokens: output,
            free: Some(free),
            tier: None,
            pricing: pricing_of(&item, input_price, output_price),
            api: Some(api.to_string()),
        });
    }
    out
}

/// read a per-1m text price, accepting both the flat `cost.text.input` form and the
/// nested `cost.text.input.price` form the live catalog uses.
fn text_price(item: &Value, key: &str) -> Option<f64> {
    let input = item.get("cost")?.get("text")?.get(key)?;
    input
        .as_f64()
        .or_else(|| input.get("price").and_then(Value::as_f64))
        .filter(|value| value.is_finite())
}

fn pricing_of(item: &Value, input: Option<f64>, output: Option<f64>) -> Option<ModelPricing> {
    if input.is_none() && output.is_none() {
        return None;
    }
    let cache = |key: &str| {
        item.get("cost")?
            .get("text")?
            .get("input")?
            .get("cache")?
            .get(key)?
            .as_f64()
            .filter(|value| value.is_finite())
    };
    Some(ModelPricing {
        input_usd_per_1m: input,
        output_usd_per_1m: output,
        cache_read_usd_per_1m: cache("read"),
        cache_write_usd_per_1m: cache("write"),
    })
}

/// the native protocol the catalog advertises for a model, from `recommended_api`
/// first and then from the keys of the `api` object.
fn model_api(item: &Value) -> Option<&'static str> {
    let pick = |name: &str| match name {
        "chat-completions" => Some("chat-completions"),
        "responses" => Some("responses"),
        "messages" => Some("messages"),
        _ => None,
    };
    if let Some(api) = item
        .get("recommended_api")
        .and_then(Value::as_str)
        .and_then(pick)
    {
        return Some(api);
    }
    let api = item.get("api")?.as_object()?;
    for name in ["chat-completions", "responses", "messages"] {
        if api.contains_key(name) {
            return pick(name);
        }
    }
    // `api` is present but lists no chat protocol (image, video, embeddings, …).
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(id: &str, recommended: Option<&str>, keys: &[&str]) -> Value {
        let mut api = serde_json::Map::new();
        for key in keys {
            api.insert(
                (*key).to_string(),
                json!({ "base_url": "https://opencode.ai" }),
            );
        }
        let mut value = json!({
            "id": id,
            "name": id,
            "limit": { "context": 1000, "output": 500 },
            "cost": { "text": {
                "input": { "price": 0.0, "cache": { "read": 0.0 } },
                "output": { "price": 0.0 }
            }},
            "api": Value::Object(api),
        });
        if let Some(recommended) = recommended {
            value["recommended_api"] = json!(recommended);
        }
        value
    }

    #[test]
    fn only_chat_and_responses_models_reach_the_catalog() {
        let payload = json!({ "data": [
            item("chat-one", Some("chat-completions"), &["chat-completions"]),
            item("resp-one", Some("responses"), &["responses"]),
            item("msg-one", Some("messages"), &["messages"]),
            item("img-one", Some("images"), &["images"]),
            item("unknown-none", None, &[]),
        ]});
        let models = parse_models(&payload);
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["chat-one", "resp-one"]);
        assert_eq!(models[0].api.as_deref(), Some("chat-completions"));
        assert_eq!(models[1].api.as_deref(), Some("responses"));
        assert_eq!(models[0].context_window, Some(1000));
        assert_eq!(models[0].max_output_tokens, Some(500));
        assert_eq!(models[0].free, Some(true));
    }

    #[test]
    fn api_object_keys_are_read_when_recommended_is_missing() {
        let payload = json!({ "data": [
            item("chat-two", None, &["chat-completions"]),
            item("msg-two", None, &["messages"]),
        ]});
        let models = parse_models(&payload);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "chat-two");
        assert_eq!(models[0].api.as_deref(), Some("chat-completions"));
    }

    fn account() -> Account {
        Account {
            id: "opencode".to_string(),
            provider: astral_core::config::ProviderId::OpenCode,
            label: "opencode".to_string(),
            credential: astral_core::config::Secret::new("test-token"),
            base_url: None,
            source: None,
            refresh_token: None,
            expires_at: None,
            org_id: None,
            route: astral_core::config::EgressRoute::Direct,
            warp_id: None,
            enabled: true,
            auto_disabled: None,
            rate_limited_until: None,
            rate_limit_reason: None,
            weight: 1,
            concurrency: 2,
            max_request_bytes: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn chat_native_and_responses_models_route_to_their_endpoints() {
        let body = json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]});
        let chat = prepare_chat(
            &account(),
            "https://opencode.ai/inference",
            &HeaderMap::new(),
            &body,
            Some("chat-completions"),
        )
        .expect("prepared");
        assert!(chat.url.ends_with("/chat/completions"), "{}", chat.url);
        assert_eq!(chat.stream, crate::StreamKind::OpenAi);

        let responses = prepare_chat(
            &account(),
            "https://opencode.ai/inference",
            &HeaderMap::new(),
            &body,
            Some("responses"),
        )
        .expect("prepared");
        assert!(responses.url.ends_with("/responses"), "{}", responses.url);
        assert_eq!(responses.stream, crate::StreamKind::Responses);

        // an unknown api keeps the responses path so nothing regresses.
        let unknown = prepare_chat(
            &account(),
            "https://opencode.ai/inference",
            &HeaderMap::new(),
            &body,
            None,
        )
        .expect("prepared");
        assert!(unknown.url.ends_with("/responses"), "{}", unknown.url);
        assert_eq!(unknown.stream, crate::StreamKind::Responses);
    }
}
