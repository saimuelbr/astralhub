//! generic openai-compatible provider: tokenharbor and nvidia nim.
//! the body is forwarded nearly verbatim, the credential rides as bearer.

use astral_core::config::{Account, ProviderId};
use astral_core::types::{ModelInfo, ModelPricing};
use serde_json::Value;

use crate::{PreparedChat, PreparedGet, ProviderError, StreamKind, Transport};

fn base_for(account: &Account, configured: &str) -> String {
    if let Some(base) = account.base_url.as_deref().filter(|v| !v.is_empty()) {
        return base.trim_end_matches('/').to_string();
    }
    if !configured.is_empty() {
        return configured.trim_end_matches('/').to_string();
    }
    account
        .provider
        .default_base()
        .trim_end_matches('/')
        .to_string()
}

fn endpoint(base: &str, path: &str) -> String {
    format!("{base}{path}")
}

fn auth_header(account: &Account) -> String {
    format!("Bearer {}", account.credential.expose())
}

pub fn prepare_chat(
    account: &Account,
    configured_base: &str,
    body: &Value,
) -> Result<PreparedChat, ProviderError> {
    let base = base_for(account, configured_base);
    let encoded = serde_json::to_vec(body)?;
    let headers = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("accept".to_string(), "text/event-stream".to_string()),
        ("authorization".to_string(), auth_header(account)),
    ];
    Ok(PreparedChat {
        url: endpoint(&base, "/chat/completions"),
        headers,
        body: encoded.into(),
        upstream_model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        transport: Transport::Egress,
        renames: Default::default(),
        forced_stream: false,
        stream: StreamKind::OpenAi,
    })
}

pub fn prepare_models(
    account: &Account,
    configured_base: &str,
) -> Result<PreparedGet, ProviderError> {
    let base = base_for(account, configured_base);
    Ok(PreparedGet {
        url: endpoint(&base, "/models"),
        headers: vec![
            ("accept".to_string(), "application/json".to_string()),
            ("authorization".to_string(), auth_header(account)),
        ],
        transport: Transport::Egress,
    })
}

/// parse an openai `/v1/models` payload into catalog entries; a bare `{"id": ...}` still works.
pub fn parse_models(payload: &Value, provider: ProviderId) -> Vec<ModelInfo> {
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
        let name = item
            .get("display_name")
            .or_else(|| item.get("label"))
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(&id)
            .to_string();
        let context = item
            .get("context_length")
            .or_else(|| item.get("context_window"))
            .or_else(|| item.get("max_input_tokens"))
            .and_then(Value::as_u64);
        let output = item
            .get("max_completion_tokens")
            .or_else(|| item.get("max_output_tokens"))
            .or_else(|| item.get("maximum_output_length"))
            .or_else(|| item.get("max_output_length"))
            .or_else(|| item.get("max_tokens"))
            .and_then(Value::as_u64);
        let pricing = pricing_of(&item);
        // `:free` suffix or a zero price marks free; missing pricing is not free.
        let free = id.ends_with(":free")
            || id.ends_with("-free")
            || item.get("free").and_then(Value::as_bool).unwrap_or(false)
            || pricing.as_ref().is_some_and(|pricing| {
                pricing.input_usd_per_1m == Some(0.0) && pricing.output_usd_per_1m == Some(0.0)
            });
        // sandbase/tokenrouter return the raw slug as the name; show a readable label.
        let slug_like = !name.chars().any(char::is_uppercase) && !name.contains(' ');
        let name =
            if matches!(provider, ProviderId::Sandbase | ProviderId::TokenRouter) && slug_like {
                pretty_name(&id)
            } else {
                name
            };
        out.push(ModelInfo {
            id,
            object: "model".to_string(),
            owned_by: provider.as_str().to_string(),
            provider,
            name: Some(name),
            context_window: context,
            max_output_tokens: output,
            free: Some(free),
            tier: item
                .get("tier")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            pricing,
            api: None,
        });
    }
    apply_overrides(&mut out, provider);
    out
}

/// provider-curated corrections the bare `/models` payload omits.
fn apply_overrides(models: &mut [ModelInfo], provider: ProviderId) {
    match provider {
        // sandbase ships this model without the windows clients show.
        ProviderId::Sandbase => {
            for model in models.iter_mut() {
                if model.id == "deepseek/deepseek-v4.1-flash:free" {
                    model.context_window = Some(1_000_000);
                    model.max_output_tokens = Some(384 * 1024);
                }
            }
        }
        ProviderId::TokenRouter => {
            for model in models.iter_mut() {
                if model.id.contains("deepseek-v4.1-flash") {
                    model.context_window = Some(1_000_000);
                }
                // tokenrouter does not advertise the full windows for these models.
                if model.id == "deepseek/deepseek-v4.1-flash-1214-free"
                    || model.id == "z-ai/glm-5.3-flash-free"
                {
                    model.context_window = Some(1_000_000);
                    model.max_output_tokens = Some(1_000_000);
                }
            }
        }
        _ => {}
    }
}

