use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use astral_core::config::{Account, EgressRoute, HubConfig, ProviderId};
use astral_core::types::{ModelInfo, RequestLog};
use astral_egress::bridge::{BridgeBody, BridgeRequest};
use astral_egress::client::{EgressRequest, EgressResponse, RouteSelection};
use astral_providers::registry;
use astral_providers::{openai, opencode, PreparedChat, Transport};
use bytes::{Bytes, BytesMut};
use futures_util::future::Either;
use futures_util::stream::{self, Stream};
use futures_util::StreamExt;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{json, Value};
use tokio::time::timeout;

use crate::router;
use crate::state::AppState;
use crate::Body;

const MAX_UPSTREAM_BODY: usize = 8 * 1024 * 1024;
const ACCOUNT_WAIT: Duration = Duration::from_secs(30);
// upstream quota resets daily; rejection benches account 24h, persisted across restart.
const DAILY_MS: i64 = 24 * 60 * 60 * 1_000;
const TRANSIENT_COOLDOWN_MS: i64 = 2 * 1_000;
// 402/403/503: the provider refuses service; bench the account for 30 minutes.
const PROVIDER_DOWN_COOLDOWN_MS: i64 = 30 * 60 * 1_000;

pub async fn models(state: Arc<AppState>, provider: Option<ProviderId>) -> Response<Body> {
    let config = state.config();
    let providers: Vec<ProviderId> = match provider {
        Some(id) => vec![id],
        None => registry::PROVIDER_ORDER.to_vec(),
    };
    for id in &providers {
        if state.catalog.get(*id).is_empty() {
            let _ = refresh_models(&state, &config, *id).await;
        }
    }
    // custom endpoints are not in the builtin order; warm them on the global route too.
    if provider.is_none_or(|id| id == ProviderId::Custom)
        && !config.custom_providers.is_empty()
        && state.catalog.get(ProviderId::Custom).is_empty()
    {
        let _ = refresh_models(&state, &config, ProviderId::Custom).await;
    }
    let data = match provider {
        Some(id) => state.catalog.get(id),
        None => state.catalog.aggregate(&config),
    };
    // `free` is desktop-only; strip so public endpoint stays valid for strict clients.
    router::json(
        StatusCode::OK,
        json!({"object": "list", "data": public_model_data(data)}),
    )
}

pub async fn combos(state: Arc<AppState>) -> Response<Body> {
    let config = state.config();
    let data: Vec<Value> = config
        .combos
        .iter()
        .map(|combo| {
            json!({
                "id": combo.name,
                "object": "model",
                "owned_by": "combo",
                "strategy": combo.strategy.as_str(),
                "models": combo.models,
            })
        })
        .collect();
    router::json(StatusCode::OK, json!({"object": "list", "data": data}))
}

fn public_model_data(models: Vec<ModelInfo>) -> Vec<Value> {
    models
        .iter()
        .map(|model| {
            let mut value = serde_json::to_value(model).unwrap_or_else(|_| json!({}));
            if let Some(object) = value.as_object_mut() {
                for key in ["free", "tier", "pricing"] {
                    object.remove(key);
                }
            }
            value
        })
        .collect()
}

pub async fn refresh_models(
    state: &Arc<AppState>,
    config: &HubConfig,
    provider: ProviderId,
) -> Result<Vec<ModelInfo>, String> {
    if provider == ProviderId::Custom {
        return refresh_custom_models(state, config).await;
    }
    let mut accounts: Vec<Account> = config
        .accounts
        .iter()
        .filter(|account| account.enabled && account.provider == provider)
        .take(4)
        .cloned()
        .collect();
    if accounts.is_empty() && provider == ProviderId::OpenCode {
        let lease = state
            .runtime
            .acquire(config, provider, Duration::from_secs(10))
            .await
            .map_err(|error| error.to_string())?;
        accounts.push(lease.account().clone());
    }
    let seed = openai::seed_models(provider);
    let mut last_error = "no account".to_string();
    for account in accounts {
        let base = registry::provider_base(provider, config);
        let outcome = match provider {
            ProviderId::OpenCode => fetch_opencode_models(state, config, &account, &base).await,
            _ => fetch_openai_models(state, config, &account, &base, provider).await,
        };
        match outcome {
            Ok(mut models) => {
                merge_seed(&mut models, &seed);
                if !models.is_empty() {
                    state.catalog.set(provider, models.clone());
                    return Ok(models);
                }
                last_error = "empty model list".to_string();
            }
            Err(error) => last_error = error,
        }
    }
    // provider with static seeds stays usable when live catalog unreachable.
    if !seed.is_empty() {
        state.catalog.set(provider, seed.clone());
        return Ok(seed);
    }
    Err(last_error)
}

async fn refresh_custom_models(
    state: &Arc<AppState>,
    config: &HubConfig,
) -> Result<Vec<ModelInfo>, String> {
    if config.custom_providers.is_empty() {
        state.catalog.set(ProviderId::Custom, Vec::new());
        return Ok(Vec::new());
    }
    let mut all: Vec<ModelInfo> = Vec::new();
    let mut fetched: Vec<(String, Vec<ModelInfo>)> = Vec::new();
    let mut last_error = "no custom provider".to_string();
    for custom in &config.custom_providers {
        let account = custom.account();
        let base = custom.base_url.trim_end_matches('/').to_string();
        let mut cached: Vec<ModelInfo> = custom
            .models
            .iter()
            .map(|model| {
                let mut copy = model.clone();
                copy.id = registry::custom_model_id(&custom.id, &model.id);
                copy.owned_by = custom.id.clone();
                copy.provider = ProviderId::Custom;
                copy
            })
            .collect();
        match fetch_openai_models(state, config, &account, &base, ProviderId::Custom).await {
            Ok(raw) if !raw.is_empty() => {
                // persist the bare upstream ids so the cached fallback stays
                // correct; the catalog uses canonical `<slug>/<model>` ids.
                fetched.push((custom.id.clone(), raw.clone()));
                let models: Vec<ModelInfo> = raw
                    .into_iter()
                    .map(|mut model| {
                        model.id = registry::custom_model_id(&custom.id, &model.id);
                        model.owned_by = custom.id.clone();
                        model.provider = ProviderId::Custom;
                        model
                    })
                    .collect();
                all.extend(models);
            }
            Ok(_) => {
                last_error = format!("{} returned an empty model list", custom.id);
                all.append(&mut cached);
            }
            Err(error) => {
                last_error = format!("{}: {error}", custom.id);
                all.append(&mut cached);
            }
        }
    }
    state.catalog.set(ProviderId::Custom, all.clone());
    if !fetched.is_empty() {
        let updates: std::collections::HashMap<String, Vec<ModelInfo>> =
            fetched.into_iter().collect();
        let _ = state
            .store
            .mutate(move |cfg| {
                for (id, models) in updates {
                    if let Some(custom) = cfg.custom_provider_mut(&id) {
                        custom.models = models;
                    }
                }
                Ok(())
            })
            .await;
    }
    if all.is_empty() {
        Err(last_error)
    } else {
        Ok(all)
    }
}

/// per-slug listing for the `<slug>/v1/models` route; returns bare upstream ids.
pub async fn custom_models(state: Arc<AppState>, slug: &str) -> Response<Body> {
    let config = state.config();
    if config.custom_provider(slug).is_none() {
        return router::error(
            StatusCode::NOT_FOUND,
            "invalid_request",
            format!("unknown custom provider: {slug}"),
        );
    }
    if state.catalog.get(ProviderId::Custom).is_empty() {
        let _ = refresh_custom_models(&state, &config).await;
    }
    let prefix = format!("{slug}/");
    let data: Vec<ModelInfo> = state
        .catalog
        .get(ProviderId::Custom)
        .into_iter()
        .filter(|model| model.id.starts_with(&prefix))
        .map(|mut model| {
            model.id = model.id[prefix.len()..].to_string();
            model
        })
        .collect();
    router::json(
        StatusCode::OK,
        json!({"object": "list", "data": public_model_data(data)}),
    )
}

async fn fetch_opencode_models(
    state: &Arc<AppState>,
    config: &HubConfig,
    account: &Account,
    base: &str,
) -> Result<Vec<ModelInfo>, String> {
    let prepared = opencode::prepare_models(account, base).map_err(|e| e.to_string())?;
    let client = state
        .bridge_client()
        .await
        .ok_or_else(|| "bridge unavailable".to_string())?;
    let mut request = BridgeRequest::new("GET", prepared.url)
        .headers(prepared.headers)
        .timeout(Duration::from_secs(30));
    if let Ok(RouteSelection::Warp { address, .. }) =
        astral_egress::client::EgressRouter::from_hub(config)
            .select(account.route, account.warp_id.as_deref())
    {
        request = request.proxy(Some(format!("http://{address}")));
    }
    let mut response = client.request(request).await.map_err(|e| e.to_string())?;
    if !(200..300).contains(&response.status) {
        return Err(format!("status {}", response.status));
    }
    let body = collect_bridge(&mut response.body).await?;
    let parsed = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    Ok(opencode::parse_models(&parsed))
}

async fn fetch_openai_models(
    state: &Arc<AppState>,
    _config: &HubConfig,
    account: &Account,
    base: &str,
    provider: ProviderId,
) -> Result<Vec<ModelInfo>, String> {
    let prepared = openai::prepare_models(account, base).map_err(|e| e.to_string())?;
    let mut request = EgressRequest::new(Method::GET, prepared.url)
        .route(account.route, account.warp_id.clone())
        .timeout(Duration::from_secs(30));
    for (name, value) in &prepared.headers {
        request = request.header(name.clone(), value.clone());
    }
    // ccode gates its catalog on app identity, same as chat.
    if provider == ProviderId::Ccode {
        request = request.header("user-agent", "Bun/1.4.2");
    }
    let response = state
        .egress
        .send(request)
        .await
        .map_err(|e| e.to_string())?;
    if !(200..300).contains(&response.status.as_u16()) {
        return Err(format!("status {}", response.status));
    }
    let body = collect_hyper(response).await?;
    let parsed = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    Ok(openai::parse_models(&parsed, provider))
}

fn merge_seed(models: &mut Vec<ModelInfo>, seed: &[ModelInfo]) {
    for entry in seed {
        if let Some(existing) = models.iter_mut().find(|m| m.id == entry.id) {
            existing.context_window = existing.context_window.or(entry.context_window);
            existing.max_output_tokens = existing.max_output_tokens.or(entry.max_output_tokens);
            existing.tier = existing.tier.take().or_else(|| entry.tier.clone());
            existing.pricing = existing.pricing.take().or_else(|| entry.pricing.clone());
        } else {
            models.push(entry.clone());
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Provider(ProviderId),
    Custom(String),
}

pub async fn chat(
    state: Arc<AppState>,
    request: Request<Incoming>,
    scope: Option<Scope>,
) -> Response<Body> {
    let started = Instant::now();
    let request_id = router::ulid();
    let config = state.config();
    let content_type = request
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !content_type
        .to_ascii_lowercase()
        .starts_with("application/json")
    {
        return router::error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_request",
            "content-type must be application/json",
        );
    }
    let request_headers = request.headers().clone();
    let body_bytes = match read_limited(request, config.gateway.max_body_bytes).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(value) => value,
        Err(error) => {
            return router::error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("invalid JSON: {error}"),
            )
        }
    };
    let requested_model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if requested_model.is_empty() {
        return router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "model is required",
        );
    }
    // combo expands only on global `/v1`; provider-scoped routes keep single-provider semantics.
    if scope.is_none() {
        if let Some(combo) = config.combo(&requested_model).cloned() {
            return dispatch_combo(
                state,
                &config,
                &request_headers,
                body,
                &combo,
                &requested_model,
                started,
                request_id,
            )
            .await;
        }
    }
    dispatch(
        state,
        &config,
        &request_headers,
        body,
        &requested_model,
        scope,
        started,
        request_id,
        None,
    )
    .await
}

