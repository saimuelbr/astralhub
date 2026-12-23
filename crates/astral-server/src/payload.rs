//! payload size guard and adaptive recovery.
//!
//! measures the exact serialized upstream body and, only when it exceeds the
//! provider's safe budget, derives a smaller request through lean-ctx history
//! pruning. the automatic token saver is untouched: it still runs first, and
//! recovery is a second, bounded pass over its result.

use std::collections::HashMap;

use astral_core::config::{Account, HubConfig, ProviderConfig, ProviderId};
use astral_providers::PreparedChat;
use serde_json::Value;

/// result of measuring a prepared request against its budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadValidation {
    WithinBudget,
    ExceedsBudget {
        actual_bytes: usize,
        safe_limit_bytes: usize,
    },
}

/// resolved payload budget for one provider/account pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadBudget {
    /// the effective limit from the most specific applicable configuration.
    pub effective_limit_bytes: usize,
    /// the safe working limit: effective_limit * safety_permille / 1000.
    pub safe_limit_bytes: usize,
}

/// a guarded request: the prepared payload that fits the budget.
#[derive(Debug)]
pub struct Guarded {
    pub prepared: PreparedChat,
    pub recovered: bool,
    /// the recovery round this body corresponds to (0 = pristine).
    pub round: u32,
}

/// outcome when recovery cannot bring the payload within budget.
#[derive(Debug)]
pub struct PayloadFailure {
    pub actual_bytes: usize,
    pub safe_limit_bytes: usize,
    pub attempts: u32,
}

/// resolve the payload budget for a provider/account pair.
/// specificity order (first present wins):
///   1. `account.max_request_bytes` (the administrator knows the account tier)
///   2. `provider_config.max_request_bytes` (administrator, per provider)
///   3. provider default (the tokenharbor free tier is 4 MiB)
///   4. `gateway.payload.default_limit_bytes` (global conservative fallback)
pub fn resolve_budget(
    provider: ProviderId,
    account: &Account,
    provider_config: &ProviderConfig,
    config: &HubConfig,
) -> PayloadBudget {
    let candidate = account
        .max_request_bytes
        .or(provider_config.max_request_bytes)
        .or_else(|| provider_default_limit(provider))
        .unwrap_or(config.gateway.payload.default_limit_bytes);

    let safety = config.gateway.payload.safety_permille as usize;
    let safe = candidate.saturating_mul(safety) / 1000;
    PayloadBudget {
        effective_limit_bytes: candidate,
        safe_limit_bytes: safe,
    }
}

/// provider-known default limit: the tokenharbor free tier tops out at 4 MiB.
/// an unknown tier is assumed free (conservative), never paid.
fn provider_default_limit(provider: ProviderId) -> Option<usize> {
    match provider {
        ProviderId::TokenHarbor => Some(4 * 1024 * 1024),
        _ => None,
    }
}

/// tighten a resolved budget with a ceiling learned from an upstream 413.
/// the learned value never raises the limit and is ignored when it does not apply.
pub fn tighten_budget(budget: PayloadBudget, learned_cap: Option<usize>) -> PayloadBudget {
    let Some(cap) = learned_cap.filter(|cap| *cap > 0) else {
        return budget;
    };
    if cap >= budget.effective_limit_bytes {
        return budget;
    }
    PayloadBudget {
        effective_limit_bytes: cap,
        safe_limit_bytes: cap.saturating_sub(1).max(1),
    }
}

/// the exact serialized body of a prepared request.
pub fn measure_prepared(prepared: &PreparedChat) -> usize {
    prepared.body.len()
}

/// validate a prepared request against its budget.
pub fn validate(prepared: &PreparedChat, budget: &PayloadBudget) -> PayloadValidation {
    let actual = measure_prepared(prepared);
    if actual <= budget.safe_limit_bytes {
        PayloadValidation::WithinBudget
    } else {
        PayloadValidation::ExceedsBudget {
            actual_bytes: actual,
            safe_limit_bytes: budget.safe_limit_bytes,
        }
    }
}