fn pretty_name(id: &str) -> String {
    let (base, free) = match id.rsplit_once(':') {
        Some((base, "free")) => (base, true),
        _ => match id.rsplit_once('-') {
            Some((base, "free")) => (base, true),
            _ => (id, false),
        },
    };
    let last = base.rsplit('/').next().unwrap_or(base);
    let mut parts = Vec::new();
    for token in last.split('-') {
        let word = match token {
            "deepseek" => "DeepSeek".to_string(),
            "gpt" => "GPT".to_string(),
            "glm" => "GLM".to_string(),
            "qwen" => "Qwen".to_string(),
            "minimax" => "MiniMax".to_string(),
            "claude" => "Claude".to_string(),
            "gemini" => "Gemini".to_string(),
            "grok" => "Grok".to_string(),
            "kimi" => "Kimi".to_string(),
            "llama" => "Llama".to_string(),
            "mistral" => "Mistral".to_string(),
            other => {
                let mut chars = other.chars();
                match chars.next() {
                    Some(c) => {
                        if other.starts_with('v')
                            && other.chars().nth(1).is_some_and(|c| c.is_ascii_digit())
                        {
                            format!("V{}", &other[1..])
                        } else {
                            format!("{}{}", c.to_ascii_uppercase(), chars.as_str())
                        }
                    }
                    None => String::new(),
                }
            }
        };
        parts.push(word);
    }
    let mut name = parts.join(" ");
    if free {
        name.push_str(" (Free)");
    }
    name
}

fn pricing_of(item: &Value) -> Option<ModelPricing> {
    let pricing = item.get("pricing")?;
    let price_1m = |key: &str| {
        pricing
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
    };
    let mapped_1m = ModelPricing {
        input_usd_per_1m: price_1m("input_usd_per_1m"),
        output_usd_per_1m: price_1m("output_usd_per_1m"),
        cache_read_usd_per_1m: price_1m("cache_read_usd_per_1m"),
        cache_write_usd_per_1m: price_1m("cache_write_usd_per_1m"),
    };
    if mapped_1m.input_usd_per_1m.is_some() || mapped_1m.output_usd_per_1m.is_some() {
        return Some(mapped_1m);
    }

    // per-token string rates like "0.00000018" -> multiply by 1e6 for per-1m.
    let price_token = |key: &str| {
        pricing
            .get(key)
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .map(|v| v * 1_000_000.0)
    };
    let mapped_token = ModelPricing {
        input_usd_per_1m: price_token("prompt"),
        output_usd_per_1m: price_token("completion"),
        cache_read_usd_per_1m: price_token("cache_read")
            .or_else(|| price_token("input_cache_read")),
        cache_write_usd_per_1m: price_token("cache_write")
            .or_else(|| price_token("input_cache_write")),
    };
    if mapped_token.input_usd_per_1m.is_some() || mapped_token.output_usd_per_1m.is_some() {
        return Some(mapped_token);
    }

    // `Ccode` format: numeric credits-per-1m under `input`/`output`/`cache_read`.
    let price_num = |key: &str| {
        pricing
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
    };
    let mapped_num = ModelPricing {
        input_usd_per_1m: price_num("input"),
        output_usd_per_1m: price_num("output"),
        cache_read_usd_per_1m: price_num("cache_read"),
        cache_write_usd_per_1m: price_num("cache_write"),
    };
    if mapped_num.input_usd_per_1m.is_some() || mapped_num.output_usd_per_1m.is_some() {
        return Some(mapped_num);
    }
    None
}

