use std::sync::Arc;
use std::time::Duration;

use astral_core::config::{Account, EgressRoute, ProviderId, Secret};
use astral_core::util::now_ms;
use astral_egress::bridge::BridgeRequest;
use astral_egress::client::RouteSelection;
use bytes::Bytes;
use hyper::StatusCode;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use url::Url;

use crate::state::AppState;

const DEVICE_BASE: &str = "https://opencode.ai/console/auth/device";
const MAX_LOGIN_BODY: usize = 256 * 1024;

#[derive(Debug, Clone)]
struct OpenCodeSession {
    id: String,
    status: String,
    name: String,
    route: EgressRoute,
    verification_uri: String,
    user_code: String,
    expires_at: i64,
    error: String,
    device_code: Option<String>,
    interval: u64,
    next_poll: i64,
}

#[derive(Default)]
struct LoginState {
    opencode: Option<OpenCodeSession>,
}

#[derive(Default)]
pub struct LoginManager {
    inner: Mutex<LoginState>,
}

impl OpenCodeSession {
    fn public(&self) -> Value {
        json!({
            "session": {
                "id": self.id,
                "status": self.status,
                "name": self.name,
                "route": self.route.as_str(),
                "verificationUri": self.verification_uri,
                "userCode": self.user_code,
                "expiresAt": self.expires_at,
                "error": self.error,
            },
            "status": self.status,
            "message": if self.error.is_empty() { message_for(&self.status) } else { self.error.as_str() },
        })
    }
}

fn message_for(status: &str) -> &'static str {
    match status {
        "starting" => "starting authorization",
        "pending" => "complete the authorization in your browser",
        "validating" => "validating account",
        "completed" => "account connected",
        "failed" => "authorization failed",
        "expired" => "authorization expired",
        "canceled" => "authorization canceled",
        _ => "idle",
    }
}

fn parse_route(value: Option<&Value>) -> EgressRoute {
    match value.and_then(Value::as_str).unwrap_or("auto") {
        "direct" => EgressRoute::Direct,
        "warp" => EgressRoute::Warp,
        _ => EgressRoute::Auto,
    }
}

fn clean_label(value: Option<&Value>, fallback: &str) -> String {
    let label = value.and_then(Value::as_str).unwrap_or("").trim();
    let label: String = label
        .chars()
        .filter(|ch| !ch.is_control())
        .take(80)
        .collect();
    if label.is_empty() {
        fallback.to_string()
    } else {
        label
    }
}

fn random_id() -> String {
    format!("oc_{}", crate::admin::random_hex(8))
}

pub async fn opencode_start(
    state: &Arc<AppState>,
    body: Value,
) -> Result<Value, (StatusCode, String)> {
    let requested = clean_label(body.get("name"), "OpenCode");
    let route = parse_route(body.get("route"));
    let config = state.config();
    // opencode accounts are auto-numbered when the label collides, so a second
    // sign-in never blocks on the first account's default name.
    let name = config.unique_account_label(ProviderId::OpenCode, &requested);

    {
        let guard = state.logins.inner.lock().await;
        if let Some(session) = &guard.opencode {
            if matches!(
                session.status.as_str(),
                "starting" | "pending" | "validating"
            ) {
                return Err((
                    StatusCode::CONFLICT,
                    "an OpenCode login is already in progress".to_string(),
                ));
            }
        }
    }

    let session = OpenCodeSession {
        id: crate::admin::random_hex(16),
        status: "starting".to_string(),
        name: name.clone(),
        route,
        verification_uri: String::new(),
        user_code: String::new(),
        expires_at: now_ms() + 15 * 60_000,
        error: String::new(),
        device_code: None,
        interval: 5,
        next_poll: 0,
    };
    let session_id = session.id.clone();
    state.logins.inner.lock().await.opencode = Some(session);

    if let Err(error) = start_device(state, &session_id).await {
        tracing::debug!(error = %error, "OpenCode device start failed");
        fail_session(state, &session_id, "failed", &error).await;
    }
    let guard = state.logins.inner.lock().await;
    let public = guard
        .opencode
        .as_ref()
        .map(OpenCodeSession::public)
        .unwrap_or_else(|| json!({"status":"failed","message":"session lost"}));
    drop(guard);
    Ok(public)
}