pub async fn combo_chat(state: Arc<AppState>, request: Request<Incoming>) -> Response<Body> {
    let started = Instant::now();
    let request_id = router::ulid();
    let config = state.config();
    let content_type = request
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !content_type
        .to_ascii_lowercase()
        .starts_with("application/json")
    {
        return router::error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_request",
            "content-type must be application/json",
        );
    }
    let request_headers = request.headers().clone();
    let body_bytes = match read_limited(request, config.gateway.max_body_bytes).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(value) => value,
        Err(error) => {
            return router::error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("invalid JSON: {error}"),
            );
        }
    };
    let requested_model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if requested_model.is_empty() {
        return router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "model is required",
        );
    }
    let Some(combo) = config.combo(&requested_model).cloned() else {
        return router::error(
            StatusCode::NOT_FOUND,
            "model_unavailable",
            format!("model {requested_model} is not a combo"),
        );
    };
    dispatch_combo(
        state,
        &config,
        &request_headers,
        body,
        &combo,
        &requested_model,
        started,
        request_id,
    )
    .await
}

/// whether a combo member's provider has at least one account able to serve now.
fn member_available(
    state: &AppState,
    config: &HubConfig,
    provider: ProviderId,
    model: &str,
) -> bool {
    let now = astral_runtime::rate_limit::now();
    if provider == ProviderId::Custom {
        let Some((slug, _)) = registry::split_custom_model(model, config) else {
            return false;
        };
        let Some(custom) = config.custom_provider(&slug) else {
            return false;
        };
        if !custom.enabled {
            return false;
        }
        let id = format!("custom:{}", custom.id);
        return state.runtime.get(&id).cooldown_until <= now;
    }
    config.accounts_for(provider).iter().any(|account| {
        if !account.enabled {
            return false;
        }
        let runtime = state.runtime.get(&account.id);
        runtime.cooldown_until <= now && account.rate_limited_until.unwrap_or(0) <= now
    })
}

/// try every combo member that currently has an available provider, skipping
/// providers in cooldown / disabled without touching the upstream. only when no
/// member can serve is the fatal error returned to the client.
#[allow(clippy::too_many_arguments)]
async fn dispatch_combo(
    state: Arc<AppState>,
    config: &HubConfig,
    request_headers: &http::HeaderMap,
    body: Value,
    combo: &astral_core::config::Combo,
    requested_model: &str,
    started: Instant,
    request_id: String,
) -> Response<Body> {
    for member in order_combo_members(combo) {
        let (provider, model) = pick_provider(&state, config, &member);
        if !member_available(&state, config, provider, &model) {
            tracing::debug!(
                provider = provider.as_str(),
                model = %model,
                "combo skipping provider in cooldown or disabled"
            );
            continue;
        }
        let mut member_body = body.clone();
        if let Some(object) = member_body.as_object_mut() {
            object.insert("model".to_string(), Value::String(model.clone()));
        }
        let response = dispatch(
            state.clone(),
            config,
            request_headers,
            member_body,
            requested_model,
            None,
            started,
            request_id.clone(),
            Some((provider, model)),
        )
        .await;
        if response.status().is_success() {
            return response;
        }
    }
    router::error(
        StatusCode::SERVICE_UNAVAILABLE,
        "no_provider_available",
        "no provider in this combo is currently available",
    )
}

/// round-robin rotates start member; fallback order unchanged.
fn order_combo_members(combo: &astral_core::config::Combo) -> Vec<String> {
    let mut members = combo.models.clone();
    if combo.strategy == astral_core::config::ComboStrategy::RoundRobin && members.len() > 1 {
        static CURSOR: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
        let map = CURSOR.get_or_init(|| Mutex::new(HashMap::new()));
        let cursor = {
            let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = guard.entry(combo.name.clone()).or_insert(0);
            let value = *entry;
            *entry = value.wrapping_add(1);
            value
        };
        let len = members.len();
        members.rotate_left(cursor % len);
    }
    members
}

/// explicit `provider/` prefix wins, else catalog, else first usable account.
fn pick_provider(state: &AppState, config: &HubConfig, requested: &str) -> (ProviderId, String) {
    if let Some((slug, inner)) = registry::split_custom_model(requested, config) {
        return (ProviderId::Custom, registry::custom_model_id(&slug, &inner));
    }
    if let Some((prefix, rest)) = requested.split_once('/') {
        if let Ok(id) = prefix.parse::<ProviderId>() {
            return (id, rest.to_string());
        }
    }
    for id in registry::PROVIDER_ORDER {
        if state
            .catalog
            .get(id)
            .iter()
            .any(|model| model.id == requested)
        {
            return (id, requested.to_string());
        }
    }
    if state
        .catalog
        .get(ProviderId::Custom)
        .iter()
        .any(|model| model.id == requested)
    {
        return (ProviderId::Custom, requested.to_string());
    }
    for id in registry::PROVIDER_ORDER {
        if config
            .accounts
            .iter()
            .any(|account| account.enabled && account.provider == id)
        {
            return (id, requested.to_string());
        }
    }
    (ProviderId::OpenCode, requested.to_string())
}

