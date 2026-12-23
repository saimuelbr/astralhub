use astral_core::config::{Account, Combo, ComboStrategy, HubConfig, ProviderId};
use astral_core::util::now_ms;
use astral_providers::registry;
use bytes::BytesMut;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::router;
use crate::state::AppState;
use crate::Body;

pub async fn handle(state: Arc<AppState>, request: Request<Incoming>) -> Response<Body> {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method, segments.as_slice()) {
        (Method::GET, ["api", "state"]) => router::json(StatusCode::OK, state_json(&state).await),
        (Method::GET, ["api", "system"]) => router::json(StatusCode::OK, system_json(&state).await),
        (Method::GET, ["api", "stats"]) => router::json(
            StatusCode::OK,
            serde_json::to_value(state.logs.stats()).unwrap_or_default(),
        ),
        (Method::GET, ["api", "logs"]) => {
            let limit = query_limit(request.uri().query(), 200);
            let logs = state.logs.logs(limit);
            router::json(StatusCode::OK, json!({"logs": logs, "limit": limit}))
        }
        (Method::DELETE, ["api", "logs"]) => {
            state.logs.clear();
            router::json(StatusCode::OK, json!({"ok": true}))
        }
        (Method::GET, ["api", "console"]) => {
            let limit = query_limit(request.uri().query(), 400);
            let lines = state.logs.console(limit);
            router::json(StatusCode::OK, json!({"lines": lines, "limit": limit}))
        }
        (Method::DELETE, ["api", "console"]) => {
            state.logs.clear_console();
            router::json(StatusCode::OK, json!({"ok": true}))
        }
        (Method::POST, ["api", "reset"]) => {
            state.runtime.reset();
            state.logs.clear();
            state.logs.publish("system", json!({"reset": true}));
            router::json(StatusCode::OK, json!({"ok": true}))
        }
        (Method::GET, ["api", "config"]) => router::json(
            StatusCode::OK,
            serde_json::to_value(state.config().redacted()).unwrap_or_default(),
        ),
        (Method::PATCH, ["api", "config"]) => patch_config(state, request).await,
        (Method::GET, ["api", "providers"]) => {
            let config = state.config();
            router::json(StatusCode::OK, Value::Array(providers_json(&config)))
        }
        (Method::PATCH, ["api", "providers", provider]) => {
            patch_provider(state, request, provider).await
        }
        (Method::GET, ["api", "custom"]) => router::json(
            StatusCode::OK,
            json!({"providers": custom_providers_json(&state.config())}),
        ),
        (Method::POST, ["api", "custom"]) => create_custom_provider(state, request).await,
        (Method::PATCH, ["api", "custom", id]) => patch_custom_provider(state, request, id).await,
        (Method::DELETE, ["api", "custom", id]) => delete_custom_provider(state, id).await,
        (Method::GET, ["api", "combos"]) => {
            router::json(StatusCode::OK, json!({"combos": state.config().combos}))
        }
        (Method::POST, ["api", "combos"]) => create_combo(state, request).await,
        (Method::PATCH, ["api", "combos", name]) => patch_combo(state, request, name).await,
        (Method::DELETE, ["api", "combos", name]) => delete_combo(state, name).await,
        (Method::GET, ["api", "token"]) => {
            router::json(StatusCode::OK, json!(state.config().token))
        }
        (Method::PATCH, ["api", "token"]) => patch_token(state, request).await,
        (Method::GET, ["api", "donate", "config"]) => {
            if !crate::donate::donate_enabled() {
                return router::json(StatusCode::OK, json!({"enabled": false}));
            }
            match crate::donate::proxy(
                state.clone(),
                Method::GET,
                "v1/donate/config",
                bytes::Bytes::new(),
            )
            .await
            {
                Ok((status, value)) => {
                    let mut value = value;
                    if let Some(object) = value.as_object_mut() {
                        object.insert("enabled".to_string(), json!(true));
                    }
                    router::json(status, value)
                }
                Err(response) => response,
            }
        }
        (Method::POST, ["api", "donations"]) => {
            let body = read_body(request).await;
            match crate::donate::proxy(state.clone(), Method::POST, "v1/donations", body).await {
                Ok((status, value)) => router::json(status, value),
                Err(response) => response,
            }
        }
        (Method::GET, ["api", "donations", "history"]) => match crate::donate::proxy(
            state.clone(),
            Method::GET,
            "v1/donations/history",
            bytes::Bytes::new(),
        )
        .await
        {
            Ok((status, value)) => router::json(status, value),
            Err(response) => response,
        },
        (Method::GET, ["api", "donations", "stats"]) => match crate::donate::proxy(
            state.clone(),
            Method::GET,
            "v1/donations/stats",
            bytes::Bytes::new(),
        )
        .await
        {
            Ok((status, value)) => router::json(status, value),
            Err(response) => response,
        },
        (Method::GET, ["api", "donations", id]) => {
            let suffix = format!("v1/donations/{id}");
            match crate::donate::proxy(state.clone(), Method::GET, &suffix, bytes::Bytes::new())
                .await
            {
                Ok((status, value)) => router::json(status, value),
                Err(response) => response,
            }
        }
        (Method::GET, ["api", "accounts"]) => router::json(StatusCode::OK, accounts_json(&state)),
        (Method::POST, ["api", "accounts"]) => create_account(state, request).await,
        (Method::PATCH, ["api", "accounts", id]) => patch_account(state, request, id).await,
        (Method::DELETE, ["api", "accounts", id]) => delete_account(state, id).await,
        (Method::POST, ["api", "accounts", id, "suspend"]) => {
            let until = now_ms() + 30 * 60_000;
            match state
                .store
                .suspend_account(id, until, "manual".to_string())
                .await
            {
                Ok(_) => router::json(StatusCode::OK, json!({"ok": true, "until": until})),
                Err(error) => router::error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    error.to_string(),
                ),
            }
        }
        (Method::POST, ["api", "accounts", id, "resume"]) => {
            if let Some(slug) = id.strip_prefix("custom:") {
                let slug = slug.to_string();
                let outcome = state
                    .store
                    .mutate(move |cfg| {
                        let custom = cfg.custom_provider_mut(&slug).ok_or_else(|| {
                            astral_core::ConfigError(format!("unknown custom provider: {slug}"))
                        })?;
                        custom.enabled = true;
                        Ok(())
                    })
                    .await;
                return match outcome {
                    Ok(_) => router::json(StatusCode::OK, json!({"ok": true})),
                    Err(error) => router::error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        error.to_string(),
                    ),
                };
            }
            match state.store.resume_account(id, now_ms()).await {
                Ok(_) => router::json(StatusCode::OK, json!({"ok": true})),
                Err(error) => router::error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    error.to_string(),
                ),
            }
        }
        (Method::POST, ["api", "accounts", id, "test"]) => {
            let config = state.config();
            let custom_account = id
                .strip_prefix("custom:")
                .and_then(|slug| config.custom_provider(slug))
                .map(astral_core::config::CustomProvider::account);
            match config
                .accounts
                .iter()
                .find(|account| account.id == *id)
                .or(custom_account.as_ref())
            {
                Some(account) => router::json(
                    StatusCode::OK,
                    json!({
                        "ok": true,
                        "account": account.id,
                        "provider": account.provider,
                        "credential": !account.credential.is_empty(),
                        "baseUrl": account.base_url,
                    }),
                ),
                None => router::error(
                    StatusCode::NOT_FOUND,
                    "invalid_request",
                    "account not found",
                ),
            }
        }
        (Method::GET, ["api", "models"]) => {
            let config = state.config();
            let mut map = serde_json::Map::new();
            for id in registry::PROVIDER_ORDER {
                map.insert(
                    id.as_str().to_string(),
                    serde_json::to_value(state.catalog.get(id)).unwrap_or_default(),
                );
            }
            map.insert(
                "custom".to_string(),
                serde_json::to_value(state.catalog.get(ProviderId::Custom)).unwrap_or_default(),
            );
            map.insert(
                "aggregate".to_string(),
                serde_json::to_value(state.catalog.aggregate(&config)).unwrap_or_default(),
            );
            router::json(StatusCode::OK, Value::Object(map))
        }
        (Method::POST, ["api", "models", "refresh"]) => refresh_models(state, request).await,
        (Method::GET, ["api", "warp"]) => {
            let config = state.config();
            let statuses = match &state.warp {
                Some(warp) => warp.status_all().await,
                None => Vec::new(),
            };
            router::json(
                StatusCode::OK,
                json!({
                    "enabled": config.warp.enabled,
                    "instances": config.warp.instances,
                    "status": statuses,
                }),
            )
        }
        (Method::POST, ["api", "warp", id, action]) => warp_action(state, id, action).await,
        (Method::POST, ["api", "warp", "rotate-all"]) => rotate_all_warps(state).await,
        (Method::GET, ["api", "events"]) => crate::sse::events(state, &request),
        (Method::GET, ["api", "tools"]) => router::json(StatusCode::OK, json!([])),
        (Method::POST, ["api", "tools", name]) => router::error(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            format!("tool {name} is not available in this build"),
        ),
        (Method::POST, ["api", "login", "opencode", "start"]) => {
            let body = match read_json(request, 256 * 1024).await {
                Ok(value) => value,
                Err(response) => return response,
            };
            match crate::login::opencode_start(&state, body).await {
                Ok(value) => router::json(StatusCode::ACCEPTED, value),
                Err((status, message)) => router::error(status, "invalid_request", message),
            }
        }
        (Method::GET, ["api", "login", "opencode", "state"]) => {
            router::json(StatusCode::OK, crate::login::opencode_state(&state).await)
        }
        (Method::POST, ["api", "login", "opencode", "cancel"]) => {
            crate::login::opencode_cancel(&state).await;
            router::json(StatusCode::OK, json!({"ok": true}))
        }
        _ => router::error(
            StatusCode::NOT_FOUND,
            "invalid_request",
            "unknown admin route",
        ),
    }
}