/// map tool_call_id -> tool_name from assistant turns, so lean-ctx can replace
/// a tool output with a name-aware stub instead of a misleading excerpt.
fn build_tool_names(messages: &[Value]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let id = call.get("id").and_then(Value::as_str);
                let name = call
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str);
                if let (Some(id), Some(name)) = (id, name) {
                    map.insert(id.to_string(), name.to_string());
                }
            }
        }
        // anthropic keeps tool calls as `tool_use` blocks inside `content`.
        if let Some(content) = msg.get("content").and_then(Value::as_array) {
            for block in content {
                if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let id = block.get("id").and_then(Value::as_str);
                let name = block.get("name").and_then(Value::as_str);
                if let (Some(id), Some(name)) = (id, name) {
                    map.insert(id.to_string(), name.to_string());
                }
            }
        }
    }
    map
}

/// apply lean-ctx history pruning at one aggressiveness round.
/// every round keeps the client's cached prefix intact and prunes more:
///   round 1: frozen-prefix tool results, up to the live-zone boundary
///   round 2: all but the last three messages
///   round 3 and up: all but the last message
fn prune_round(messages: &mut [Value], tool_names: &HashMap<String, String>, round: u32) -> bool {
    if messages.is_empty() {
        return false;
    }
    let start = lean_ctx_proxy::history_prune::cached_prefix_len(messages);
    let boundary = lean_ctx_proxy::live_zone::detect_live_zone(messages).boundary_turn;
    let prune_end = match round {
        1 => boundary,
        2 => messages.len().saturating_sub(3),
        _ => messages.len().saturating_sub(1),
    };
    lean_ctx_proxy::history_prune::prune_history_range(messages, start, prune_end, tool_names)
}

/// derive a smaller body from the pristine one with lean-ctx history pruning,
/// then squeeze the pruned text through the same compression entry point.
/// the original body is never mutated. none when the round cannot reduce.
pub fn recover(original: &Value, model: Option<&str>, round: u32) -> Option<Value> {
    let mut body = original.clone();
    let messages = body.get_mut("messages")?.as_array_mut()?;
    if messages.is_empty() {
        return None;
    }
    let tool_names = build_tool_names(messages);
    if !prune_round(messages, &tool_names, round) {
        return None;
    }
    // squeeze the pruned messages, reverting any rewrite that carries a recovery
    // stub, exactly like the automatic token saver's zero-loss guard.
    let pruned = messages.clone();
    let request = lean_ctx_proxy::compress_api::CompressRequest {
        messages: pruned.clone(),
        model: model.map(str::to_string),
    };
    let response = lean_ctx_proxy::compress_api::compress_messages(request);
    let mut out = Vec::with_capacity(response.messages.len());
    for (index, message) in response.messages.into_iter().enumerate() {
        if crate::token::carries_recovery_stub(&message) {
            out.push(pruned.get(index).cloned().unwrap_or(message));
        } else {
            out.push(message);
        }
    }
    // a stub that survived the revert is unsafe: report recovery as insufficient.
    if out.iter().any(crate::token::carries_recovery_stub) {
        return None;
    }
    *messages = out;
    // require measurable progress against the original serialized body.
    let before = serde_json::to_vec(original).ok()?.len();
    let after = serde_json::to_vec(&body).ok()?.len();
    if after >= before {
        return None;
    }
    Some(body)
}