/// `forced` pins provider+model; else resolved from catalog and scope.
#[allow(clippy::too_many_arguments)]
async fn dispatch(
    state: Arc<AppState>,
    config: &HubConfig,
    request_headers: &http::HeaderMap,
    mut body: Value,
    requested_model: &str,
    scope: Option<Scope>,
    started: Instant,
    request_id: String,
    forced: Option<(ProviderId, String)>,
) -> Response<Body> {
    let candidates = match registry::resolve_candidates(requested_model, config) {
        Ok(candidates) => candidates,
        Err(error) => {
            return router::error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                error.to_string(),
            )
        }
    };
    let is_forced = forced.is_some();
    let scope_custom = matches!(scope, Some(Scope::Custom(_)));
    // provider-scoped route forces provider and strips its prefix; global route prefers catalog match.
    let (provider, model) = if let Some(target) = forced {
        target
    } else {
        match scope {
            Some(Scope::Provider(id)) => {
                let models = state.catalog.get(id);
                let prefix = format!("{}/", id.as_str());
                let bare = requested_model
                    .strip_prefix(&prefix)
                    .unwrap_or(requested_model);
                // keep form provider advertises (`nvidia/...` prefixed, opencode bare); else keep whole id.
                let resolved = if models.iter().any(|m| m.id == requested_model) {
                    requested_model.to_string()
                } else if models.iter().any(|m| m.id == bare) {
                    bare.to_string()
                } else {
                    requested_model.to_string()
                };
                (id, resolved)
            }
            Some(Scope::Custom(slug)) => {
                // the slug scopes the request; clients normally send the bare
                // model, but tolerate an already-prefixed `<slug>/<model>`.
                let prefixed = format!("{slug}/");
                let model = if requested_model.starts_with(&prefixed) {
                    requested_model.to_string()
                } else {
                    format!("{slug}/{requested_model}")
                };
                (ProviderId::Custom, model)
            }
            None => {
                // a `<slug>/<model>` id for a configured custom endpoint wins before
                // the builtin catalog, since the slug is an explicit namespace.
                if let Some((slug, inner)) = registry::split_custom_model(requested_model, config) {
                    (ProviderId::Custom, registry::custom_model_id(&slug, &inner))
                } else if let Some(id) = registry::PROVIDER_ORDER.into_iter().find(|id| {
                    state
                        .catalog
                        .get(*id)
                        .iter()
                        .any(|m| m.id == requested_model)
                }) {
                    (id, requested_model.to_string())
                } else if candidates.len() == 1 {
                    candidates[0].clone()
                } else {
                    let bare = requested_model
                        .split_once('/')
                        .filter(|(prefix, _)| prefix.parse::<ProviderId>().is_ok())
                        .map(|(_, rest)| rest)
                        .unwrap_or(requested_model);
                    let has = |id: ProviderId| state.catalog.get(id).iter().any(|m| m.id == bare);
                    candidates
                        .iter()
                        .find(|(id, _)| has(*id))
                        .or_else(|| {
                            candidates.iter().find(|(id, _)| {
                                config
                                    .accounts
                                    .iter()
                                    .any(|account| account.enabled && account.provider == *id)
                            })
                        })
                        .cloned()
                        .unwrap_or_else(|| candidates[0].clone())
                }
            }
        }
    };
    // custom endpoints are not built-in providers: the canonical model id is
    // `<slug>/<model>` and the slug identifies which endpoint receives it.
    let mut exclude_other_custom: Vec<String> = Vec::new();
    let (upstream_model, custom_base) = if provider == ProviderId::Custom {
        let Some((slug, inner)) = registry::split_custom_model(&model, config) else {
            return router::error(
                StatusCode::NOT_FOUND,
                "model_unavailable",
                format!("model {model} does not belong to a configured custom provider"),
            );
        };
        let Some(custom) = config.custom_provider(&slug) else {
            return router::error(
                StatusCode::NOT_FOUND,
                "model_unavailable",
                format!("custom provider {slug} is not configured"),
            );
        };
        for other in &config.custom_providers {
            if other.id != slug {
                exclude_other_custom.push(format!("custom:{}", other.id));
            }
        }
        (
            inner,
            Some(custom.base_url.trim_end_matches('/').to_string()),
        )
    } else {
        (model.clone(), None)
    };
    // combo logs member actually tried, not combo name.
    let check_model = if is_forced || scope_custom {
        model.as_str()
    } else {
        requested_model
    };
    if let Some(object) = body.as_object_mut() {
        object.insert("model".to_string(), Value::String(upstream_model));
    }
    // flatten responses-shaped clients to `messages[]` so upstream validation passes.
    astral_providers::shape::normalize_chat_body(&mut body);
    // token saver runs in-process; `x-astral-token-saver: off` opts out per request.
    let saver_off = request_headers
        .get("x-astral-token-saver")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("off"));
    let mut token_config = config.token.clone();
    if saver_off {
        token_config.saver = false;
    }
    let token_applied = crate::token::apply(&mut body, &token_config);
    if !token_applied.is_empty() {
        tracing::debug!(transforms = ?token_applied, provider = %provider.as_str(), "token transforms applied");
    }
    let requested_stream = body.get("stream") == Some(&Value::Bool(true));
    let max_attempts = config.gateway.max_attempts.clamp(1, 6);
    let base = match custom_base {
        Some(base) => base,
        None => registry::provider_base(provider, config),
    };
    // pristine is the automatic-pipeline body (normalized + token-saver applied). it is
    // never mutated: recovery derives smaller representations from it, so a provider
    // switch or failure always starts from the original request.
    let pristine = body;
    let mut attempt = 0u32;
    let mut fell_back_direct = false;
    // deepest recovery round already tried for this request; a 413 only re-enters
    // recovery when a deeper round exists, so the same payload is never resent.
    let mut recovery_round = 0u32;
    // a 413 teaches a tighter ceiling than the configured budget; it is applied to
    // later recovery rounds for this request only, never persisted per account.
    let mut learned_cap: Option<usize> = None;
    // the last real upstream 413, returned when further recovery cannot help.
    let mut last_413: Option<(StatusCode, String, Option<String>)> = None;
    // accounts that already failed this request; acquire skips them so a failure
    // with no cooldown still falls through to the next account in order.
    let mut excluded: Vec<String> = exclude_other_custom;
    // last real upstream failure, returned when no account remains to try.
    let mut last_failure: Option<(StatusCode, String, Option<String>, FailureClass)> = None;

    while attempt < max_attempts {
        attempt += 1;
        let lease = match state
            .runtime
            .acquire_excluding(config, provider, ACCOUNT_WAIT, &excluded)
            .await
        {
            Ok(lease) => lease,
            Err(error) => {
                if let Some((status, text, retry_after, class)) = last_failure.take() {
                    return upstream_error_response(status, &text, retry_after.as_deref(), class);
                }
                // pool config refreshes late; suspension persisted mid-stream may not be visible yet.
                let until = latest_cooldown(&state, config, provider);
                if until > astral_runtime::rate_limit::now() {
                    return cooling_response(StatusCode::TOO_MANY_REQUESTS, until);
                }
                return router::error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "no_account",
                    error.to_string(),
                );
            }
        };
        let account = lease.account().clone();
        let resolved = crate::payload::resolve_budget(
            provider,
            &account,
            config.providers.get(provider),
            config,
        );
        // a previously learned payload ceiling tightens this request's budget.
        let budget = crate::payload::tighten_budget(resolved, learned_cap);
        // the size guard measures the exact serialized body; recovery only runs when
        // it exceeds budget. `allow_recovery` is false when the client opted out with
        // `x-astral-token-saver: off`, so its preference is never silently overridden.
        let allow_recovery = !saver_off;
        let prepared = if config.gateway.payload.enabled {
            match crate::payload::guard(
                &state,
                provider,
                &account,
                &base,
                request_headers,
                &pristine,
                &budget,
                config,
                recovery_round,
                allow_recovery,
            ) {
                Ok(guarded) => {
                    recovery_round = guarded.round;
                    if guarded.recovered {
                        let after = crate::payload::measure_prepared(&guarded.prepared);
                        tracing::info!(
                            target: "payload_recovery",
                            provider = provider.as_str(),
                            model = %model,
                            attempt = guarded.round,
                            after_bytes = after,
                            status = "success",
                            "recovered request payload within budget"
                        );
                    }
                    guarded.prepared
                }
                Err(failure) => {
                    if let Some(message) = model_mismatch(&state, provider, check_model) {
                        return router::error(StatusCode::NOT_FOUND, "model_unavailable", message);
                    }
                    // a real upstream 413 is more informative than our local estimate.
                    if let Some((status, text, retry_after)) = last_413.take() {
                        return upstream_error_response(
                            status,
                            &text,
                            retry_after.as_deref(),
                            FailureClass::Payload,
                        );
                    }
                    return payload_guard_response(
                        provider,
                        &model,
                        &failure,
                        allow_recovery,
                        &state,
                        &request_id,
                        started,
                    );
                }
            }
        } else {
            match prepare(
                &state,
                provider,
                &account,
                &base,
                request_headers,
                &pristine,
            ) {
                Ok(prepared) => prepared,
                Err(error) => {
                    return router::error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        error.to_string(),
                    );
                }
            }
        };
        // never contact unadvertised model: would fail and charge lease.
        if let Some(message) = model_mismatch(&state, provider, check_model) {
            state.logs.publish(
                "log",
                serde_json::json!({
                    "ok": false,
                    "status": 404,
                    "provider": provider.as_str(),
                    "model": check_model,
                    "account_id": "router",
                    "error": message,
                    "latency_ms": started.elapsed().as_millis() as u64,
                }),
            );
            return router::error(StatusCode::NOT_FOUND, "model_unavailable", message);
        }
        let can_fallback_direct = config.warp.fallback_direct
            && config.gateway.default_route == EgressRoute::Auto
            && account.route == EgressRoute::Auto;
        let fallback_route = fell_back_direct && account.route == EgressRoute::Auto;
        let route = if fallback_route {
            EgressRoute::Direct
        } else {
            account.route
        };
        let warp_id = if fallback_route {
            None
        } else {
            account.warp_id.clone()
        };
        let selection = match astral_egress::client::EgressRouter::from_hub(config)
            .select(route, warp_id.as_deref())
        {
            Ok(selection) => selection,
            Err(error) => {
                return router::error(StatusCode::BAD_GATEWAY, "no_egress", error.to_string())
            }
        };
        let egress_label = match &selection {
            RouteSelection::Direct => "direct".to_string(),
            RouteSelection::Warp { id, .. } => id.clone(),
        };
        let egress_kind = match &selection {
            RouteSelection::Direct => "direct",
            RouteSelection::Warp { .. } => "warp",
        };

        let sent_bytes = crate::payload::measure_prepared(&prepared);
        let outcome = send_upstream(
            &state,
            &prepared,
            &selection,
            route,
            warp_id.clone(),
            config.gateway.request_timeout_ms,
        )
        .await;
        match outcome {
            Ok(mut upstream) => {
                let status = upstream.status;
                // a 413 is a payload-size failure, not a transient one: recover a
                // smaller derived request when a deeper round exists, else surface
                // the provider's real error. the same payload is never resent.
                if status.as_u16() == 413 {
                    let retry_after = upstream.header("retry-after").map(str::to_string);
                    let bytes = read_error_body(&mut upstream.body).await;
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    log_request(
                        &state,
                        &request_id,
                        provider,
                        lease.id(),
                        &model,
                        &prepared.upstream_model,
                        &egress_label,
                        status,
                        false,
                        false,
                        attempt,
                        started,
                        None,
                        None,
                        Some(text.clone()),
                    );
                    state.logs.publish(
                        "cooldown",
                        serde_json::json!({
                            "account": lease.id(),
                            "account_label": lease.account().label,
                            "provider": provider.as_str(),
                            "reason": "payload too large",
                            "seconds": 1,
                        }),
                    );
                    tracing::warn!(
                        target: "payload_guard",
                        provider = provider.as_str(),
                        model = %model,
                        actual_bytes = sent_bytes,
                        status = "exceeded",
                        "upstream rejected the request payload size"
                    );
                    let deeper = config.gateway.payload.enabled
                        && allow_recovery
                        && recovery_round < config.gateway.payload.recovery_attempts;
                    if deeper {
                        // force the next round to land below the rejected size.
                        learned_cap = Some(sent_bytes.saturating_sub(1).max(1));
                        recovery_round += 1;
                        last_413 = Some((status, text, retry_after));
                        tracing::info!(
                            target: "payload_recovery",
                            provider = provider.as_str(),
                            model = %model,
                            attempt = recovery_round,
                            before_bytes = sent_bytes,
                            status = "retry",
                            "deriving a smaller request after 413"
                        );
                        drop(upstream);
                        continue;
                    }
                    return upstream_error_response(
                        status,
                        &text,
                        retry_after.as_deref(),
                        FailureClass::Payload,
                    );
                }
                if status.as_u16() >= 400 {
                    let retry_after = upstream.header("retry-after").map(str::to_string);
                    // read the real error body so quota exhaustion is never confused
                    // with a temporary throttle, and the client sees the true reason.
                    let body = read_error_body(&mut upstream.body).await;
                    let text = String::from_utf8_lossy(&body).to_string();
                    let class = classify_failure(status, &text, retry_after.as_deref());
                    let _cooldown =
                        failure_cooldown(&state, &lease, class, retry_after.as_deref()).await;
                    let retry = retries_in_request(
                        class,
                        attempt,
                        max_attempts,
                        all_accounts_cooling(&state, config, provider),
                    );
                    let logged = match retry_after.as_deref() {
                        Some(wait) if !text.is_empty() => {
                            format!("{text} (retry-after: {wait})")
                        }
                        Some(wait) => format!("retry-after: {wait}"),
                        None => text.clone(),
                    };
                    log_request(
                        &state,
                        &request_id,
                        provider,
                        lease.id(),
                        &model,
                        &prepared.upstream_model,
                        &egress_label,
                        status,
                        false,
                        false,
                        attempt,
                        started,
                        None,
                        None,
                        Some(logged),
                    );
                    if retry {
                        drop(upstream);
                        excluded.push(lease.id().to_string());
                        last_failure = Some((status, text, retry_after, class));
                        continue;
                    }
                    return upstream_error_response(status, &text, retry_after.as_deref(), class);
                }
                // 4xx client/model errors never reach here; count the success only.
                state.runtime.mark_response(
                    lease.id(),
                    status.as_u16(),
                    started.elapsed().as_millis() as u64,
                    (None, None),
                    true,
                );
                return finish(
                    &state,
                    upstream,
                    &prepared,
                    requested_stream,
                    provider,
                    lease.id(),
                    egress_label,
                    egress_kind,
                    attempt,
                    request_id,
                    started,
                    &model,
                )
                .await;
            }
            Err(error) => {
                state.runtime.mark_failure(lease.id(), &error);
                excluded.push(lease.id().to_string());
                if !fell_back_direct
                    && can_fallback_direct
                    && matches!(selection, RouteSelection::Warp { .. })
                    && attempt < max_attempts
                {
                    fell_back_direct = true;
                    tracing::warn!(error = %error, "auto route falling back to direct after WARP transport failure");
                    continue;
                }
                if attempt < max_attempts {
                    continue;
                }
                let (status, code) = if error.contains("bridge") {
                    (StatusCode::SERVICE_UNAVAILABLE, "bridge_unavailable")
                } else if error.contains("timed out") || error.contains("timeout") {
                    (StatusCode::GATEWAY_TIMEOUT, "upstream_timeout")
                } else {
                    (StatusCode::BAD_GATEWAY, "upstream_timeout")
                };
                log_request(
                    &state,
                    &request_id,
                    provider,
                    lease.id(),
                    &model,
                    &model,
                    &egress_label,
                    status,
                    false,
                    false,
                    attempt,
                    started,
                    None,
                    None,
                    Some(error.clone()),
                );
                return router::error(status, code, error);
            }
        }
    }
    router::error(
        StatusCode::BAD_GATEWAY,
        "internal",
        "no upstream attempt completed",
    )
}

// `none` when model known or catalog empty (provider is authority).
fn model_mismatch(state: &AppState, provider: ProviderId, requested: &str) -> Option<String> {
    let models = state.catalog.get(provider);
    if models.is_empty() {
        return None;
    }
    if models.iter().any(|model| model.id == requested) {
        return None;
    }
    let prefix = format!("{}/", provider.as_str());
    let bare = requested.strip_prefix(&prefix).unwrap_or(requested);
    if models.iter().any(|model| model.id == bare) {
        return None;
    }
    let available: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
    let sample = available
        .iter()
        .take(3)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "model {requested} is not available on {} (configured models: {sample}, …)",
        provider.as_str()
    ))
}