/// static model list for a provider whose live catalog cannot report windows; empty otherwise.
pub fn seed_models(provider: ProviderId) -> Vec<ModelInfo> {
    let entries: &[(&str, &str, u64, u64)] = match provider {
        ProviderId::Nvidia => &[
            (
                "thinkingmachines/inkling-2-small",
                "Inkling 2 Small",
                1_000_000,
                262_144,
            ),
            (
                "moonshotai/kimi-k3.1-pro",
                "Kimi K3.1 Pro",
                1_000_000,
                966_656,
            ),
            (
                "minimaxai/minimax-m3.1-flash",
                "Minimax M3.1 Flash",
                265_000,
                524_288,
            ),
            (
                "stepfun-ai/step-5-preview",
                "Step 5 Preview",
                1_000_000,
                1_000_000,
            ),
            (
                "nvidia/nemotron-3-ultra-550b-a55b",
                "Nemotron 3 Ultra 550B",
                1_000_000,
                32_768,
            ),
            (
                "mistralai/mistral-large-4-1t-a52b",
                "Mistral Large 4",
                262_144,
                262_144,
            ),
        ],
        _ => &[],
    };
    entries
        .iter()
        .map(|(id, name, context, output)| ModelInfo {
            id: id.to_string(),
            object: "model".to_string(),
            owned_by: provider.as_str().to_string(),
            provider,
            name: Some(name.to_string()),
            context_window: Some(*context),
            max_output_tokens: Some(*output),
            free: Some(true),
            tier: None,
            pricing: None,
            api: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sandbase_windows_override() {
        let sandbase = json!({"data": [{"id": "deepseek/deepseek-v4.1-flash:free"}]});
        let models = parse_models(&sandbase, ProviderId::Sandbase);
        assert_eq!(models[0].context_window, Some(1_000_000));
        assert_eq!(models[0].max_output_tokens, Some(384 * 1024));
        assert_eq!(
            models[0].name.as_deref(),
            Some("DeepSeek V4.1 Flash (Free)")
        );
        assert_eq!(models[0].free, Some(true));
    }

    #[test]
    fn pretty_name_converts_sandbase_slugs() {
        assert_eq!(
            pretty_name("deepseek/deepseek-v4.1-flash:free"),
            "DeepSeek V4.1 Flash (Free)"
        );
        assert_eq!(pretty_name("gpt-6-astra"), "GPT 6 Astra");
        assert_eq!(pretty_name("claude-opus-4.7"), "Claude Opus 4.7");
        assert_eq!(pretty_name("gemini-3.8-flash"), "Gemini 3.8 Flash");
    }

    #[test]
    fn tokenharbor_entries_map_label_context_and_pricing() {
        let payload = json!({"object": "list", "data": [
            {
                "id": "claude-sonnet-4.6",
                "object": "model",
                "owned_by": "tokenharbor",
                "label": "Claude Sonnet 4.6",
                "tier": "high",
                "pricing": {"input_usd_per_1m": 3.0, "output_usd_per_1m": 15.0},
                "context_length": 1000000
            },
            {
                "id": "deepseek-v4-flash:free",
                "object": "model",
                "label": "DeepSeek V4 Flash (Free)",
                "pricing": {"input_usd_per_1m": 0.0, "output_usd_per_1m": 0.0},
                "context_length": 1000000
            }
        ]});
        let models = parse_models(&payload, ProviderId::TokenHarbor);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name.as_deref(), Some("Claude Sonnet 4.6"));
        assert_eq!(models[0].context_window, Some(1_000_000));
        assert_eq!(models[0].tier.as_deref(), Some("high"));
        assert_eq!(
            models[0]
                .pricing
                .as_ref()
                .and_then(|pricing| pricing.input_usd_per_1m),
            Some(3.0)
        );
        assert_eq!(models[0].free, Some(false));
        assert_eq!(models[1].free, Some(true));
    }

    #[test]
    fn bare_entries_still_parse() {
        let payload = json!({"data": [{"id": "muse-ember"}, "plain-id"]});
        let models = parse_models(&payload, ProviderId::TokenHarbor);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name.as_deref(), Some("muse-ember"));
        assert_eq!(models[1].id, "plain-id");
        assert_eq!(models[1].free, Some(false));
    }

    #[test]
    fn nvidia_seed_keeps_exact_windows() {
        let models = seed_models(ProviderId::Nvidia);
        assert_eq!(models.len(), 6);
        let inkling = models
            .iter()
            .find(|model| model.id == "thinkingmachines/inkling-2-small")
            .expect("inkling seed");
        assert_eq!(inkling.context_window, Some(1_000_000));
        assert_eq!(inkling.max_output_tokens, Some(262_144));
    }

    #[test]
    fn tokenrouter_entries_pretty_print_and_flag_free() {
        let payload = json!({"object": "list", "success": true, "data": [
            {
                "id": "deepseek/deepseek-v4.1-flash-1017-free",
                "object": "model",
                "owned_by": "custom",
                "supported_endpoint_types": ["openai", "openai-response"],
                "tags": "Text"
            }
        ]});
        let models = parse_models(&payload, ProviderId::TokenRouter);
        assert_eq!(models.len(), 1);
        assert_eq!(
            models[0].name.as_deref(),
            Some("DeepSeek V4.1 Flash 1017 (Free)")
        );
        assert_eq!(models[0].free, Some(true));
    }

    #[test]
    fn tokenrouter_free_windows_override() {
        let payload = json!({"data": [
            {"id": "deepseek/deepseek-v4.1-flash-1214-free"},
            {"id": "z-ai/glm-5.3-flash-free"},
            {"id": "deepseek/deepseek-v4.1-flash-1214-free"}
        ]});
        let models = parse_models(&payload, ProviderId::TokenRouter);
        assert_eq!(models.len(), 2);
        for id in [
            "deepseek/deepseek-v4.1-flash-1214-free",
            "z-ai/glm-5.3-flash-free",
        ] {
            let model = models.iter().find(|m| m.id == id).expect(id);
            assert_eq!(model.context_window, Some(1_000_000), "context for {id}");
            assert_eq!(model.max_output_tokens, Some(1_000_000), "output for {id}");
        }
    }

    #[test]
    fn openai_entries_map_name_context_and_pricing() {
        let payload = json!({"data": [
            {
                "id": "google/gemini-3.8-flash",
                "name": "Gemini 3.8 Flash",
                "context_length": 1_048_576,
                "maximum_output_length": 131_072,
                "pricing": {"prompt": "0.00000079125", "completion": "0.00000395625"}
            },
            {
                "id": "deepseek/deepseek-v4.1-flash:free",
                "name": "DeepSeek V4.1 Flash (free)",
                "context_length": 1_048_576,
                "pricing": {"prompt": "0", "completion": "0"}
            }
        ]});
        let models = parse_models(&payload, ProviderId::Custom);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name.as_deref(), Some("Gemini 3.8 Flash"));
        assert_eq!(models[0].context_window, Some(1_048_576));
        assert_eq!(models[0].max_output_tokens, Some(131_072));
        assert_eq!(models[0].free, Some(false));
        assert_eq!(models[1].free, Some(true));
    }

    #[test]
    fn ccode_entries_map_display_name_and_numeric_pricing() {
        let payload = json!({"object": "list", "data": [
            {
                "id": "glm-5.3",
                "object": "model",
                "display_name": "GLM 5.3",
                "context_window": 1_048_576,
                "max_output_tokens": 943_718,
                "pricing": {"unit": "credits per 1M tokens", "input": 1.4, "output": 4.4, "cache_read": 0.26}
            },
            {
                "id": "glm-5.3-free",
                "object": "model",
                "display_name": "GLM 5.3 (free)",
                "context_window": 1_048_576
            }
        ]});
        let models = parse_models(&payload, ProviderId::Ccode);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name.as_deref(), Some("GLM 5.3"));
        assert_eq!(models[0].context_window, Some(1_048_576));
        assert_eq!(models[0].max_output_tokens, Some(943_718));
        assert_eq!(
            models[0].pricing.as_ref().and_then(|p| p.input_usd_per_1m),
            Some(1.4)
        );
        assert_eq!(models[1].free, Some(true));
    }

    #[test]
    fn entries_map_name_and_output_length() {
        let payload = json!({"object": "list", "data": [
            {
                "id": "google/gemma-3-27b-it",
                "name": "Gemma 3 27B",
                "context_length": 131_072,
                "max_output_length": 16_384,
                "pricing": {"input": 0.084, "output": 0.168, "input_cache_read": 0.084}
            }
        ]});
        let models = parse_models(&payload, ProviderId::Ccode);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name.as_deref(), Some("Gemma 3 27B"));
        assert_eq!(models[0].context_window, Some(131_072));
        assert_eq!(models[0].max_output_tokens, Some(16_384));
        assert_eq!(
            models[0].pricing.as_ref().and_then(|p| p.input_usd_per_1m),
            Some(0.084)
        );
    }

    #[test]
    fn tokenrouter_deepseek_flash_gets_a_one_million_window() {
        let payload = json!({"data": [
            {"id": "deepseek/deepseek-v4.1-flash-1017-free"},
            {"id": "deepseek/deepseek-v4.1-flash-1017"},
            {"id": "other/model"}
        ]});
        let models = parse_models(&payload, ProviderId::TokenRouter);
        assert_eq!(models[0].context_window, Some(1_000_000));
        assert_eq!(models[1].context_window, Some(1_000_000));
        assert_eq!(models[2].context_window, None);
    }
}