async fn start_device(state: &Arc<AppState>, session_id: &str) -> Result<(), String> {
    let route = state.config().gateway.default_route;
    let (route, proxy) = device_route(state, route)?;
    let payload = json!({"client_id":"opencode-cli","supports_org_scope":true});
    let (status, data) = bridge_json(
        state,
        &format!("{DEVICE_BASE}/code"),
        &payload,
        route,
        proxy,
        Duration::from_secs(30),
    )
    .await?;
    let device_code = data
        .get("device_code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let verification = data
        .get("verification_uri_complete")
        .or_else(|| data.get("verification_uri"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let verification = safe_verification(verification)?;
    let lifetime = data.get("expires_in").and_then(Value::as_u64).unwrap_or(0);
    if status != 200 || device_code.is_empty() || lifetime == 0 {
        return Err("authorization service unavailable".to_string());
    }
    let interval = data
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 60);
    let mut guard = state.logins.inner.lock().await;
    let Some(session) = guard
        .opencode
        .as_mut()
        .filter(|session| session.id == session_id)
    else {
        return Err("login session expired".to_string());
    };
    session.status = "pending".to_string();
    session.verification_uri = verification;
    session.user_code = data
        .get("user_code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    session.expires_at = now_ms() + (lifetime.min(900) as i64) * 1000;
    session.device_code = Some(device_code);
    session.interval = interval;
    session.next_poll = now_ms() + (interval as i64) * 1000;
    Ok(())
}

fn safe_verification(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(|ch| ch.is_control()) {
        return Err("invalid verification URL".to_string());
    }
    let base = Url::parse("https://opencode.ai").expect("valid base");
    let url = base
        .join(raw)
        .map_err(|_| "invalid verification URL".to_string())?;
    if url.scheme() != "https"
        || url.host_str() != Some("opencode.ai")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("invalid verification URL".to_string());
    }
    Ok(url.to_string())
}

fn device_route(
    state: &AppState,
    route: EgressRoute,
) -> Result<(EgressRoute, Option<String>), String> {
    let selection = state
        .egress
        .router()
        .select(route, None)
        .map_err(|error| error.to_string())?;
    Ok(match selection {
        RouteSelection::Direct => (EgressRoute::Direct, None),
        RouteSelection::Warp { address, .. } => {
            (EgressRoute::Warp, Some(format!("http://{address}")))
        }
    })
}

async fn bridge_json(
    state: &AppState,
    url: &str,
    payload: &Value,
    route: EgressRoute,
    proxy: Option<String>,
    timeout: Duration,
) -> Result<(u16, Value), String> {
    let client = state
        .bridge_client()
        .await
        .ok_or_else(|| "bridge unavailable".to_string())?;
    let mut request = BridgeRequest::new("POST", url)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(Bytes::from(payload.to_string()))
        .timeout(timeout);
    if route != EgressRoute::Direct {
        request = request.proxy(proxy);
    }
    let mut response = client
        .request(request)
        .await
        .map_err(|error| error.to_string())?;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .body
        .next_chunk()
        .await
        .map_err(|error| error.to_string())?
    {
        if body.len() + chunk.len() > MAX_LOGIN_BODY {
            return Err("login response too large".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    let data = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).map_err(|error| format!("invalid login response: {error}"))?
    };
    Ok((response.status, data))
}

pub async fn opencode_state(state: &Arc<AppState>) -> Value {
    let snapshot = {
        let guard = state.logins.inner.lock().await;
        guard.opencode.as_ref().cloned()
    };
    let Some(mut session) = snapshot else {
        return json!({"session": null, "status": "idle", "message": ""});
    };
    if matches!(
        session.status.as_str(),
        "starting" | "pending" | "validating"
    ) && now_ms() > session.expires_at
    {
        fail_session(state, &session.id, "expired", "authorization expired").await;
        session.status = "expired".to_string();
        session.verification_uri.clear();
        session.user_code.clear();
        return session.public();
    }
    if session.status == "pending" && now_ms() >= session.next_poll {
        poll_device(state, &session.id).await;
        let guard = state.logins.inner.lock().await;
        session = guard.opencode.as_ref().cloned().unwrap_or(session);
    }
    session.public()
}

async fn poll_device(state: &Arc<AppState>, session_id: &str) {
    let (device_code, route) = {
        let mut guard = state.logins.inner.lock().await;
        let Some(session) = guard
            .opencode
            .as_mut()
            .filter(|session| session.id == session_id)
        else {
            return;
        };
        if session.status != "pending" || now_ms() < session.next_poll {
            return;
        }
        session.next_poll = now_ms() + (session.interval as i64) * 1000;
        (
            session.device_code.clone().unwrap_or_default(),
            session.route,
        )
    };
    let (route, proxy) = match device_route(state, route) {
        Ok(value) => value,
        Err(error) => {
            fail_session(state, session_id, "failed", &error).await;
            return;
        }
    };
    if device_code.is_empty() {
        fail_session(state, session_id, "failed", "missing device code").await;
        return;
    }
    let payload = json!({
        "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
        "device_code": device_code,
        "client_id": "opencode-cli",
    });
    let result = bridge_json(
        state,
        &format!("{DEVICE_BASE}/token"),
        &payload,
        route,
        proxy,
        Duration::from_secs(30),
    )
    .await;
    let (status, data) = match result {
        Ok(value) => value,
        Err(error) => {
            fail_session(state, session_id, "failed", &error).await;
            return;
        }
    };
    let error = data.get("error").and_then(Value::as_str).unwrap_or("");
    if error == "authorization_pending" {
        return;
    }
    if error == "slow_down" {
        let mut guard = state.logins.inner.lock().await;
        if let Some(session) = guard
            .opencode
            .as_mut()
            .filter(|session| session.id == session_id)
        {
            session.interval = (session.interval + 5).min(60);
            session.next_poll = now_ms() + (session.interval as i64) * 1000;
        }
        return;
    }
    let access = data
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let refresh = data
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expires = data.get("expires_in").and_then(Value::as_u64).unwrap_or(0);
    if status != 200
        || access.is_empty()
        || refresh.is_empty()
        || expires == 0
        || expires > 366 * 24 * 3600
    {
        fail_session(
            state,
            session_id,
            "failed",
            if error.is_empty() {
                "OpenCode authorization not completed"
            } else {
                error
            },
        )
        .await;
        return;
    }
    let org_id = data
        .get("org_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    {
        let mut guard = state.logins.inner.lock().await;
        if let Some(session) = guard
            .opencode
            .as_mut()
            .filter(|session| session.id == session_id)
        {
            session.status = "validating".to_string();
        } else {
            return;
        }
    }
    let saved = save_opencode(state, session_id, access, refresh, expires, org_id).await;
    match saved {
        Ok(()) => {
            let mut guard = state.logins.inner.lock().await;
            if let Some(session) = guard
                .opencode
                .as_mut()
                .filter(|session| session.id == session_id)
            {
                session.status = "completed".to_string();
                session.verification_uri.clear();
                session.user_code.clear();
                session.error.clear();
                session.device_code = None;
            }
        }
        Err(error) => fail_session(state, session_id, "failed", &error).await,
    }
}

async fn save_opencode(
    state: &Arc<AppState>,
    session_id: &str,
    access: &str,
    refresh: &str,
    expires_in: u64,
    org_id: Option<String>,
) -> Result<(), String> {
    let (name, route) = {
        let guard = state.logins.inner.lock().await;
        let session = guard
            .opencode
            .as_ref()
            .filter(|session| session.id == session_id)
            .ok_or_else(|| "session lost".to_string())?;
        (session.name.clone(), session.route)
    };
    let expires_at = now_ms() + (expires_in as i64) * 1000;
    let access = access.to_string();
    let refresh = refresh.to_string();
    state
        .store
        .mutate(move |config| {
            if let Some(account) = config.accounts.iter_mut().find(|account| {
                account.provider == ProviderId::OpenCode && account.credential.expose() == access
            }) {
                account.refresh_token = Some(Secret::new(refresh));
                account.expires_at = Some(expires_at);
                account.org_id = org_id;
                account.source = Some("device".to_string());
                account.updated_at = now_ms();
                return Ok(());
            }
            // re-check uniqueness at save time: another account may have been
            // added while this login was pending.
            let label = config.unique_account_label(ProviderId::OpenCode, &name);
            config.accounts.push(Account {
                id: random_id(),
                provider: ProviderId::OpenCode,
                label,
                credential: Secret::new(access),
                base_url: None,
                source: Some("device".to_string()),
                refresh_token: Some(Secret::new(refresh)),
                expires_at: Some(expires_at),
                org_id,
                route,
                warp_id: None,
                enabled: true,
                auto_disabled: None,
                rate_limited_until: None,
                rate_limit_reason: None,
                weight: 1,
                concurrency: 2,
                max_request_bytes: None,
                created_at: now_ms(),
                updated_at: now_ms(),
            });
            Ok(())
        })
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn fail_session(state: &Arc<AppState>, id: &str, status: &str, error: &str) {
    let mut guard = state.logins.inner.lock().await;
    if let Some(session) = guard.opencode.as_mut().filter(|session| session.id == id) {
        session.status = status.to_string();
        session.error = error.chars().take(500).collect();
        session.verification_uri.clear();
        session.user_code.clear();
        session.device_code = None;
    }
}

pub async fn opencode_cancel(state: &Arc<AppState>) {
    let mut guard = state.logins.inner.lock().await;
    if let Some(session) = guard.opencode.as_mut() {
        if matches!(
            session.status.as_str(),
            "starting" | "pending" | "validating"
        ) {
            session.status = "canceled".to_string();
            session.verification_uri.clear();
            session.user_code.clear();
            session.device_code = None;
        }
    }
}