pub(crate) fn prepare(
    state: &AppState,
    provider: ProviderId,
    account: &Account,
    base: &str,
    headers: &http::HeaderMap,
    body: &Value,
) -> Result<PreparedChat, astral_providers::ProviderError> {
    match provider {
        ProviderId::OpenCode => {
            // the catalog records which native protocol serves each model; chat-native
            // models skip the responses translation layer entirely.
            let raw = body.get("model").and_then(Value::as_str).unwrap_or("");
            let model = raw.strip_prefix("opencode/").unwrap_or(raw).to_string();
            let api = state
                .catalog
                .get(provider)
                .into_iter()
                .find(|entry| entry.id == model)
                .and_then(|entry| entry.api);
            opencode::prepare_chat(account, base, headers, body, api.as_deref())
        }
        ProviderId::Ccode => {
            // ccode free allowance gated on this user-agent.
            let mut prepared = openai::prepare_chat(account, base, body)?;
            prepared
                .headers
                .push(("user-agent".to_string(), "Bun/1.4.2".to_string()));
            Ok(prepared)
        }
        _ => openai::prepare_chat(account, base, body),
    }
}

pub async fn ccode_limits(state: &AppState) -> Result<Value, String> {
    let config = state.config();
    let account = config
        .accounts
        .iter()
        .find(|account| account.enabled && account.provider == ProviderId::Ccode)
        .or_else(|| {
            config
                .accounts
                .iter()
                .find(|account| account.provider == ProviderId::Ccode)
        })
        .ok_or_else(|| "no ccode account".to_string())?;
    ccode_limits_for(state, account).await
}

pub async fn ccode_limits_for(state: &AppState, account: &Account) -> Result<Value, String> {
    let base = registry::provider_base(ProviderId::Ccode, &state.config());
    let url = format!("{}/limits", base.trim_end_matches('/'));
    let request = EgressRequest::new(Method::GET, url)
        .route(account.route, account.warp_id.clone())
        .timeout(Duration::from_secs(20))
        .header(
            "authorization",
            format!("Bearer {}", account.credential.expose()),
        )
        .header("accept", "application/json")
        .header("user-agent", "Bun/1.4.2");
    let response = state
        .egress
        .send(request)
        .await
        .map_err(|e| e.to_string())?;
    if !(200..300).contains(&response.status.as_u16()) {
        return Err(format!("status {}", response.status));
    }
    let body = collect_hyper(response).await?;
    serde_json::from_slice::<Value>(&body).map_err(|e| e.to_string())
}

/// compact usage summary for the three ccode quota windows.
pub fn ccode_usage_line(value: &Value) -> String {
    let window = |key: &str, label: &str| -> Option<String> {
        let w = value.get("windows")?.get(key)?;
        let used = w.get("used")?.as_f64()?;
        let limit = w.get("limit")?.as_f64()?;
        Some(format!("{label} {used:.2}/{limit:.2}"))
    };
    let parts: Vec<String> = [
        window("five_hour", "5h"),
        window("weekly", "wk"),
        window("monthly", "mo"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        String::new()
    } else {
        parts.join(" · ")
    }
}

/// when a ccode quota window is exhausted (or `limited` names one), the instant
/// (unix ms) at which that window resets. used by the daemon to bench the account
/// until the allowance returns instead of hammering a refused endpoint.
pub fn ccode_limit_until(value: &Value) -> Option<i64> {
    let now = astral_runtime::rate_limit::now();
    let limited = value.get("limited").filter(|v| !v.is_null());
    let windows = value.get("windows")?.as_object()?;
    let mut soonest: Option<i64> = None;
    for (key, window) in windows {
        let used = window.get("used").and_then(Value::as_f64).unwrap_or(0.0);
        let limit = window.get("limit").and_then(Value::as_f64).unwrap_or(0.0);
        let exhausted = limit > 0.0 && used >= limit;
        let named = limited.is_some_and(|named| {
            named.as_str() == Some(key.as_str())
                || named
                    .get("window")
                    .and_then(Value::as_str)
                    .is_some_and(|named_window| named_window == key)
        });
        if !exhausted && !named {
            continue;
        }
        if let Some(reset) = window
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(parse_iso8601_ms)
        {
            if reset > now {
                soonest = Some(soonest.map_or(reset, |current: i64| current.min(reset)));
            }
        }
    }
    soonest
}

/// parse an ISO 8601 UTC timestamp like `2027-01-06T15:31:20.663Z` into unix ms.
fn parse_iso8601_ms(value: &str) -> Option<i64> {
    let rest = value.trim_end_matches('Z');
    let (date, time) = rest.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let time = time.split('.').next().unwrap_or(time);
    let mut time_parts = time.split(':');
    let hour: u32 = time_parts.next()?.parse().ok()?;
    let minute: u32 = time_parts.next()?.parse().ok()?;
    let second: u32 = time_parts.next().unwrap_or("0").parse().ok()?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour as i64 * 3_600 + minute as i64 * 60 + second as i64) * 1_000)
}

enum UpBody {
    Bridge(BridgeBody),
    Hyper(EgressResponse),
}

impl UpBody {
    async fn next(&mut self) -> Result<Option<Bytes>, String> {
        match self {
            Self::Bridge(body) => body.next_chunk().await.map_err(|error| error.to_string()),
            Self::Hyper(response) => match response.body.frame().await {
                None => Ok(None),
                Some(Ok(frame)) => Ok(frame.into_data().ok()),
                Some(Err(error)) => Err(error.to_string()),
            },
        }
    }
}

struct Upstream {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: UpBody,
}

impl Upstream {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

async fn send_upstream(
    state: &Arc<AppState>,
    prepared: &PreparedChat,
    selection: &RouteSelection,
    route: EgressRoute,
    warp_id: Option<String>,
    timeout_ms: u64,
) -> Result<Upstream, String> {
    let timeout = Duration::from_millis(timeout_ms.max(1_000));
    match prepared.transport {
        Transport::Bridge => {
            let client = state
                .bridge_client()
                .await
                .ok_or_else(|| "bridge unavailable".to_string())?;
            let mut request = BridgeRequest::new("POST", prepared.url.clone())
                .headers(prepared.headers.clone())
                .body(prepared.body.clone())
                .timeout(timeout);
            if let RouteSelection::Warp { address, .. } = selection {
                request = request.proxy(Some(format!("http://{address}")));
            }
            let response = client
                .request(request)
                .await
                .map_err(|error| format!("bridge: {error}"))?;
            Ok(Upstream {
                status: StatusCode::from_u16(response.status).unwrap_or(StatusCode::BAD_GATEWAY),
                headers: response.headers,
                body: UpBody::Bridge(response.body),
            })
        }
        Transport::Egress => {
            let mut request = EgressRequest::new(Method::POST, prepared.url.clone())
                .body(prepared.body.clone())
                .route(route, warp_id)
                .timeout(timeout);
            for (name, value) in &prepared.headers {
                request = request.header(name.clone(), value.clone());
            }
            let response = state
                .egress
                .send(request)
                .await
                .map_err(|error| error.to_string())?;
            Ok(Upstream {
                status: response.status,
                headers: header_pairs(&response.headers),
                body: UpBody::Hyper(response),
            })
        }
    }
}

fn header_pairs(headers: &http::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_string(), value.to_string()))
        })
        .collect()
}

fn latest_cooldown(state: &AppState, config: &HubConfig, provider: ProviderId) -> i64 {
    let now = astral_runtime::rate_limit::now();
    config
        .accounts_for(provider)
        .iter()
        .filter(|account| account.enabled || account.auto_disabled == Some(true))
        .map(|account| {
            let runtime = state.runtime.get(&account.id);
            runtime
                .cooldown_until
                .max(account.rate_limited_until.unwrap_or(0))
        })
        .filter(|until| *until > now)
        .max()
        .unwrap_or(0)
}

fn all_accounts_cooling(state: &AppState, config: &HubConfig, provider: ProviderId) -> bool {
    let now = astral_runtime::rate_limit::now();
    let accounts: Vec<Account> = config
        .accounts_for(provider)
        .into_iter()
        .filter(|account| account.enabled || account.auto_disabled == Some(true))
        .collect();
    !accounts.is_empty()
        && accounts.iter().all(|account| {
            let runtime = state.runtime.get(&account.id);
            runtime.cooldown_until > now || account.rate_limited_until.unwrap_or(0) > now
        })
}

/// how a failed upstream response should affect the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureClass {
    /// the credential was rejected; the account cannot recover by waiting a moment.
    Auth,
    /// the provider is unavailable or refuses service right now (402/403/503);
    /// bench the account for 30 minutes so the next account is used immediately.
    ProviderDown,
    /// a provider free-allowance window that resets at a known absolute time; persist
    /// the suspension until that exact time so the wait survives restarts.
    FreeLimit { reset_at_ms: i64 },
    /// a quota exhaustion without a reset time; the account is benched for the
    /// 24h fallback window so it is not hammered.
    Quota,
    /// the request body exceeded the provider's limit; only a smaller payload helps.
    Payload,
    /// a temporary throttle; honor retry-after, keep it in memory only.
    RateLimit,
    /// upstream 5xx; a brief in-memory cooldown, safe to retry.
    Transient,
    /// a client/model error; never counts against the account.
    Client,
}

/// true when the upstream names a real usage/quota exhaustion. a free-limit refusal
/// arrives as 429, so the status alone cannot tell it apart from a brief throttle.
fn quota_exhausted(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    const MARKERS: [&str; 11] = [
        "freeusagelimiterror",
        "freelimitgoactiveerror",
        "free_tier_limit_reached",
        "budgetlimiterror",
        "gousagelimiterror",
        "insufficient_quota",
        "quota exceeded",
        "usage limit",
        "balance is empty",
        "insufficient balance",
        "out of credits",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// parse the absolute reset time a provider names in a quota refusal, as unix ms.
///
/// tokenharbor: "Your next rolling 7-day period starts on 15 Dec 2026 at 22:50 UTC"
/// the day/month/year/hour/minute tokens are read in any order within the sentence,
/// and the month name decides the field, so a day-first or month-first date both work.
/// returns none when no date is present, so an unparseable message stays a generic quota.
fn parse_reset_at(body: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    // find "<day> <Mon> <year>" (tokenharbor's form) or "<Mon> <day>, <year>".
    let tokens: Vec<&str> = body
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == ','))
        .filter(|token| !token.is_empty())
        .collect();
    let mut date: Option<(i64, u32, u32)> = None;
    for window in tokens.windows(3) {
        let lower: Vec<String> = window.iter().map(|t| t.to_ascii_lowercase()).collect();
        // day month year
        if let (Ok(day), Some(month), Ok(year)) = (
            lower[0].parse::<u32>(),
            MONTHS.iter().position(|m| lower[1].starts_with(m)),
            lower[2].trim_end_matches(',').parse::<i64>(),
        ) {
            if (1..=31).contains(&day) && (2000..=2100).contains(&year) {
                date = Some((year, month as u32 + 1, day));
                break;
            }
        }
        // month day, year
        if let (Some(month), Ok(day), Ok(year)) = (
            MONTHS.iter().position(|m| lower[0].starts_with(m)),
            lower[1].trim_end_matches(',').parse::<u32>(),
            lower[2].trim_end_matches(',').parse::<i64>(),
        ) {
            if (1..=31).contains(&day) && (2000..=2100).contains(&year) {
                date = Some((year, month as u32 + 1, day));
                break;
            }
        }
    }
    let (year, month, day) = date?;
    // time: the first "HH:mm" pair, plus a 12h am/pm suffix when present.
    let time_tokens: Vec<&str> = body
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == ':'))
        .collect();
    let mut hour: Option<u32> = None;
    let mut minute: Option<u32> = None;
    for (index, token) in time_tokens.iter().enumerate() {
        let Some((h, m)) = token.split_once(':') else {
            continue;
        };
        let (Ok(h), Ok(m)) = (h.parse::<u32>(), m.parse::<u32>()) else {
            continue;
        };
        if h > 23 || m > 59 {
            continue;
        }
        let mut h = h;
        let suffix = time_tokens
            .get(index + 1)
            .map(|next| next.to_ascii_lowercase())
            .unwrap_or_default();
        if suffix == "pm" && h < 12 {
            h += 12;
        } else if suffix == "am" && h == 12 {
            h = 0;
        }
        hour = Some(h);
        minute = Some(m);
        break;
    }
    let hour = hour?;
    let minute = minute?;
    Some(epoch_ms(year, month, day, hour, minute))
}