/// guard a request: prepare `pristine` (or its round-`start` derivative) and,
/// while over budget, derive progressively smaller bodies.
///
/// normal requests serialize once and return; recovery only runs when the
/// payload exceeds the safe budget. recovery stops as soon as a round makes no
/// measurable progress, so it can never loop forever.
#[allow(clippy::too_many_arguments)]
pub fn guard(
    state: &crate::AppState,
    provider: ProviderId,
    account: &Account,
    base: &str,
    headers: &http::HeaderMap,
    pristine: &Value,
    budget: &PayloadBudget,
    config: &HubConfig,
    start: u32,
    allow_recovery: bool,
) -> Result<Guarded, PayloadFailure> {
    let model = pristine.get("model").and_then(Value::as_str);

    let derive = |round: u32| -> Option<Value> {
        if round == 0 {
            Some(pristine.clone())
        } else {
            recover(pristine, model, round)
        }
    };
    let prepare =
        |body: &Value| crate::gateway::prepare(state, provider, account, base, headers, body).ok();

    let Some(body) = derive(start) else {
        return Err(PayloadFailure {
            actual_bytes: 0,
            safe_limit_bytes: budget.safe_limit_bytes,
            attempts: start,
        });
    };
    let Some(mut prepared) = prepare(&body) else {
        return Err(PayloadFailure {
            actual_bytes: 0,
            safe_limit_bytes: budget.safe_limit_bytes,
            attempts: start,
        });
    };
    let mut round = start;
    let mut last_bytes = measure_prepared(&prepared);
    let max = config.gateway.payload.recovery_attempts;

    if validate(&prepared, budget) == PayloadValidation::WithinBudget {
        return Ok(Guarded {
            prepared,
            recovered: round > 0,
            round,
        });
    }
    if !allow_recovery {
        return Err(PayloadFailure {
            actual_bytes: last_bytes,
            safe_limit_bytes: budget.safe_limit_bytes,
            attempts: round,
        });
    }

    while round < max {
        round += 1;
        let Some(next) = derive(round) else {
            break;
        };
        let Some(candidate) = prepare(&next) else {
            continue;
        };
        let bytes = measure_prepared(&candidate);
        // no measurable progress: stop instead of repeating a no-op round.
        if bytes >= last_bytes {
            break;
        }
        last_bytes = bytes;
        prepared = candidate;
        if validate(&prepared, budget) == PayloadValidation::WithinBudget {
            return Ok(Guarded {
                prepared,
                recovered: true,
                round,
            });
        }
    }

    Err(PayloadFailure {
        actual_bytes: last_bytes,
        safe_limit_bytes: budget.safe_limit_bytes,
        attempts: round,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn account(provider: ProviderId) -> Account {
        Account {
            id: "test".to_string(),
            provider,
            label: "test".to_string(),
            credential: astral_core::config::Secret::new("tok"),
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
    fn provider_default_tokenharbor_free() {
        assert_eq!(
            provider_default_limit(ProviderId::TokenHarbor),
            Some(4 * 1024 * 1024)
        );
        assert_eq!(provider_default_limit(ProviderId::OpenCode), None);
    }

    #[test]
    fn budget_specificity_order() {
        let config = HubConfig::default();

        let with_account_cap = Account {
            max_request_bytes: Some(10_000),
            ..account(ProviderId::TokenHarbor)
        };
        let budget = resolve_budget(
            ProviderId::TokenHarbor,
            &with_account_cap,
            &ProviderConfig::default(),
            &config,
        );
        assert_eq!(budget.effective_limit_bytes, 10_000);

        let plain = account(ProviderId::TokenHarbor);
        let provider_config = ProviderConfig {
            max_request_bytes: Some(20_000),
            ..ProviderConfig::default()
        };
        let budget = resolve_budget(ProviderId::TokenHarbor, &plain, &provider_config, &config);
        assert_eq!(budget.effective_limit_bytes, 20_000);

        let budget = resolve_budget(
            ProviderId::TokenHarbor,
            &plain,
            &ProviderConfig::default(),
            &config,
        );
        assert_eq!(budget.effective_limit_bytes, 4 * 1024 * 1024);

        let budget = resolve_budget(
            ProviderId::OpenCode,
            &plain,
            &ProviderConfig::default(),
            &config,
        );
        assert_eq!(
            budget.effective_limit_bytes,
            config.gateway.payload.default_limit_bytes
        );
    }

    #[test]
    fn safety_factor_math() {
        let config = HubConfig::default();
        let budget = resolve_budget(
            ProviderId::TokenHarbor,
            &account(ProviderId::TokenHarbor),
            &ProviderConfig::default(),
            &config,
        );
        assert_eq!(budget.safe_limit_bytes, (4 * 1024 * 1024 * 875) / 1000);
    }

    #[test]
    fn tool_names_come_from_openai_and_anthropic_calls() {
        let msgs = json!([
            {"role": "assistant", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
            ]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "bash", "input": {}}
            ]}
        ]);
        let map = build_tool_names(msgs.as_array().unwrap());
        assert_eq!(map.get("call_1"), Some(&"read_file".to_string()));
        assert_eq!(map.get("toolu_1"), Some(&"bash".to_string()));
    }

    #[test]
    fn recover_prunes_tool_outputs_and_keeps_the_last_user_turn() {
        let last = "please continue the task";
        let body = json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "$ cargo build\n".repeat(400)},
                {"role": "user", "content": last}
            ]
        });
        let original_tool_len = body["messages"][2]["content"].as_str().unwrap().len();
        let recovered = recover(&body, Some("m"), 3).expect("a round prunes the tool output");
        let messages = recovered["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["content"], json!(last));
        let tool = messages
            .iter()
            .find(|m| m["role"] == json!("tool"))
            .expect("tool message kept");
        assert!(
            tool["content"].as_str().unwrap().len() < original_tool_len,
            "the tool output must be summarized"
        );
        // the input body is never mutated.
        assert_eq!(
            body["messages"][2]["content"].as_str().unwrap().len(),
            original_tool_len
        );
    }

    #[test]
    fn recover_returns_none_without_tool_output() {
        let body = json!({"messages": [{"role": "user", "content": "hi"}]});
        assert!(recover(&body, None, 3).is_none());
    }

    fn prepared(len: usize) -> PreparedChat {
        PreparedChat {
            url: String::new(),
            headers: Vec::new(),
            body: bytes::Bytes::from(vec![b'x'; len]),
            upstream_model: String::new(),
            transport: astral_providers::Transport::Egress,
            renames: Default::default(),
            forced_stream: false,
            stream: astral_providers::StreamKind::OpenAi,
        }
    }

    /// test body with many prunable (multi-line) tool outputs, mimicking a 413.
    fn tool_heavy_body() -> Value {
        let big: String = (0..5_000)
            .map(|line| format!("build log line {line} with some diagnostic text\n"))
            .collect();
        let mut msgs = json!([
            {"role": "system", "content": "sys"}
        ]);
        let arr = msgs.as_array_mut().unwrap();
        for i in 0..28 {
            let id = format!("call_{i}");
            arr.push(json!({"role": "assistant", "tool_calls": [{"id": id.clone(), "type": "function", "function": {"name": "bash", "arguments": "{}"}}]}));
            arr.push(json!({"role": "tool", "tool_call_id": id, "content": big}));
        }
        arr.push(json!({"role": "user", "content": "continue"}));
        json!({"model": "m", "messages": msgs})
    }

    #[test]
    fn recover_reduces_tool_heavy_body() {
        let body = tool_heavy_body();
        let original_bytes = serde_json::to_vec(&body).unwrap().len();
        let recovered = recover(&body, Some("m"), 1).expect("round 1 prunes the tool outputs");
        let recovered_bytes = serde_json::to_vec(&recovered).unwrap().len();
        assert!(
            recovered_bytes < original_bytes,
            "round 1 must reduce size: {recovered_bytes} -> {original_bytes}"
        );
    }

    #[test]
    fn recovery_is_insufficient_for_line_less_blobs() {
        // a huge single-line blob has no line structure to summarize; lean-ctx
        // leaves it whole, so recovery reports insufficient instead of corrupting it.
        let blob = "X".repeat(200_000);
        let body = json!({
            "messages": [
                {"role": "assistant", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": blob},
                {"role": "user", "content": "continue"}
            ]
        });
        assert!(recover(&body, None, 1).is_none());
        assert!(recover(&body, None, 3).is_none());
    }

    #[test]
    fn validate_boundaries_are_exact() {
        let budget = PayloadBudget {
            effective_limit_bytes: 1_000,
            safe_limit_bytes: 875,
        };
        assert_eq!(
            validate(&prepared(874), &budget),
            PayloadValidation::WithinBudget
        );
        // exactly at the safe limit still fits.
        assert_eq!(
            validate(&prepared(875), &budget),
            PayloadValidation::WithinBudget
        );
        // one byte above the safe limit is rejected.
        assert_eq!(
            validate(&prepared(876), &budget),
            PayloadValidation::ExceedsBudget {
                actual_bytes: 876,
                safe_limit_bytes: 875,
            }
        );
    }

    #[test]
    fn utf8_body_is_measured_in_bytes_not_chars() {
        // "é" is 2 utf-8 bytes; the guard must count bytes.
        let body = "é".repeat(10);
        let prepared = PreparedChat {
            body: bytes::Bytes::from(body.into_bytes()),
            ..prepared(0)
        };
        assert_eq!(measure_prepared(&prepared), 20);
    }

    #[test]
    fn tighten_budget_never_raises_and_forces_progress() {
        let base = PayloadBudget {
            effective_limit_bytes: 100,
            safe_limit_bytes: 90,
        };
        assert_eq!(tighten_budget(base, None), base);
        assert_eq!(tighten_budget(base, Some(200)), base);
        let tighter = tighten_budget(base, Some(50));
        assert_eq!(tighter.effective_limit_bytes, 50);
        assert_eq!(tighter.safe_limit_bytes, 49);
    }
}