async fn patch_config(state: Arc<AppState>, request: Request<Incoming>) -> Response<Body> {
    let patch = match read_json(request, 1024 * 1024).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let current = state.config();
    let mut value = match serde_json::to_value(&*current) {
        Ok(value) => value,
        Err(error) => {
            return router::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                error.to_string(),
            )
        }
    };
    deep_merge(&mut value, patch);
    let next: HubConfig = match serde_json::from_value(value) {
        Ok(config) => config,
        Err(error) => {
            return router::error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("invalid config: {error}"),
            )
        }
    };
    if let Err(error) = next.validate() {
        return router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        );
    }
    match state.store.replace(next).await {
        Ok(config) => {
            state.reload_runtime_config(&config);
            if let Ok(want) = config.gateway.bind.parse::<std::net::SocketAddr>() {
                let mut current = state.bind.write().await;
                if *current != want {
                    *current = want;
                    state.rebind.notify_one();
                }
            }
            state.logs.publish(
                "config",
                serde_json::to_value(config.redacted()).unwrap_or_default(),
            );
            router::json(
                StatusCode::OK,
                serde_json::to_value(config.redacted()).unwrap_or_default(),
            )
        }
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

async fn patch_provider(
    state: Arc<AppState>,
    request: Request<Incoming>,
    provider: &str,
) -> Response<Body> {
    if let Some(slug) = provider.strip_prefix("custom:") {
        return patch_custom_provider(state, request, slug).await;
    }
    let id = match provider.parse::<ProviderId>() {
        Ok(id) => id,
        Err(error) => return router::error(StatusCode::BAD_REQUEST, "invalid_request", error),
    };
    let patch = match read_json(request, 64 * 1024).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let mut next = (*state.config()).clone();
    let target = next.providers.get_mut(id);
    if let Some(value) = patch.get("baseUrl").and_then(Value::as_str) {
        target.base_url = value.trim_end_matches('/').to_string();
    }
    if let Some(value) = patch.get("accountMode").and_then(Value::as_str) {
        target.account_mode = match value {
            "round-robin" => astral_core::config::AccountMode::RoundRobin,
            _ => astral_core::config::AccountMode::Fallback,
        };
    }
    if let Some(value) = patch.get("apiKey").and_then(Value::as_str) {
        target.api_key = astral_core::config::Secret::new(value);
    }
    match state.store.replace(next).await {
        Ok(_) => router::json(StatusCode::OK, provider_json(&state.config(), id)),
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

async fn create_account(state: Arc<AppState>, request: Request<Incoming>) -> Response<Body> {
    let mut value = match read_json(request, 256 * 1024).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Some(slug) = value
        .get("provider")
        .and_then(Value::as_str)
        .and_then(|provider| provider.strip_prefix("custom:"))
        .map(str::to_string)
    {
        let patch = value.clone();
        let account_id = format!("custom:{slug}");
        let slug_owned = slug.clone();
        return match state
            .store
            .mutate(move |cfg| {
                let Some(custom) = cfg.custom_provider_mut(&slug_owned) else {
                    return Err(astral_core::ConfigError(format!(
                        "unknown custom provider: {slug_owned}"
                    )));
                };
                apply_custom_account_patch(custom, &patch);
                Ok(())
            })
            .await
        {
            Ok(_) => {
                let label = state
                    .config()
                    .custom_provider(&slug)
                    .map(|custom| custom.account().label)
                    .unwrap_or_default();
                state
                    .logs
                    .publish("account", json!({"created": account_id, "label": label}));
                router::json(StatusCode::CREATED, json!({"ok": true, "id": account_id}))
            }
            Err(error) => router::error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                error.to_string(),
            ),
        };
    }
    let Some(object) = value.as_object_mut() else {
        return router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "account must be an object",
        );
    };
    if object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty()
    {
        let prefix = object
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("acc");
        object.insert(
            "id".to_string(),
            Value::String(format!("{}_{}", prefix, random_hex(8))),
        );
    }
    object.entry("enabled").or_insert(Value::Bool(true));
    object.entry("weight").or_insert(json!(1));
    let default_concurrency = if object.get("provider").and_then(Value::as_str) == Some("ccode") {
        4
    } else {
        2
    };
    object
        .entry("concurrency")
        .or_insert(json!(default_concurrency));
    object.entry("route").or_insert(json!("auto"));
    object.entry("createdAt").or_insert(json!(now_ms()));
    object.entry("updatedAt").or_insert(json!(now_ms()));
    let account: Account = match serde_json::from_value(value) {
        Ok(account) => account,
        Err(error) => {
            return router::error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("invalid account: {error}"),
            )
        }
    };
    let account_id = account.id.clone();
    match state
        .store
        .mutate(move |config| {
            if config.accounts.iter().any(|item| item.id == account.id) {
                return Err(astral_core::ConfigError(
                    "account id already exists".to_string(),
                ));
            }
            let mut account = account;
            // opencode accounts are auto-numbered when the label collides so a
            // second account never blocks on the first account's default name.
            if account.provider == ProviderId::OpenCode {
                account.label = config.unique_account_label(account.provider, &account.label);
            }
            config.accounts.push(account);
            Ok(())
        })
        .await
    {
        Ok(_) => {
            state
                .logs
                .publish("account", json!({"created": account_id}));
            router::json(StatusCode::CREATED, json!({"ok": true, "id": account_id}))
        }
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

async fn create_combo(state: Arc<AppState>, request: Request<Incoming>) -> Response<Body> {
    let value = match read_json(request, 256 * 1024).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let combo: Combo = match serde_json::from_value(value) {
        Ok(combo) => combo,
        Err(error) => {
            return router::error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("invalid combo: {error}"),
            )
        }
    };
    let name = combo.name.clone();
    match state
        .store
        .mutate(move |config| {
            if config.combos.iter().any(|item| item.name == combo.name) {
                return Err(astral_core::ConfigError(
                    "combo name already exists".to_string(),
                ));
            }
            config.combos.push(combo);
            Ok(())
        })
        .await
    {
        Ok(_) => {
            state.logs.publish("combo", json!({"created": name}));
            router::json(StatusCode::CREATED, json!({"ok": true, "name": name}))
        }
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

async fn patch_combo(
    state: Arc<AppState>,
    request: Request<Incoming>,
    name: &str,
) -> Response<Body> {
    let patch = match read_json(request, 256 * 1024).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let target = name.to_string();
    match state
        .store
        .mutate(move |config| {
            let Some(combo) = config.combos.iter_mut().find(|item| item.name == target) else {
                return Err(astral_core::ConfigError("combo not found".to_string()));
            };
            if let Some(value) = patch.get("name").and_then(Value::as_str) {
                combo.name = value.to_string();
            }
            if let Some(models) = patch.get("models").and_then(Value::as_array) {
                combo.models = models
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect();
            }
            if let Some(strategy) = patch.get("strategy").and_then(Value::as_str) {
                combo.strategy = match strategy {
                    "round-robin" => ComboStrategy::RoundRobin,
                    _ => ComboStrategy::Fallback,
                };
            }
            Ok(())
        })
        .await
    {
        Ok(_) => router::json(StatusCode::OK, json!({"ok": true})),
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

async fn delete_combo(state: Arc<AppState>, name: &str) -> Response<Body> {
    let target = name.to_string();
    match state
        .store
        .mutate(move |config| {
            let before = config.combos.len();
            config.combos.retain(|item| item.name != target);
            if config.combos.len() == before {
                return Err(astral_core::ConfigError("combo not found".to_string()));
            }
            Ok(())
        })
        .await
    {
        Ok(_) => router::json(StatusCode::OK, json!({"ok": true})),
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

/// update the token transforms: `saver`, `reaPatch` and the `promptPatch` pair.
async fn patch_token(state: Arc<AppState>, request: Request<Incoming>) -> Response<Body> {
    let patch = match read_json(request, 256 * 1024).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    match state
        .store
        .mutate(move |config| {
            if let Some(value) = patch.get("saver").and_then(Value::as_bool) {
                config.token.saver = value;
            }
            if let Some(value) = patch.get("reaPatch").and_then(Value::as_bool) {
                config.token.rea_patch = value;
            }
            if let Some(value) = patch.get("promptPatch").and_then(Value::as_bool) {
                config.token.prompt_patch = value;
            }
            if let Some(value) = patch.get("promptPatchText").and_then(Value::as_str) {
                if value.chars().count() > 32_000 {
                    return Err(astral_core::ConfigError(
                        "promptPatchText is too long".to_string(),
                    ));
                }
                config.token.prompt_patch_text = value.to_string();
            }
            Ok(())
        })
        .await
    {
        Ok(_) => router::json(
            StatusCode::OK,
            json!({"ok": true, "token": state.config().token}),
        ),
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

/// true when the account is suspended by a free-allowance window that has not reset.
fn free_limit_locked(account: &Account, now: i64) -> bool {
    account.auto_disabled == Some(true)
        && account.rate_limited_until.is_some_and(|until| until > now)
        && account
            .rate_limit_reason
            .as_deref()
            .is_some_and(astral_store::is_free_limit_reason)
}

/// "3d 4h", "5h 12m" or "9m" for a future unix-ms instant.
fn remaining_label(until: i64) -> String {
    let remaining = until - now_ms();
    if remaining <= 0 {
        return "now".to_string();
    }
    let seconds = (remaining + 999) / 1_000;
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{}m", minutes.max(1))
    }
}

async fn patch_account(
    state: Arc<AppState>,
    request: Request<Incoming>,
    id: &str,
) -> Response<Body> {
    let patch = match read_json(request, 256 * 1024).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Some(slug) = id.strip_prefix("custom:") {
        let slug_owned = slug.to_string();
        let patch_owned = patch.clone();
        let enable = patch.get("enabled").and_then(Value::as_bool);
        return match state
            .store
            .mutate(move |cfg| {
                let Some(custom) = cfg.custom_provider_mut(&slug_owned) else {
                    return Err(astral_core::ConfigError(format!(
                        "unknown custom provider: {slug_owned}"
                    )));
                };
                apply_custom_account_patch(custom, &patch_owned);
                Ok(())
            })
            .await
        {
            Ok(_) => {
                if enable == Some(true) {
                    state.runtime.clear_cooldown(id);
                }
                let label = state
                    .config()
                    .custom_provider(slug)
                    .map(|custom| custom.account().label)
                    .unwrap_or_default();
                state
                    .logs
                    .publish("account", json!({"updated": id, "label": label}));
                router::json(StatusCode::OK, json!({"ok": true, "id": id}))
            }
            Err(error) => router::error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                error.to_string(),
            ),
        };
    }
    let current = state.config();
    let Some(existing) = current.accounts.iter().find(|account| account.id == id) else {
        return router::error(
            StatusCode::NOT_FOUND,
            "invalid_request",
            "account not found",
        );
    };
    let mut value = match serde_json::to_value(existing) {
        Ok(value) => value,
        Err(error) => {
            return router::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                error.to_string(),
            )
        }
    };
    let manual_enable = patch
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // a free-allowance suspension cannot be lifted by hand: the account stays off
    // until its exact reset instant, even across restarts. only time re-enables it.
    if manual_enable && free_limit_locked(existing, now_ms()) {
        let until = existing.rate_limited_until.unwrap_or(0);
        return router::error(
            StatusCode::CONFLICT,
            "quota_locked",
            format!(
                "account is suspended until its free allowance resets ({})",
                remaining_label(until)
            ),
        );
    }
    deep_merge(&mut value, patch);
    if let Some(object) = value.as_object_mut() {
        object.insert("id".to_string(), Value::String(id.to_string()));
        object.insert("updatedAt".to_string(), json!(now_ms()));
        // enabling an account by hand lifts an automatic rate-limit suspension, else reload disables it again.
        if manual_enable {
            object.insert("autoDisabled".to_string(), Value::Null);
            object.insert("rateLimitedUntil".to_string(), Value::Null);
            object.insert("rateLimitReason".to_string(), Value::Null);
        }
    }
    let next: Account = match serde_json::from_value(value) {
        Ok(account) => account,
        Err(error) => {
            return router::error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("invalid account: {error}"),
            )
        }
    };
    let account_id = id.to_string();
    let should_enable = manual_enable && next.enabled;
    match state
        .store
        .mutate(move |config| {
            match config
                .accounts
                .iter_mut()
                .find(|account| account.id == account_id)
            {
                Some(account) => {
                    *account = next;
                    Ok(())
                }
                None => Err(astral_core::ConfigError("account not found".to_string())),
            }
        })
        .await
    {
        Ok(_) => {
            if should_enable {
                state.runtime.clear_cooldown(id);
            }
            state.logs.publish("account", json!({"updated": id}));
            router::json(StatusCode::OK, json!({"ok": true, "id": id}))
        }
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

async fn delete_account(state: Arc<AppState>, id: &str) -> Response<Body> {
    if let Some(slug) = id.strip_prefix("custom:") {
        return delete_custom_provider(state, slug).await;
    }
    let account_id = id.to_string();
    match state
        .store
        .mutate(move |config| {
            let before = config.accounts.len();
            config.accounts.retain(|account| account.id != account_id);
            if config.accounts.len() == before {
                Err(astral_core::ConfigError("account not found".to_string()))
            } else {
                Ok(())
            }
        })
        .await
    {
        Ok(_) => {
            state.logs.publish("account", json!({"deleted": id}));
            router::json(StatusCode::OK, json!({"ok": true}))
        }
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

async fn refresh_models(state: Arc<AppState>, _request: Request<Incoming>) -> Response<Body> {
    let config = state.config();
    let mut result = serde_json::Map::new();
    for provider in registry::PROVIDER_ORDER {
        match crate::gateway::refresh_models(&state, &config, provider).await {
            Ok(models) => {
                result.insert(
                    provider.as_str().to_string(),
                    json!({"ok": true, "count": models.len()}),
                );
            }
            Err(error) => {
                result.insert(
                    provider.as_str().to_string(),
                    json!({"ok": false, "error": error}),
                );
            }
        }
    }
    if !config.custom_providers.is_empty() {
        match crate::gateway::refresh_models(&state, &config, ProviderId::Custom).await {
            Ok(models) => {
                result.insert(
                    "custom".to_string(),
                    json!({"ok": true, "count": models.len()}),
                );
            }
            Err(error) => {
                result.insert("custom".to_string(), json!({"ok": false, "error": error}));
            }
        }
    }
    state.logs.publish("catalog", Value::Object(result.clone()));
    router::json(StatusCode::OK, Value::Object(result))
}

async fn warp_action(state: Arc<AppState>, id: &str, action: &str) -> Response<Body> {
    let Some(warp) = &state.warp else {
        return router::error(
            StatusCode::SERVICE_UNAVAILABLE,
            "warp_unavailable",
            "warp supervisor is not attached",
        );
    };
    match action {
        "check" => match warp.probe(id, true).await {
            Ok(_) => match warp_status(warp, id).await {
                Ok(status) => {
                    state
                        .logs
                        .publish("warp", json!({"id": id, "action": "check", "ok": true}));
                    router::json(StatusCode::OK, json!({"ok": true, "status": status}))
                }
                Err(error) => router::error(StatusCode::BAD_REQUEST, "warp_error", error),
            },
            Err(error) => {
                state
                    .logs
                    .publish("warp", json!({"id": id, "action": "check", "ok": false}));
                router::error(StatusCode::BAD_REQUEST, "warp_error", error.to_string())
            }
        },
        "connect" | "disconnect" | "rotate" => {
            // connecting and the health wait can take a while: run in background, publish sse when done.
            let warp = warp.clone();
            let logs = state.logs.clone();
            let id_owned = id.to_string();
            let action_owned = action.to_string();
            tokio::spawn(async move {
                let result = match action_owned.as_str() {
                    "connect" => warp.up(&id_owned).await,
                    "disconnect" => warp.down(&id_owned).await,
                    "rotate" => warp.restart(&id_owned).await,
                    _ => unreachable!(),
                };
                let payload = match result {
                    Ok(()) => {
                        let status = warp.status(&id_owned).await.ok();
                        json!({"id": id_owned, "action": action_owned, "ok": true, "status": status})
                    }
                    Err(error) => {
                        json!({"id": id_owned, "action": action_owned, "ok": false, "error": error.to_string()})
                    }
                };
                logs.publish("warp", payload);
            });
            router::json(
                StatusCode::ACCEPTED,
                json!({"ok": true, "status": "starting", "id": id, "action": action}),
            )
        }
        _ => router::error(
            StatusCode::NOT_FOUND,
            "invalid_request",
            "unknown warp action",
        ),
    }
}

/// rotate every managed warp in the background, publishing each result on the event bus.
async fn rotate_all_warps(state: Arc<AppState>) -> Response<Body> {
    let Some(warp) = state.warp.clone() else {
        return router::error(
            StatusCode::SERVICE_UNAVAILABLE,
            "warp_unavailable",
            "warp supervisor is not attached",
        );
    };
    let logs = state.logs.clone();
    tokio::spawn(async move {
        let outcomes = warp.rotate_all().await;
        let mut rotated = 0u64;
        let mut failed = 0u64;
        for outcome in &outcomes {
            if outcome.ok {
                rotated += 1;
            } else {
                failed += 1;
            }
            logs.publish(
                "warp",
                json!({
                    "id": outcome.id,
                    "action": "rotate-all",
                    "ok": outcome.ok,
                    "oldIp": outcome.old_ip,
                    "newIp": outcome.new_ip,
                    "error": outcome.error,
                }),
            );
        }
        logs.publish("rotate-all", json!({"rotated": rotated, "failed": failed}));
    });
    router::json(
        StatusCode::ACCEPTED,
        json!({"ok": true, "status": "starting"}),
    )
}

/// status payload for one warp, including the probe refreshed by a `check` action.
async fn warp_status(warp: &astral_warp::WarpSupervisor, id: &str) -> Result<Value, String> {
    let mut statuses = warp.status_all().await;
    if let Some(index) = statuses.iter().position(|status| status.id == id) {
        if let Ok(probe) = warp.probe(id, false).await {
            statuses[index].probe = Some(probe);
        }
        let status = statuses.remove(index);
        return serde_json::to_value(&status).map_err(|error| error.to_string());
    }
    Err(format!("unknown WARP {id}"))
}

pub async fn state_json(state: &AppState) -> Value {
    {
        let config = state.config();
        let runtime = state.runtime.snapshot();
        let providers = providers_json(&config);
        let ccode_usage = state
            .ccode_usage
            .try_read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let mut models = serde_json::Map::new();
        for id in registry::PROVIDER_ORDER {
            models.insert(
                id.as_str().to_string(),
                serde_json::to_value(state.catalog.get(id)).unwrap_or_default(),
            );
        }
        models.insert(
            "custom".to_string(),
            serde_json::to_value(state.catalog.get(ProviderId::Custom)).unwrap_or_default(),
        );
        models.insert(
            "aggregate".to_string(),
            serde_json::to_value(state.catalog.aggregate(&config)).unwrap_or_default(),
        );
        json!({
            "config": config.redacted(),
            "accounts": accounts_value(&config, &runtime, &ccode_usage),
            "providers": providers,
            "customProviders": custom_providers_json(&config),
            "models": models,
            "combos": config.combos,
            "token": config.token,
            "warp": config.warp,
            "stats": state.logs.stats(),
            "logs": state.logs.logs(50),
            "console": state.logs.console(200),
            "tools": [],
            "bridge": {"configured": state.bridge.is_some(), "up": state.bridge_up().await},
            "version": state.version,
            "service": state.service,
            "uptimeMs": state.uptime_ms(),
        })
    }
}

fn accounts_json(state: &AppState) -> Value {
    let config = state.config();
    let ccode = state
        .ccode_usage
        .try_read()
        .map(|g| g.clone())
        .unwrap_or_default();
    accounts_value(&config, &state.runtime.snapshot(), &ccode)
}

fn accounts_value(
    config: &HubConfig,
    runtime: &std::collections::HashMap<String, astral_runtime::pool::AccountRuntime>,
    ccode_usage: &std::collections::HashMap<String, String>,
) -> Value {
    let custom_accounts: Vec<Account> = config
        .custom_providers
        .iter()
        .map(astral_core::config::CustomProvider::account)
        .collect();
    Value::Array(
        config
            .accounts
            .iter()
            .chain(custom_accounts.iter())
            .map(|account| {
                let mut value = serde_json::to_value(account).unwrap_or_default();
                if let Some(object) = value.as_object_mut() {
                    for key in ["credential", "refreshToken"] {
                        if object
                            .get(key)
                            .and_then(Value::as_str)
                            .is_some_and(|value| !value.is_empty())
                        {
                            object.insert(key.to_string(), json!("***"));
                        }
                    }
                    let mut runtime_value =
                        serde_json::to_value(runtime.get(&account.id).cloned().unwrap_or_default())
                            .unwrap_or_default();
                    if let Some(runtime_object) = runtime_value.as_object_mut() {
                        // persisted suspension on top of the in-memory cooldown, so the ui shows the real wait.
                        runtime_object.insert(
                            "cooldownUntil".to_string(),
                            json!(runtime
                                .get(&account.id)
                                .map(|entry| entry.cooldown_until)
                                .unwrap_or(0)
                                .max(account.rate_limited_until.unwrap_or(0))),
                        );
                        runtime_object.insert(
                            "rateLimitReason".to_string(),
                            serde_json::to_value(&account.rate_limit_reason).unwrap_or(Value::Null),
                        );
                        runtime_object.insert(
                            "autoDisabled".to_string(),
                            json!(account.auto_disabled == Some(true)),
                        );
                    }
                    object.insert("runtime".to_string(), runtime_value);
                    // ccode free-plan usage, shown as the credits badge.
                    if account.provider == ProviderId::Ccode {
                        if let Some(usage) = ccode_usage.get(&account.id) {
                            if !usage.is_empty() {
                                object.insert("credits".to_string(), json!(usage));
                            }
                        }
                    }
                }
                value
            })
            .collect(),
    )
}

fn provider_json(config: &HubConfig, id: ProviderId) -> Value {
    let provider = config.providers.get(id);
    json!({
        "id": id.as_str(),
        "name": id.label(),
        "baseUrl": provider.base_url,
        "accountMode": provider.account_mode,
        "apiKey": if provider.api_key.is_empty() { Value::Null } else { json!("***") },
        "enabled": config.accounts.iter().any(|account| account.provider == id && account.enabled),
        "custom": false,
    })
}

/// built-in provider entries followed by one entry per configured custom endpoint.
fn providers_json(config: &HubConfig) -> Vec<Value> {
    let mut entries: Vec<Value> = registry::PROVIDER_ORDER
        .into_iter()
        .map(|id| provider_json(config, id))
        .collect();
    for custom in &config.custom_providers {
        entries.push(json!({
            "id": format!("custom:{}", custom.id),
            "name": custom.name,
            "baseUrl": custom.base_url,
            "accountMode": custom.account_mode,
            "apiKey": if custom.api_key.is_empty() { Value::Null } else { json!("***") },
            "enabled": custom.enabled,
            "custom": true,
        }));
    }
    entries
}

/// one summary row per configured custom provider, with models resolved from
/// the live catalog (canonical `<slug>/<model>` ids) and the cached fallback.
fn custom_providers_json(config: &HubConfig) -> Value {
    Value::Array(
        config
            .custom_providers
            .iter()
            .map(|custom| {
                json!({
                    "id": custom.id,
                    "name": custom.name,
                    "label": custom.label,
                    "baseUrl": custom.base_url,
                    "accountMode": custom.account_mode,
                    "enabled": custom.enabled,
                    "route": custom.route,
                    "warpId": custom.warp_id,
                    "weight": custom.weight,
                    "concurrency": custom.concurrency,
                    "apiKey": if custom.api_key.is_empty() { Value::Null } else { json!("***") },
                    "models": custom
                        .models
                        .iter()
                        .map(|model| {
                            json!({
                                "id": registry::custom_model_id(&custom.id, &model.id),
                                "name": model.name,
                                "contextWindow": model.context_window,
                                "maxOutputTokens": model.max_output_tokens,
                            })
                        })
                        .collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

async fn create_custom_provider(
    state: Arc<AppState>,
    request: Request<Incoming>,
) -> Response<Body> {
    let body = match read_json(request, 256 * 1024).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let base_url = body
        .get("baseUrl")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    let api_key = body
        .get("apiKey")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let account_mode = match body.get("accountMode").and_then(Value::as_str) {
        Some("round-robin") => astral_core::config::AccountMode::RoundRobin,
        _ => astral_core::config::AccountMode::Fallback,
    };
    let route = match body.get("route").and_then(Value::as_str) {
        Some("direct") => astral_core::config::EgressRoute::Direct,
        Some("warp") => astral_core::config::EgressRoute::Warp,
        _ => astral_core::config::EgressRoute::Auto,
    };
    let warp_id = body
        .get("warpId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let config = state.config();
    if config.custom_provider(&id).is_some() {
        return router::error(
            StatusCode::CONFLICT,
            "invalid_request",
            format!("custom provider {id} already exists"),
        );
    }
    let provider = astral_core::config::CustomProvider {
        id: id.clone(),
        name,
        label: String::new(),
        base_url: base_url.clone(),
        api_key: astral_core::config::Secret::new(api_key.clone()),
        account_mode,
        enabled: true,
        route,
        warp_id,
        weight: 1,
        concurrency: 2,
        models: Vec::new(),
    };
    match state
        .store
        .mutate(move |cfg| {
            if cfg
                .custom_providers
                .iter()
                .any(|item| item.id == provider.id)
            {
                return Err(astral_core::ConfigError(format!(
                    "custom provider {} already exists",
                    provider.id
                )));
            }
            cfg.custom_providers.push(provider);
            Ok(())
        })
        .await
    {
        Ok(_) => {
            // fetch the catalog once so models are usable right away.
            let next = state.config();
            let _ = crate::gateway::refresh_models(&state, &next, ProviderId::Custom).await;
            state
                .logs
                .publish("custom", json!({"created": id, "baseUrl": base_url}));
            router::json(StatusCode::CREATED, custom_providers_json(&state.config()))
        }
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

/// apply the account-level fields of a custom provider; shared by the account
/// endpoints and the provider patch so both stay in sync.
fn apply_custom_account_patch(custom: &mut astral_core::config::CustomProvider, patch: &Value) {
    if let Some(value) = patch.get("label").and_then(Value::as_str) {
        custom.label = value.trim().chars().take(80).collect();
    }
    if let Some(value) = patch
        .get("credential")
        .or_else(|| patch.get("apiKey"))
        .and_then(Value::as_str)
    {
        custom.api_key = astral_core::config::Secret::new(value.trim());
    }
    if let Some(value) = patch.get("enabled").and_then(Value::as_bool) {
        custom.enabled = value;
    }
    if let Some(value) = patch.get("route").and_then(Value::as_str) {
        custom.route = match value {
            "direct" => astral_core::config::EgressRoute::Direct,
            "warp" => astral_core::config::EgressRoute::Warp,
            _ => astral_core::config::EgressRoute::Auto,
        };
    }
    match patch.get("warpId") {
        Some(Value::Null) => custom.warp_id = None,
        Some(Value::String(value)) if !value.trim().is_empty() => {
            custom.warp_id = Some(value.trim().to_string());
        }
        _ => {}
    }
    if let Some(value) = patch.get("weight").and_then(Value::as_u64) {
        custom.weight = value as u32;
    }
    if let Some(value) = patch.get("concurrency").and_then(Value::as_u64) {
        custom.concurrency = value as u32;
    }
}

async fn patch_custom_provider(
    state: Arc<AppState>,
    request: Request<Incoming>,
    id: &str,
) -> Response<Body> {
    let patch = match read_json(request, 256 * 1024).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let id_owned = id.to_string();
    let name = patch
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let base_url = patch
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(|value| value.trim().trim_end_matches('/').to_string());
    let account_mode = patch
        .get("accountMode")
        .and_then(Value::as_str)
        .map(|value| match value {
            "round-robin" => astral_core::config::AccountMode::RoundRobin,
            _ => astral_core::config::AccountMode::Fallback,
        });
    match state
        .store
        .mutate(move |cfg| {
            let Some(custom) = cfg.custom_provider_mut(&id_owned) else {
                return Err(astral_core::ConfigError(format!(
                    "unknown custom provider: {id_owned}"
                )));
            };
            if let Some(value) = name {
                custom.name = value;
            }
            if let Some(value) = base_url {
                custom.base_url = value;
            }
            if let Some(value) = account_mode {
                custom.account_mode = value;
            }
            apply_custom_account_patch(custom, &patch);
            Ok(())
        })
        .await
    {
        Ok(_) => {
            let next = state.config();
            let _ = crate::gateway::refresh_models(&state, &next, ProviderId::Custom).await;
            router::json(StatusCode::OK, custom_providers_json(&state.config()))
        }
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

async fn delete_custom_provider(state: Arc<AppState>, id: &str) -> Response<Body> {
    let id_owned = id.to_string();
    let label = state
        .config()
        .custom_provider(id)
        .map(|custom| custom.account().label)
        .unwrap_or_default();
    match state
        .store
        .mutate(move |cfg| {
            let before = cfg.custom_providers.len();
            cfg.custom_providers.retain(|item| item.id != id_owned);
            if cfg.custom_providers.len() == before {
                Err(astral_core::ConfigError(format!(
                    "unknown custom provider: {id_owned}"
                )))
            } else {
                Ok(())
            }
        })
        .await
    {
        Ok(_) => {
            state.logs.publish(
                "account",
                json!({"deleted": format!("custom:{id}"), "label": label}),
            );
            // rebuild the in-memory catalog without the deleted slug.
            let next = state.config();
            let _ = crate::gateway::refresh_models(&state, &next, ProviderId::Custom).await;
            router::json(StatusCode::OK, json!({"ok": true}))
        }
        Err(error) => router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
    }
}

async fn system_json(state: &AppState) -> Value {
    let mut cpu = cpu_percent();
    if cpu.is_none() {
        tokio::time::sleep(Duration::from_millis(120)).await;
        cpu = cpu_percent();
    }
    json!({
        "service": state.service,
        "version": state.version,
        "uptimeMs": state.uptime_ms(),
        "bind": state
            .bind
            .try_read()
            .map(|addr| addr.to_string())
            .unwrap_or_else(|_| "127.0.0.1:0".to_string()),
        "configPath": state.store.path().display().to_string(),
        "bridge": {"configured": state.bridge.is_some(), "up": state.bridge_up().await},
        "cpu": cpu,
        "rss": rss_bytes(),
        "threads": std::thread::available_parallelism().map(|value| value.get()).unwrap_or(0),
        "requests": state.logs.stats().requests,
        "inflight": state.logs.stats().inflight,
    })
}

#[cfg(target_os = "linux")]
fn cpu_percent() -> Option<f64> {
    static SAMPLE: OnceLock<Mutex<Option<(u64, u64)>>> = OnceLock::new();
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().find(|line| line.starts_with("cpu "))?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|value| value.parse().ok())
        .collect();
    if values.len() < 5 {
        return None;
    }
    let idle = values[3].saturating_add(values[4]);
    let total: u64 = values.iter().copied().sum();
    let sample = SAMPLE.get_or_init(|| Mutex::new(None));
    let mut guard = sample.lock().ok()?;
    let previous = guard.replace((total, idle))?;
    let total_delta = total.saturating_sub(previous.0);
    if total_delta == 0 {
        return None;
    }
    let idle_delta = idle.saturating_sub(previous.1).min(total_delta);
    let busy = (total_delta - idle_delta) as f64;
    Some((busy * 100.0 / total_delta as f64).clamp(0.0, 100.0))
}

/// windows has no /proc; sample the system-wide idle/kernel/user counters.
#[cfg(windows)]
fn cpu_percent() -> Option<f64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    static SAMPLE: OnceLock<Mutex<Option<(u64, u64)>>> = OnceLock::new();
    let to_100ns = |ft: FILETIME| -> u64 {
        ((ft.dwHighDateTime as u64) << 32 | ft.dwLowDateTime as u64) / 10_000
    };
    let (mut idle, mut kernel, mut user) = (
        FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        },
        FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        },
        FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        },
    );
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let idle = to_100ns(idle);
    let total = to_100ns(kernel) + to_100ns(user);
    let sample = SAMPLE.get_or_init(|| Mutex::new(None));
    let mut guard = sample.lock().ok()?;
    let previous = guard.replace((total, idle))?;
    let total_delta = total.saturating_sub(previous.0);
    if total_delta == 0 {
        return None;
    }
    let idle_delta = idle.saturating_sub(previous.1).min(total_delta);
    let busy = (total_delta - idle_delta) as f64;
    Some((busy * 100.0 / total_delta as f64).clamp(0.0, 100.0))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn cpu_percent() -> Option<f64> {
    None
}

#[cfg(target_os = "linux")]
fn rss_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(pages * 4096)
}

#[cfg(windows)]
fn rss_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if ok == 0 {
        None
    } else {
        Some(counters.WorkingSetSize as u64)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn rss_bytes() -> Option<u64> {
    None
}

pub fn metrics(state: &AppState) -> String {
    let stats = state.logs.stats();
    let config = state.config();
    let mut out = String::new();
    out.push_str("# HELP astral_requests_total Total requests handled.\n");
    out.push_str("# TYPE astral_requests_total counter\n");
    out.push_str(&format!("astral_requests_total {}\n", stats.requests));
    out.push_str("# TYPE astral_failures_total counter\n");
    out.push_str(&format!("astral_failures_total {}\n", stats.failures));
    out.push_str("# TYPE astral_inflight gauge\n");
    out.push_str(&format!("astral_inflight {}\n", stats.inflight));
    out.push_str("# TYPE astral_prompt_tokens_total counter\n");
    out.push_str(&format!(
        "astral_prompt_tokens_total {}\n",
        stats.prompt_tokens
    ));
    out.push_str("# TYPE astral_completion_tokens_total counter\n");
    out.push_str(&format!(
        "astral_completion_tokens_total {}\n",
        stats.completion_tokens
    ));
    out.push_str("# TYPE astral_uptime_seconds gauge\n");
    out.push_str(&format!(
        "astral_uptime_seconds {}\n",
        state.uptime_ms() / 1000
    ));
    for id in registry::PROVIDER_ORDER {
        let enabled = config
            .accounts
            .iter()
            .filter(|account| account.provider == id && account.enabled)
            .count();
        out.push_str(&format!(
            "astral_provider_accounts{{provider=\"{}\"}} {}\n",
            id.as_str(),
            enabled
        ));
    }
    out
}

#[allow(clippy::result_large_err)]
async fn read_body(request: Request<Incoming>) -> bytes::Bytes {
    let mut incoming = request.into_body();
    let mut out = BytesMut::new();
    while let Some(frame) = incoming.frame().await {
        let Ok(frame) = frame else { break };
        if let Some(data) = frame.data_ref() {
            out.extend_from_slice(data);
        }
    }
    out.freeze()
}

#[allow(clippy::result_large_err)]
async fn read_json(request: Request<Incoming>, max: usize) -> Result<Value, Response<Body>> {
    let mut incoming = request.into_body();
    let mut out = BytesMut::new();
    while let Some(frame) = incoming.frame().await {
        match frame {
            Ok(frame) => {
                if let Some(data) = frame.data_ref() {
                    if out.len() + data.len() > max {
                        return Err(router::error(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "body_too_large",
                            "body too large",
                        ));
                    }
                    out.extend_from_slice(data);
                }
            }
            Err(error) => {
                return Err(router::error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    error.to_string(),
                ))
            }
        }
    }
    let bytes = out.freeze();
    serde_json::from_slice(&bytes).map_err(|error| {
        router::error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid JSON: {error}"),
        )
    })
}

fn deep_merge(target: &mut Value, patch: Value) {
    match (target, patch) {
        (Value::Object(target), Value::Object(patch)) => {
            for (key, value) in patch {
                if value.as_str() == Some("***") {
                    continue;
                }
                match target.get_mut(&key) {
                    Some(existing) if existing.is_object() && value.is_object() => {
                        deep_merge(existing, value);
                    }
                    _ => {
                        target.insert(key, value);
                    }
                }
            }
        }
        (target, patch) => *target = patch,
    }
}

pub(crate) fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buffer = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buffer);
    hex::encode(buffer)
}

fn query_limit(query: Option<&str>, default: usize) -> usize {
    query
        .unwrap_or("")
        .split('&')
        .find_map(|pair| pair.strip_prefix("limit="))
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
        .min(500)
}

#[cfg(test)]
mod tests {
    use super::*;
    use astral_core::config::{AccountMode, CustomProvider, EgressRoute, Secret};

    fn custom_provider() -> CustomProvider {
        CustomProvider {
            id: "acme".to_string(),
            name: "Acme AI".to_string(),
            label: "Acme key".to_string(),
            base_url: "https://api.acme.dev/v1".to_string(),
            api_key: Secret::new("secret"),
            account_mode: AccountMode::RoundRobin,
            enabled: true,
            route: EgressRoute::Direct,
            warp_id: None,
            weight: 1,
            concurrency: 2,
            models: Vec::new(),
        }
    }

    #[test]
    fn custom_providers_appear_as_providers_and_accounts() {
        let mut config = HubConfig::default();
        config.custom_providers.push(custom_provider());
        let providers = providers_json(&config);
        let custom = providers
            .iter()
            .find(|entry| entry["id"] == "custom:acme")
            .expect("custom provider entry");
        assert_eq!(custom["name"], "Acme AI");
        assert_eq!(custom["accountMode"], "round-robin");
        assert_eq!(custom["apiKey"], "***");
        assert_eq!(custom["custom"], true);

        let runtime = std::collections::HashMap::new();
        let credits = std::collections::HashMap::new();
        let accounts = accounts_value(&config, &runtime, &credits);
        let account = accounts
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == "custom:acme")
            .expect("synthetic custom account");
        assert_eq!(account["label"], "Acme key");
        assert_eq!(account["credential"], "***");
        assert_eq!(account["route"], "direct");
        assert_eq!(account["enabled"], true);
    }

    #[test]
    fn custom_account_patch_updates_label_key_and_route() {
        let mut custom = custom_provider();
        apply_custom_account_patch(
            &mut custom,
            &json!({
                "label": "new label",
                "credential": "new-key",
                "enabled": false,
                "route": "warp",
                "warpId": "warp-2",
                "weight": 3,
                "concurrency": 5
            }),
        );
        assert_eq!(custom.label, "new label");
        assert_eq!(custom.api_key.expose(), "new-key");
        assert!(!custom.enabled);
        assert_eq!(custom.route, EgressRoute::Warp);
        assert_eq!(custom.warp_id.as_deref(), Some("warp-2"));
        assert_eq!(custom.weight, 3);
        assert_eq!(custom.concurrency, 5);
    }
}