/// unix milliseconds for a utc civil datetime, from days since the epoch.
fn epoch_ms(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour as i64 * 3_600 + minute as i64 * 60;
    seconds * 1_000
}

/// inverse of the civil_from_days algorithm (howard hinnant), for a utc date.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// the civil date for a count of days since the unix epoch.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

/// a human utc stamp for the suspension reason, e.g. "15 Dec 2026 22:50 UTC".
fn format_utc(ms: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let seconds = ms.div_euclid(1_000);
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{day:02} {} {year} {:02}:{:02} UTC",
        MONTHS[(month.saturating_sub(1)) as usize],
        rem / 3_600,
        (rem % 3_600) / 60
    )
}

/// a parseable reset time for a quota refusal: tokenharbor's dated message, an
/// exact retry-after header (delta seconds or http date), or a retryAfterMs field.
fn reset_at_from_refusal(body: &str, retry_after: Option<&str>, now: i64) -> Option<i64> {
    parse_reset_at(body)
        .or_else(|| retry_after.and_then(|value| retry_after_at(value, now)))
        .or_else(|| body_retry_after_ms(body).map(|ms| now.saturating_add(ms)))
}

/// parse a retry-after value into an absolute unix-ms instant; accepts delta
/// seconds or an http-date as defined for the header.
fn retry_after_at(value: &str, now: i64) -> Option<i64> {
    if let Some(seconds) = retry_after_seconds(Some(value)) {
        return Some(now.saturating_add(seconds.saturating_mul(1_000)));
    }
    parse_http_date(value.trim())
}

/// parse an http-date such as `Wed, 21 Oct 2026 07:28:00 GMT` into unix ms.
fn parse_http_date(value: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let tokens: Vec<&str> = value
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|token| !token.is_empty())
        .collect();
    let mut date: Option<(i64, u32, u32)> = None;
    for window in tokens.windows(3) {
        let lower: Vec<String> = window.iter().map(|t| t.to_ascii_lowercase()).collect();
        if let (Ok(day), Some(month), Ok(year)) = (
            lower[0].parse::<u32>(),
            MONTHS.iter().position(|m| lower[1].starts_with(m)),
            lower[2].parse::<i64>(),
        ) {
            if (1..=31).contains(&day) && (2000..=2100).contains(&year) {
                date = Some((year, month as u32 + 1, day));
                break;
            }
        }
    }
    let (year, month, day) = date?;
    let time = tokens.iter().find_map(|token| {
        let mut parts = token.split(':');
        let hour: u32 = parts.next()?.parse().ok()?;
        let minute: u32 = parts.next()?.parse().ok()?;
        let second: u32 = parts.next()?.parse().ok()?;
        if parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        Some((hour, minute, second))
    })?;
    Some(epoch_ms(year, month, day, time.0, time.1) + i64::from(time.2) * 1_000)
}

/// a `retryAfterMs` (or snake_case) number anywhere in the json error body.
fn body_retry_after_ms(body: &str) -> Option<i64> {
    fn find(value: &Value) -> Option<i64> {
        match value {
            Value::Object(map) => {
                let direct = map
                    .get("retryAfterMs")
                    .or_else(|| map.get("retry_after_ms"))
                    .and_then(Value::as_i64)
                    .filter(|ms| *ms > 0);
                direct.or_else(|| map.values().find_map(find))
            }
            Value::Array(items) => items.iter().find_map(find),
            _ => None,
        }
    }
    find(&serde_json::from_str::<Value>(body).ok()?)
}

/// classify an error so a rejection is never mistaken for a dead account. a quota body
/// with a named reset date gets its own persistent class; any other 429 is a temporary
/// throttle absorbed within the request.
fn classify_failure(status: StatusCode, body: &str, retry_after: Option<&str>) -> FailureClass {
    match status.as_u16() {
        401 => FailureClass::Auth,
        // the provider refuses service right now: bench the account for 30 minutes
        // so the next account in order is used instead of retrying it.
        402 | 403 | 503 => FailureClass::ProviderDown,
        413 => FailureClass::Payload,
        429 => {
            let now = astral_runtime::rate_limit::now();
            let reset = reset_at_from_refusal(body, retry_after, now);
            if quota_exhausted(body) {
                match reset {
                    Some(reset_at_ms) => FailureClass::FreeLimit { reset_at_ms },
                    // no reset in the refusal: fall back to the 24h account cooldown.
                    None => FailureClass::Quota,
                }
            } else if let Some(reset_at_ms) = parse_reset_at(body) {
                FailureClass::FreeLimit { reset_at_ms }
            } else {
                FailureClass::RateLimit
            }
        }
        code if code >= 500 => FailureClass::Transient,
        _ => FailureClass::Client,
    }
}

/// apply the cooldown that matches the failure class. only a rejected credential is
/// persisted; a rate limit or 5xx is a short in-memory cooldown so an upstream 429 can
/// never bench an account for a day or block the next request.
async fn failure_cooldown(
    state: &Arc<AppState>,
    lease: &astral_runtime::pool::AccountLease,
    class: FailureClass,
    retry_after: Option<&str>,
) -> Option<i64> {
    let provider = lease.account().provider;
    let now = astral_runtime::rate_limit::now();
    let (until, persist, reason) = match class {
        FailureClass::Auth => (now + DAILY_MS, true, "auth rejected".to_string()),
        // provider refused service (402/403/503): bench for 30 minutes so the
        // next account in order takes over immediately.
        FailureClass::ProviderDown => (
            now + PROVIDER_DOWN_COOLDOWN_MS,
            false,
            "provider unavailable".to_string(),
        ),
        // a provider free-allowance window with a named reset time; persist the
        // suspension until that exact instant so the wait survives restarts.
        FailureClass::FreeLimit { reset_at_ms } => {
            // guard against clock skew: don't set a deadline in the past.
            let until = reset_at_ms.max(now + 60_000);
            let reason = format!("free allowance resets at {}", format_utc(reset_at_ms));
            (until, true, reason)
        }
        // a quota exhaustion without a reset instant: use the 24h fallback and
        // persist it as a free-limit style suspension so it survives restarts.
        FailureClass::Quota => {
            let until = now + DAILY_MS;
            (
                until,
                true,
                format!("free allowance resets at {}", format_utc(until)),
            )
        }
        // a 413 is about this payload, not the account: never cool it down.
        FailureClass::Payload => return None,
        FailureClass::RateLimit => {
            let wait = retry_after
                .and_then(|value| retry_after_at(value, now))
                .map(|until| (until - now).max(1))
                .unwrap_or(500)
                // keep the wait inside the acquire deadline so a retry can absorb a
                // brief throttle instead of sleeping out the request.
                .clamp(100, 5_000);
            (now + wait, false, "temporary rate limit".to_string())
        }
        FailureClass::Transient => (
            now + TRANSIENT_COOLDOWN_MS,
            false,
            "upstream error".to_string(),
        ),
        FailureClass::Client => return None,
    };
    state.runtime.cool_down(lease.id(), until, &reason);
    let seconds = (((until - now).max(1) + 999) / 1000) as u64;
    state.logs.publish(
        "cooldown",
        serde_json::json!({
            "account": lease.id(),
            "account_label": lease.account().label,
            "provider": provider.as_str(),
            "reason": reason,
            "seconds": seconds,
            "until": until,
        }),
    );
    state.runtime.mark_failure(
        lease.id(),
        &format!("{reason} (HTTP {})", class_status(class)),
    );
    if persist && provider != ProviderId::Custom {
        let id = lease.id().to_string();
        match state
            .store
            .suspend_account(&id, until, reason.clone())
            .await
        {
            Ok(_) => tracing::warn!(
                account = %id,
                provider = provider.as_str(),
                until,
                %reason,
                "account suspended until cooldown expiry"
            ),
            Err(error) => tracing::warn!(
                account = %id,
                %error,
                "could not persist account suspension"
            ),
        }
    }
    Some(until)
}

fn class_status(class: FailureClass) -> u16 {
    match class {
        FailureClass::Auth => 401,
        FailureClass::ProviderDown => 503,
        FailureClass::FreeLimit { .. } | FailureClass::Quota | FailureClass::RateLimit => 429,
        FailureClass::Payload => 413,
        FailureClass::Transient => 503,
        FailureClass::Client => 400,
    }
}

/// whether a failure is retried inside the same request. a quota refusal is never
/// retried because the window outlives the request and retrying only hammers it.
fn retries_in_request(
    class: FailureClass,
    attempt: u32,
    max_attempts: u32,
    all_cooling: bool,
) -> bool {
    if attempt >= max_attempts {
        return false;
    }
    match class {
        // a temporary throttle or 5xx retries on the next account; the failed
        // account is excluded for this request and short-cooled.
        FailureClass::RateLimit | FailureClass::Transient => true,
        // a free-allowance window or a named/named-less quota is an account
        // failure: fall through to the next account in order.
        FailureClass::FreeLimit { .. } | FailureClass::Quota => true,
        // provider unavailable: try the next account in order.
        FailureClass::ProviderDown => true,
        FailureClass::Auth => !all_cooling,
        // a payload failure never retries the same payload; a client/model error
        // is not the account's fault and another account would fail identically.
        FailureClass::Payload | FailureClass::Client => false,
    }
}

fn retry_after_seconds(value: Option<&str>) -> Option<i64> {
    value
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|seconds| *seconds > 0)
}

/// return the upstream error body to the client, preserving status and retry-after,
/// instead of masking it behind a generic cooling message.
fn upstream_error_response(
    status: StatusCode,
    body: &str,
    retry_after: Option<&str>,
    class: FailureClass,
) -> Response<Body> {
    let text: String = body.chars().take(2_000).collect();
    let message = if text.trim().is_empty() {
        "upstream request failed".to_string()
    } else {
        text
    };
    let code = match class {
        FailureClass::Auth => "unauthorized",
        FailureClass::ProviderDown => "provider_unavailable",
        FailureClass::FreeLimit { .. } | FailureClass::Quota | FailureClass::RateLimit => {
            "rate_limited"
        }
        FailureClass::Payload => "payload_too_large",
        FailureClass::Transient => "upstream_error",
        FailureClass::Client => "invalid_request",
    };
    let mut response = router::error(status, code, message);
    if let Some(retry_after) = retry_after {
        if let Ok(value) = http::HeaderValue::from_str(retry_after) {
            response.headers_mut().insert("retry-after", value);
        }
    }
    response
}

/// return a clear, structured 413 when the payload cannot be made safe. the message
/// names the provider/model, the measured size, the safe limit and whether recovery
/// ran, so the client can shorten the conversation instead of retrying blindly.
fn payload_guard_response(
    provider: ProviderId,
    model: &str,
    failure: &crate::payload::PayloadFailure,
    allow_recovery: bool,
    state: &Arc<AppState>,
    request_id: &str,
    started: Instant,
) -> Response<Body> {
    let attempted = if allow_recovery {
        format!("{} recovery attempt(s)", failure.attempts)
    } else {
        "none (token saver disabled by request header)".to_string()
    };
    let message = format!(
        "request payload for {}/{} is {} bytes, above the {} byte safe limit; recovery: {}. \
         shorten the conversation or attachments, start a new session, or raise the provider limit.",
        provider.as_str(),
        model,
        failure.actual_bytes,
        failure.safe_limit_bytes,
        attempted
    );
    tracing::warn!(
        target: "payload_guard",
        provider = provider.as_str(),
        model = %model,
        actual_bytes = failure.actual_bytes,
        safe_limit_bytes = failure.safe_limit_bytes,
        attempts = failure.attempts,
        recovery = allow_recovery,
        status = "exceeded",
        "payload could not be reduced within budget"
    );
    log_request(
        state,
        request_id,
        provider,
        "router",
        model,
        model,
        "local",
        StatusCode::PAYLOAD_TOO_LARGE,
        false,
        false,
        0,
        started,
        None,
        None,
        Some(message.clone()),
    );
    router::error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
}

/// read a bounded error body so the cooldown decision and the client message reflect
/// the real upstream reason (quota vs temporary throttle).
async fn read_error_body(body: &mut UpBody) -> Bytes {
    const MAX_ERROR_BODY: usize = 64 * 1024;
    let mut out = BytesMut::new();
    while let Ok(Some(chunk)) = body.next().await {
        let remaining = MAX_ERROR_BODY.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    out.freeze()
}

fn cooling_response(status: StatusCode, until: i64) -> Response<Body> {
    let seconds = (((until - astral_runtime::rate_limit::now()).max(1) + 999) / 1000).to_string();
    let code = if status == StatusCode::TOO_MANY_REQUESTS {
        "rate_limited"
    } else {
        "accounts_cooling"
    };
    let http_status = if status == StatusCode::TOO_MANY_REQUESTS {
        StatusCode::TOO_MANY_REQUESTS
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let mut response = router::error(http_status, code, "all accounts are cooling down");
    if let Ok(value) = http::HeaderValue::from_str(&seconds) {
        response.headers_mut().insert("retry-after", value);
    }
    response
}

#[allow(clippy::too_many_arguments)]
async fn finish(
    state: &Arc<AppState>,
    mut upstream: Upstream,
    prepared: &PreparedChat,
    requested_stream: bool,
    provider: ProviderId,
    account_id: &str,
    egress_label: String,
    egress_kind: &str,
    attempt: u32,
    request_id: String,
    started: Instant,
    model: &str,
) -> Response<Body> {
    let status = upstream.status;
    let upstream_content_type = upstream.header("content-type").unwrap_or("").to_string();
    if status.as_u16() >= 400 {
        let body = collect_upstream(&mut upstream.body)
            .await
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&body)
            .chars()
            .take(500)
            .collect::<String>();
        log_request(
            state,
            &request_id,
            provider,
            account_id,
            model,
            &prepared.upstream_model,
            &egress_label,
            status,
            false,
            false,
            attempt,
            started,
            None,
            None,
            Some(text.clone()),
        );
        return router::error(
            status,
            if status == StatusCode::TOO_MANY_REQUESTS {
                "rate_limited"
            } else {
                "internal"
            },
            text,
        );
    }

    if !requested_stream {
        let body = match collect_upstream(&mut upstream.body).await {
            Ok(body) => body,
            Err(error) => return router::error(StatusCode::BAD_GATEWAY, "internal", error),
        };
        let mut value = {
            // decide by content, not header: upstream may answer sse or json regardless of `stream`.
            let sse = upstream_content_type.contains("text/event-stream") || looks_like_sse(&body);
            if prepared.stream == astral_providers::StreamKind::Responses {
                let collected = astral_providers::shape::collect_responses_stream(&body);
                // a translated upstream failure is surfaced as an error, never a fake completion.
                if collected.get("choices").is_none() {
                    if let Some(message) = collected
                        .get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(Value::as_str)
                    {
                        log_request(
                            state,
                            &request_id,
                            provider,
                            account_id,
                            model,
                            &prepared.upstream_model,
                            &egress_label,
                            status,
                            false,
                            false,
                            attempt,
                            started,
                            None,
                            None,
                            Some(message.to_string()),
                        );
                        return router::error(StatusCode::BAD_GATEWAY, "upstream_error", message);
                    }
                }
                collected
            } else if sse {
                astral_providers::shape::collect_stream(&body, &prepared.renames)
            } else {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(value) => value,
                    Err(error) => {
                        return router::error(
                            StatusCode::BAD_GATEWAY,
                            "internal",
                            format!("invalid upstream JSON: {error}"),
                        )
                    }
                }
            }
        };
        astral_providers::shape::restore_payload(&mut value, &prepared.renames);
        let (prompt, completion) = usage_tokens(&value);
        state.runtime.mark_usage(account_id, prompt, completion);
        log_request(
            state,
            &request_id,
            provider,
            account_id,
            model,
            &prepared.upstream_model,
            &egress_label,
            status,
            true,
            false,
            attempt,
            started,
            prompt,
            completion,
            None,
        );
        let mut response = router::json(StatusCode::OK, value);
        add_upstream_headers(
            &mut response,
            provider,
            &egress_label,
            egress_kind,
            account_id,
            attempt,
        );
        return response;
    }

    let transform = !prepared.renames.is_empty();
    let stream = if prepared.stream == astral_providers::StreamKind::Responses {
        Either::Left(responses_stream(
            upbody_stream(upstream.body),
            prepared.renames.clone(),
        ))
    } else {
        Either::Right(transformed_stream(
            upstream.body,
            prepared.renames.clone(),
            transform,
        ))
    };
    let body = Body::new(StreamBody::new(stream));
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .header("x-accel-buffering", "no")
        .body(body)
        .expect("valid response");
    add_upstream_headers(
        &mut response,
        provider,
        &egress_label,
        egress_kind,
        account_id,
        attempt,
    );
    log_request(
        state,
        &request_id,
        provider,
        account_id,
        model,
        &prepared.upstream_model,
        &egress_label,
        status,
        true,
        true,
        attempt,
        started,
        None,
        None,
        None,
    );
    response
}

/// render non-stream completion as one sse `data:` event + `[DONE]`.
fn sse_from_completion(value: &Value) -> String {
    let payload = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
    format!("data: {payload}\n\ndata: [DONE]\n\n")
}

fn usage_tokens(value: &Value) -> (Option<u64>, Option<u64>) {
    let usage = value.get("usage");
    let prompt = usage
        .and_then(|usage| usage.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let completion = usage
        .and_then(|usage| usage.get("completion_tokens"))
        .and_then(Value::as_u64);
    (prompt, completion)
}

fn add_upstream_headers(
    response: &mut Response<Body>,
    provider: ProviderId,
    egress: &str,
    egress_kind: &str,
    account_id: &str,
    attempt: u32,
) {
    let headers = response.headers_mut();
    headers.insert(
        "x-astral-provider",
        http::HeaderValue::from_str(provider.as_str())
            .unwrap_or_else(|_| http::HeaderValue::from_static("unknown")),
    );
    if let Ok(value) = http::HeaderValue::from_str(egress) {
        headers.insert("x-astral-egress", value);
    }
    if let Ok(value) = http::HeaderValue::from_str(egress_kind) {
        headers.insert("x-astral-egress-kind", value);
    }
    let account = if account_id.is_empty() {
        "unknown"
    } else {
        account_id
    };
    if let Ok(value) = http::HeaderValue::from_str(account) {
        headers.insert("x-astral-account", value);
    }
    headers.insert(
        "x-astral-attempt",
        http::HeaderValue::from_str(&attempt.to_string())
            .unwrap_or_else(|_| http::HeaderValue::from_static("1")),
    );
}

/// sniff first non-whitespace byte; independent of possibly lying content-type.
fn looks_like_sse(bytes: &[u8]) -> bool {
    match bytes.iter().find(|byte| !byte.is_ascii_whitespace()) {
        Some(first) => *first != b'{' && *first != b'[',
        None => true,
    }
}

fn upbody_stream(body: UpBody) -> impl Stream<Item = Result<Bytes, String>> {
    stream::unfold(Some(body), |state| async move {
        let mut body = state?;
        match body.next().await {
            Ok(Some(chunk)) => Some((Ok(chunk), Some(body))),
            Ok(None) => None,
            Err(error) => Some((Err(error), None)),
        }
    })
}

fn transformed_stream(
    body: UpBody,
    renames: BTreeMap<String, String>,
    transform: bool,
) -> impl Stream<Item = Result<Frame<Bytes>, std::io::Error>> {
    translate_stream(upbody_stream(body), renames, transform)
}

/// responses-api stream folded to chat sse; tool names restored by `translate_stream`.
fn responses_stream<S>(
    source: S,
    renames: BTreeMap<String, String>,
) -> impl Stream<Item = Result<Frame<Bytes>, std::io::Error>>
where
    S: Stream<Item = Result<Bytes, String>>,
{
    use astral_providers::shape::{ResponsesToChat, SseParser};
    struct State<S> {
        source: std::pin::Pin<Box<S>>,
        parser: SseParser,
        received: usize,
        state: ResponsesToChat,
        done: bool,
        // buffered output waiting to be sent as the next frame.
        pending: std::collections::VecDeque<String>,
        eof: bool,
    }
    stream::unfold(
        State {
            source: Box::pin(source),
            parser: SseParser::new(),
            received: 0,
            state: ResponsesToChat::with_renames(renames),
            done: false,
            pending: std::collections::VecDeque::new(),
            eof: false,
        },
        |mut state: State<S>| async move {
            loop {
                if let Some(next) = state.pending.pop_front() {
                    return Some((Ok(Frame::data(Bytes::from(next))), state));
                }
                if state.eof {
                    // drain any trailing partial event, then close the stream.
                    for payload in state.parser.finish() {
                        if payload.is_empty() || payload == "[DONE]" {
                            continue;
                        }
                        if let Ok(value) = serde_json::from_str::<Value>(&payload) {
                            let emitted = state.state.feed(&value);
                            if !emitted.is_empty() {
                                state.pending.push_back(emitted);
                            }
                        }
                    }
                    let emitted = state.state.finish();
                    if emitted.is_empty() {
                        return None;
                    }
                    state.pending.push_back(emitted);
                    state.eof = false;
                    state.done = true;
                    continue;
                }
                if state.done {
                    return None;
                }
                match state.source.next().await {
                    Some(Ok(chunk)) => {
                        state.received += chunk.len();
                        if state.received > MAX_UPSTREAM_BODY {
                            state.done = true;
                            return Some((Err(std::io::Error::other("stream too large")), state));
                        }
                        for payload in state.parser.push(&chunk) {
                            if payload.is_empty() || payload == "[DONE]" {
                                continue;
                            }
                            if let Ok(value) = serde_json::from_str::<Value>(&payload) {
                                let emitted = state.state.feed(&value);
                                if !emitted.is_empty() {
                                    state.pending.push_back(emitted);
                                }
                            }
                        }
                    }
                    Some(Err(error)) => {
                        // upstream transport failed mid-stream: emit a clean error and terminate.
                        state.done = true;
                        return Some((Err(std::io::Error::other(error)), state));
                    }
                    None => {
                        state.eof = true;
                    }
                }
            }
        },
    )
}

/// framing chosen from first bytes, not content-type; stream always terminates.
fn translate_stream<S>(
    source: S,
    renames: BTreeMap<String, String>,
    transform: bool,
) -> impl Stream<Item = Result<Frame<Bytes>, std::io::Error>>
where
    S: Stream<Item = Result<Bytes, String>>,
{
    struct State<S> {
        source: std::pin::Pin<Box<S>>,
        buffer: BytesMut,
        received: usize,
        renames: BTreeMap<String, String>,
        transform: bool,
        done: bool,
        // none until first byte; `some(true)` = sse, `some(false)` = single json.
        sse: Option<bool>,
    }
    stream::unfold(
        State {
            source: Box::pin(source),
            buffer: BytesMut::new(),
            received: 0,
            renames,
            transform,
            done: false,
            sse: None,
        },
        |mut state| async move {
            loop {
                if state.sse.is_none()
                    && (state.buffer.iter().any(|byte| !byte.is_ascii_whitespace()) || state.done)
                {
                    state.sse = Some(looks_like_sse(&state.buffer));
                }

                match state.sse {
                    Some(false) => {
                        // terminal guard: without it this arm returns empty frames forever.
                        if state.done && state.buffer.is_empty() {
                            return None;
                        }
                        if !state.done {
                            match state.source.next().await {
                                Some(Ok(chunk)) => {
                                    state.received += chunk.len();
                                    if state.received > MAX_UPSTREAM_BODY {
                                        return Some((
                                            Err(std::io::Error::other("stream too large")),
                                            state,
                                        ));
                                    }
                                    state.buffer.extend_from_slice(&chunk);
                                    continue;
                                }
                                Some(Err(error)) => {
                                    return Some((Err(std::io::Error::other(error)), state))
                                }
                                None => {
                                    state.done = true;
                                    continue;
                                }
                            }
                        }
                        let raw = state.buffer.split();
                        let text = String::from_utf8_lossy(&raw).to_string();
                        let rendered = match serde_json::from_str::<Value>(&text) {
                            Ok(mut value) => {
                                astral_providers::shape::restore_payload(
                                    &mut value,
                                    &state.renames,
                                );
                                sse_from_completion(&value)
                            }
                            // not json after all: pass the bytes through instead of dropping the answer.
                            Err(_) => text,
                        };
                        return Some((Ok(Frame::data(Bytes::from(rendered))), state));
                    }
                    _ => {
                        if state.done && state.buffer.is_empty() {
                            return None;
                        }
                        let mut line = None;
                        if let Some(index) = state.buffer.iter().position(|byte| *byte == b'\n') {
                            let raw = state.buffer.split_to(index + 1);
                            line = Some(raw);
                        } else if state.done {
                            line = Some(state.buffer.split());
                        }
                        if let Some(raw) = line {
                            if !state.transform {
                                return Some((
                                    Ok(Frame::data(Bytes::copy_from_slice(&raw))),
                                    state,
                                ));
                            }
                            let text = String::from_utf8_lossy(&raw).to_string();
                            let transformed =
                                astral_providers::shape::sse_line(&text, &state.renames);
                            return Some((Ok(Frame::data(Bytes::from(transformed))), state));
                        }
                        match state.source.next().await {
                            Some(Ok(chunk)) => {
                                state.received += chunk.len();
                                if state.received > MAX_UPSTREAM_BODY {
                                    state.done = true;
                                    return Some((
                                        Err(std::io::Error::other("stream too large")),
                                        state,
                                    ));
                                }
                                state.buffer.extend_from_slice(&chunk);
                            }
                            Some(Err(error)) => {
                                return Some((Err(std::io::Error::other(error)), state))
                            }
                            None => state.done = true,
                        }
                    }
                }
            }
        },
    )
}

async fn collect_upstream(body: &mut UpBody) -> Result<Bytes, String> {
    let mut out = BytesMut::new();
    loop {
        let next = body.next().await?;
        let Some(chunk) = next else { break };
        if out.len() + chunk.len() > MAX_UPSTREAM_BODY {
            return Err("upstream body too large".to_string());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out.freeze())
}

async fn collect_bridge(body: &mut BridgeBody) -> Result<Bytes, String> {
    let mut out = BytesMut::new();
    while let Some(chunk) = body.next_chunk().await.map_err(|error| error.to_string())? {
        if out.len() + chunk.len() > MAX_UPSTREAM_BODY {
            return Err("upstream body too large".to_string());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out.freeze())
}

async fn collect_hyper(mut response: EgressResponse) -> Result<Bytes, String> {
    let mut out = BytesMut::new();
    while let Some(frame) = response.body.frame().await {
        let frame = frame.map_err(|error| error.to_string())?;
        if let Some(data) = frame.data_ref() {
            if out.len() + data.len() > MAX_UPSTREAM_BODY {
                return Err("upstream body too large".to_string());
            }
            out.extend_from_slice(data);
        }
    }
    Ok(out.freeze())
}

#[allow(clippy::result_large_err)]
async fn read_limited(request: Request<Incoming>, max: usize) -> Result<Bytes, Response<Body>> {
    if let Some(length) = request
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
    {
        if length > max {
            return Err(router::error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "request body too large",
            ));
        }
    }
    let mut incoming = request.into_body();
    let mut out = BytesMut::new();
    let collect = async {
        while let Some(frame) = incoming.frame().await {
            match frame {
                Ok(frame) => {
                    if let Some(data) = frame.data_ref() {
                        if out.len() + data.len() > max {
                            return Err(true);
                        }
                        out.extend_from_slice(data);
                    }
                }
                Err(_) => return Err(false),
            }
        }
        Ok(())
    };
    match timeout(Duration::from_secs(30), collect).await {
        Ok(Ok(())) => Ok(out.freeze()),
        Ok(Err(true)) => Err(router::error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "request body too large",
        )),
        Ok(Err(false)) => Err(router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body failed",
        )),
        Err(_) => Err(router::error(
            StatusCode::REQUEST_TIMEOUT,
            "upstream_timeout",
            "request body timed out",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn log_request(
    state: &AppState,
    request_id: &str,
    provider: ProviderId,
    account_id: &str,
    model: &str,
    upstream_model: &str,
    egress: &str,
    status: StatusCode,
    ok: bool,
    stream: bool,
    attempts: u32,
    started: Instant,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    error: Option<String>,
) {
    // prefer account label over opaque id.
    let config = state.config();
    let account_label = config
        .accounts
        .iter()
        .find(|account| account.id == account_id && !account.label.trim().is_empty())
        .map(|account| account.label.clone())
        .or_else(|| {
            account_id
                .strip_prefix("custom:")
                .and_then(|slug| config.custom_provider(slug))
                .map(|custom| custom.account().label)
                .filter(|label| !label.trim().is_empty())
        });
    state.logs.push(RequestLog {
        id: request_id.to_string(),
        at: astral_runtime::rate_limit::now(),
        provider: provider.as_str().to_string(),
        account_id: Some(account_id.to_string()),
        account_label,
        model: model.to_string(),
        upstream_model: upstream_model.to_string(),
        egress: Some(egress.to_string()),
        status: status.as_u16(),
        ok,
        stream,
        attempts,
        latency_ms: started.elapsed().as_millis() as u64,
        first_byte_ms: None,
        prompt_tokens,
        completion_tokens,
        error,
        client_ip: "127.0.0.1".to_string(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// drain a stream with a frame cap, so an infinite stream fails instead of hanging.
    async fn drain<S>(stream: S, cap: usize) -> String
    where
        S: futures_util::Stream<Item = Result<Frame<Bytes>, std::io::Error>> + Unpin,
    {
        use futures_util::StreamExt;
        let mut out = String::new();
        let mut stream = stream;
        let mut frames = 0;
        while let Some(frame) = stream.next().await {
            frames += 1;
            assert!(
                frames <= cap,
                "stream did not terminate within {cap} frames"
            );
            let frame = frame.expect("frame error");
            if let Some(data) = frame.data_ref() {
                out.push_str(&String::from_utf8_lossy(data));
            }
        }
        out
    }

    // json upstream: emit completion once, end with [done], never repeat a frame.
    #[tokio::test]
    async fn json_upstream_terminates_and_is_complete() {
        let big = "alpha bravo charlie delta echo ".repeat(2000);
        let body = serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "model": "muse-ember",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": big, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"p\":1}"}}
                ]},
                "finish_reason": "tool_calls"
            }]
        })
        .to_string();
        let chunks: Vec<Result<Bytes, String>> = body
            .as_bytes()
            .chunks(7)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        let source = futures_util::stream::iter(chunks);
        let out = drain(
            Box::pin(translate_stream(source, BTreeMap::new(), true)),
            50,
        )
        .await;
        assert!(out.starts_with("data: {"));
        assert!(out.trim_end().ends_with("data: [DONE]"));
        let event = out.lines().next().unwrap().strip_prefix("data: ").unwrap();
        let parsed: Value = serde_json::from_str(event).unwrap();
        assert_eq!(
            parsed["choices"][0]["message"]["content"].as_str().unwrap(),
            big
        );
        assert_eq!(
            parsed["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "read"
        );
    }

    // sse upstream passes through; no extra empty frames.
    #[tokio::test]
    async fn sse_upstream_passes_through_and_terminates() {
        let long = "lorem ipsum dolor sit amet ".repeat(1000);
        let mut sse = String::new();
        for piece in long.as_bytes().chunks(500) {
            let event = serde_json::json!({
                "id": "x", "choices": [{"index": 0, "delta": {"content": String::from_utf8_lossy(piece)}}]
            });
            sse.push_str(&format!("data: {event}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        let chunks: Vec<Result<Bytes, String>> = sse
            .as_bytes()
            .chunks(13)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        let source = futures_util::stream::iter(chunks);
        let out = drain(
            Box::pin(translate_stream(source, BTreeMap::new(), true)),
            5000,
        )
        .await;
        assert!(out.trim_end().ends_with("data: [DONE]"));
        let mut content = String::new();
        for line in out.lines() {
            let Some(raw) = line.strip_prefix("data: ") else {
                continue;
            };
            if raw.trim().is_empty() || raw.trim() == "[DONE]" {
                continue;
            }
            let v: Value = serde_json::from_str(raw).unwrap();
            content.push_str(v["choices"][0]["delta"]["content"].as_str().unwrap_or(""));
        }
        assert_eq!(content, long);
    }

    #[test]
    fn looks_like_sse_distinguishes_framing() {
        assert!(looks_like_sse(b"data: {\"id\":1}\n\n"));
        assert!(looks_like_sse(b": keepalive\n"));
        assert!(looks_like_sse(b"event: message\n"));
        assert!(!looks_like_sse(b"{\"id\":1}"));
        assert!(!looks_like_sse(b"  [1,2]"));
        assert!(!looks_like_sse(b"\n\n  {\"id\":1}"));
    }

    #[test]
    fn non_stream_completion_becomes_a_complete_sse_event() {
        // streaming client must get whole completion in one data event + [done], never bare json under sse type.
        let value = serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}]
        });
        let sse = sse_from_completion(&value);
        assert!(sse.starts_with("data: {"));
        assert!(sse.contains("\"finish_reason\":\"stop\""));
        assert!(sse.ends_with("data: [DONE]\n\n"));
        let first = sse.lines().next().unwrap().strip_prefix("data: ").unwrap();
        let parsed: Value = serde_json::from_str(first).expect("valid json event");
        assert_eq!(parsed["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn auth_and_server_errors_classify() {
        assert_eq!(
            classify_failure(StatusCode::UNAUTHORIZED, "", None),
            FailureClass::Auth
        );
        assert_eq!(
            classify_failure(StatusCode::FORBIDDEN, "", None),
            FailureClass::ProviderDown
        );
        assert_eq!(
            classify_failure(StatusCode::PAYMENT_REQUIRED, "", None),
            FailureClass::ProviderDown
        );
        assert_eq!(
            classify_failure(StatusCode::SERVICE_UNAVAILABLE, "", None),
            FailureClass::ProviderDown
        );
        assert_eq!(
            classify_failure(StatusCode::BAD_GATEWAY, "", None),
            FailureClass::Transient
        );
        assert_eq!(
            classify_failure(StatusCode::BAD_REQUEST, "", None),
            FailureClass::Client
        );
    }

    #[test]
    fn bare_429_is_a_temporary_rate_limit() {
        // a burst throttle with no quota marker is absorbed within the request.
        assert_eq!(
            classify_failure(StatusCode::TOO_MANY_REQUESTS, "too many requests", None),
            FailureClass::RateLimit
        );
    }

    #[test]
    fn free_limit_429_is_quota_not_throttle() {
        // the opencode free-limit refusal is a rolling usage window, not a brief throttle.
        let body = r#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"Free usage limit reached."}}"#;
        assert_eq!(
            classify_failure(StatusCode::TOO_MANY_REQUESTS, body, None),
            FailureClass::Quota
        );
        for marker in [
            "FreeLimitGoActiveError",
            "BudgetLimitError",
            "GoUsageLimitError",
            "insufficient_quota",
            "your balance is empty",
        ] {
            assert_eq!(
                classify_failure(StatusCode::TOO_MANY_REQUESTS, marker, None),
                FailureClass::Quota,
                "marker should be quota: {marker}"
            );
        }
    }

    #[test]
    fn payload_too_large_is_its_own_class() {
        // a 413 is a payload-size failure: it never cools the account down and
        // never retries the same payload as if it were a transient error.
        let body = r#"{"error":{"message":"This request is larger than 4 MB","type":"request_too_large"}}"#;
        assert_eq!(
            classify_failure(StatusCode::PAYLOAD_TOO_LARGE, body, None),
            FailureClass::Payload
        );
        assert!(!retries_in_request(FailureClass::Payload, 1, 3, false));
        assert_eq!(class_status(FailureClass::Payload), 413);
    }

    #[test]
    fn quota_falls_through_to_the_next_account_but_throttle_retries() {
        // an exhausted quota is an account failure: fall through to the next
        // account in order instead of hammering the same exhausted window.
        assert!(retries_in_request(FailureClass::Quota, 1, 3, false));
        assert!(retries_in_request(FailureClass::Quota, 1, 3, true));
        assert!(!retries_in_request(FailureClass::Quota, 3, 3, false));
        // a transient throttle or 5xx is absorbed while attempts remain.
        assert!(retries_in_request(FailureClass::RateLimit, 1, 3, false));
        assert!(retries_in_request(FailureClass::Transient, 1, 3, false));
        assert!(!retries_in_request(FailureClass::RateLimit, 3, 3, false));
        // an auth rejection only moves to another account when one is free.
        assert!(retries_in_request(FailureClass::Auth, 1, 3, false));
        assert!(!retries_in_request(FailureClass::Auth, 1, 3, true));
        // a client error never retries.
        assert!(!retries_in_request(FailureClass::Client, 1, 3, false));
    }

    #[test]
    fn retry_after_is_parsed_and_bounded_inputs() {
        assert_eq!(retry_after_seconds(Some("3")), Some(3));
        assert_eq!(retry_after_seconds(Some(" 12 ")), Some(12));
        assert_eq!(retry_after_seconds(Some("0")), None);
        assert_eq!(retry_after_seconds(Some("nope")), None);
        assert_eq!(retry_after_seconds(None), None);
    }

    #[test]
    fn opencode_free_limit_reads_the_reset_from_retry_after() {
        // opencode zen sends 429 with Retry-After; the wait becomes the exact reset.
        let now = astral_runtime::rate_limit::now();
        let body = r#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"Free usage limit reached."}}"#;
        let expected = now + 3_600_000;
        match classify_failure(StatusCode::TOO_MANY_REQUESTS, body, Some("3600")) {
            FailureClass::FreeLimit { reset_at_ms } => {
                assert!(
                    (reset_at_ms - expected).abs() <= 1_000,
                    "reset {reset_at_ms}"
                );
            }
            other => panic!("expected free limit, got {other:?}"),
        }
        // an http-date retry-after is accepted too.
        let date = "Wed, 21 Oct 2026 07:28:00 GMT".to_string();
        let expected = epoch_ms(2026, 10, 21, 7, 28);
        assert_eq!(
            classify_failure(StatusCode::TOO_MANY_REQUESTS, body, Some(&date)),
            FailureClass::FreeLimit {
                reset_at_ms: expected
            }
        );
        // a retryAfterMs field in the body works without a header.
        let body_ms = r#"{"error":{"type":"FreeUsageLimitError","retryAfterMs":3600000}}"#;
        let now = astral_runtime::rate_limit::now();
        match classify_failure(StatusCode::TOO_MANY_REQUESTS, body_ms, None) {
            FailureClass::FreeLimit { reset_at_ms } => {
                assert!((reset_at_ms - now - 3_600_000).abs() <= 1_000);
            }
            other => panic!("expected free limit, got {other:?}"),
        }
        // with no reset signal at all the 24h fallback applies.
        assert_eq!(
            classify_failure(StatusCode::TOO_MANY_REQUESTS, body, None),
            FailureClass::Quota
        );
    }

    #[test]
    fn public_model_data_drops_internal_fields() {
        let model = ModelInfo {
            id: "big-pickle".to_string(),
            object: "model".to_string(),
            owned_by: "opencode".to_string(),
            provider: ProviderId::OpenCode,
            name: Some("Big Pickle".to_string()),
            context_window: Some(200_000),
            max_output_tokens: Some(32_000),
            free: Some(true),
            tier: None,
            pricing: None,
            api: Some("responses".to_string()),
        };
        let value = &public_model_data(vec![model])[0];
        assert!(value.get("free").is_none(), "free must not leak to clients");
        assert!(
            value.get("api").is_none(),
            "the routing hint must never leak to clients"
        );
        assert_eq!(value["id"], "big-pickle");
    }

    #[test]
    fn tokenharbor_free_limit_parses_the_reset_instant() {
        let body = r#"{"error":{"message":"You've used this period's free allowance. Your next rolling 7-day period starts on 15 Dec 2026 at 22:50 UTC. Use the paid model 'deepseek-v4.1-flash' to keep going, or subscribe to a Token Harbor Pass. https://tokenharbor.ai/pricing","type":"free_tier_limit_reached","code":"free_tier_limit_reached"}}"#;
        let expected = epoch_ms(2026, 12, 15, 22, 50);
        assert_eq!(parse_reset_at(body), Some(expected));
        assert_eq!(
            classify_failure(StatusCode::TOO_MANY_REQUESTS, body, None),
            FailureClass::FreeLimit {
                reset_at_ms: expected
            }
        );
    }

    #[test]
    fn generic_quota_without_a_date_stays_generic() {
        // opencode's free-limit has no reset time: it must stay a non-persisted quota.
        assert_eq!(
            classify_failure(
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"type":"FreeUsageLimitError","message":"Free usage limit reached."}}"#,
                None
            ),
            FailureClass::Quota
        );
        // a bare throttle is still a short rate limit.
        assert_eq!(
            classify_failure(StatusCode::TOO_MANY_REQUESTS, "too many requests", None),
            FailureClass::RateLimit
        );
    }

    #[test]
    fn reset_date_math_round_trips() {
        let ms = epoch_ms(2026, 12, 15, 22, 50);
        assert!(format_utc(ms).contains("15 Dec 2026 22:50 UTC"));
        // the formatted stamp re-parses to the same instant.
        assert_eq!(
            parse_reset_at(&format!("period starts {}", format_utc(ms))),
            Some(ms)
        );
        // a month-first date is accepted too.
        assert_eq!(parse_reset_at("resets Dec 15, 2026 at 22:50"), Some(ms));
    }

    #[test]
    fn free_limit_falls_through_to_the_next_account() {
        // a free-allowance window is an account failure: try the next account
        // in order (the failed one is excluded for this request) and surface 429.
        let class = FailureClass::FreeLimit { reset_at_ms: 0 };
        assert!(retries_in_request(class, 1, 3, false));
        assert!(!retries_in_request(class, 3, 3, false));
        assert_eq!(class_status(class), 429);
    }

    #[test]
    fn cooling_response_uses_429_only_for_rate_limits() {
        let now = astral_runtime::rate_limit::now();
        let rate = cooling_response(StatusCode::TOO_MANY_REQUESTS, now + 5_000);
        assert_eq!(rate.status(), StatusCode::TOO_MANY_REQUESTS);
        let cooling = cooling_response(StatusCode::UNAUTHORIZED, now + 5_000);
        assert_eq!(cooling.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn ccode_windows_report_the_earliest_exhausted_reset() {
        let now = astral_runtime::rate_limit::now();
        let soon = (now + 5_000).div_euclid(1_000);
        let later = (now + 15_000).div_euclid(1_000);
        let value = serde_json::json!({
            "windows": {
                "five_hour": {"used": 2, "limit": 2, "resets_at": format!("{}Z", iso_test_time(soon))},
                "weekly": {"used": 5, "limit": 5, "resets_at": format!("{}Z", iso_test_time(later))},
                "monthly": {"used": 1, "limit": 5, "resets_at": format!("{}Z", iso_test_time(later))}
            }
        });
        assert_eq!(ccode_limit_until(&value), Some(soon * 1_000));
        assert_eq!(
            ccode_usage_line(&value),
            "5h 2.00/2.00 · wk 5.00/5.00 · mo 1.00/5.00"
        );
    }

    fn iso_test_time(unix_seconds: i64) -> String {
        let days = unix_seconds.div_euclid(86_400);
        let seconds = unix_seconds.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
            seconds / 3_600,
            seconds / 60 % 60,
            seconds % 60
        )
    }

    fn civil_from_days(days: i64) -> (i64, i64, i64) {
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let year = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = mp + if mp < 10 { 3 } else { -9 };
        (year + i64::from(month <= 2), month, day)
    }

    #[test]
    fn combo_fallback_keeps_order_and_round_robin_rotates() {
        use astral_core::config::{Combo, ComboStrategy};
        let mut combo = Combo {
            name: "test-combo".to_string(),
            models: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            strategy: ComboStrategy::Fallback,
        };
        assert_eq!(
            order_combo_members(&combo),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        combo.strategy = ComboStrategy::RoundRobin;
        let first = order_combo_members(&combo);
        let second = order_combo_members(&combo);
        assert_ne!(first, second, "round-robin must advance the primary");
        assert_eq!(first.len(), 3);
    }
}
