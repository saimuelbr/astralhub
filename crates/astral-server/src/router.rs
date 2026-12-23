use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use astral_core::config::ProviderId;
use http::HeaderValue;
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};

use crate::state::AppState;
use crate::{full_response, Body};

const MAX_URI: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;

pub async fn handle(
    state: Arc<AppState>,
    request: Request<Incoming>,
    peer: SocketAddr,
) -> Result<Response<Body>, std::convert::Infallible> {
    let request_id = ulid();
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let mut response = dispatch(state, request, peer).await;
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response.headers_mut().insert(
        "x-astral-version",
        HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
    );
    tracing::debug!(%method, %path, status = %response.status(), %request_id, "request");
    Ok(response)
}

async fn dispatch(
    state: Arc<AppState>,
    request: Request<Incoming>,
    peer: SocketAddr,
) -> Response<Body> {
    if request.uri().to_string().len() > MAX_URI {
        return error(
            StatusCode::URI_TOO_LONG,
            "invalid_request",
            "request URI too long",
        );
    }
    if request.headers().len() > MAX_HEADERS {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "too many headers",
        );
    }
    let header_bytes: usize = request
        .headers()
        .iter()
        .map(|(name, value)| name.as_str().len() + value.as_bytes().len())
        .sum();
    if header_bytes > 64 * 1024 {
        return error(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "invalid_request",
            "headers too large",
        );
    }

    let path = request.uri().path();
    let admin = path == "/api" || path.starts_with("/api/") || path == "/auth-callback";
    if admin {
        if !peer.ip().is_loopback() {
            return error(
                StatusCode::FORBIDDEN,
                "unauthorized",
                "admin is loopback only",
            );
        }
        if !host_is_loopback(&request) {
            return error(
                StatusCode::FORBIDDEN,
                "unauthorized",
                "admin requires a loopback Host",
            );
        }
        if request
            .headers()
            .get("origin")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|origin| !origin_is_loopback(origin))
        {
            return error(
                StatusCode::FORBIDDEN,
                "unauthorized",
                "cross-origin admin request rejected",
            );
        }
        if path != "/auth-callback" && !admin_authorized(&request) {
            return error(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "admin token required",
            );
        }
        return crate::admin::handle(state, request).await;
    }

    // loopback health probes expose no provider data, so they stay key-free even with a gateway key set.
    let local_health = matches!(path, "/health" | "/live") && peer.ip().is_loopback();
    if !local_health {
        if let Err(response) = gateway_authorized(&state, &request, peer) {
            return response;
        }
    }

    match (request.method(), path) {
        (&Method::GET, "/health") => json(StatusCode::OK, state.health().await),
        (&Method::GET, "/live") => full_response(StatusCode::OK, "ok"),
        (&Method::GET, "/metrics") => {
            let text = crate::admin::metrics(&state);
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/plain; version=0.0.4")
                .header("cache-control", "no-store")
                .body(crate::full_response(StatusCode::OK, text).into_body())
                .expect("valid response")
        }
        (&Method::GET, "/v1/models") => crate::gateway::models(state, None).await,
        // combos follow the provider route convention: a virtual provider named `combos`.
        (&Method::GET, "/combos/v1") | (&Method::GET, "/combos/v1/models") => {
            crate::gateway::combos(state).await
        }
        // legacy alias kept for existing clients.
        (&Method::GET, "/v1/combos") => crate::gateway::combos(state).await,
        (&Method::POST, "/v1/chat/completions") => crate::gateway::chat(state, request, None).await,
        // chat routed through a combo only; other model ids are rejected so the
        // `/combos/v1` route cannot silently serve a real provider model.
        (&Method::POST, "/combos/v1/chat/completions") => {
            crate::gateway::combo_chat(state, request).await
        }
        (&Method::GET, "/opencode/v1") => json(
            StatusCode::OK,
            serde_json::json!({
                "provider": "opencode",
                "status": "ok",
                "endpoints": ["/opencode/v1/models", "/opencode/v1/chat/completions"]
            }),
        ),
        (&Method::GET, "/opencode/v1/models") => {
            crate::gateway::models(state, Some(ProviderId::OpenCode)).await
        }
        (&Method::POST, "/opencode/v1/chat/completions") => {
            crate::gateway::chat(
                state,
                request,
                Some(crate::gateway::Scope::Provider(ProviderId::OpenCode)),
            )
            .await
        }
        (&Method::GET, "/tokenharbor/v1") => json(
            StatusCode::OK,
            serde_json::json!({
                "provider": "tokenharbor",
                "status": "ok",
                "endpoints": ["/tokenharbor/v1/models", "/tokenharbor/v1/chat/completions"]
            }),
        ),
        (&Method::GET, "/tokenharbor/v1/models") => {
            crate::gateway::models(state, Some(ProviderId::TokenHarbor)).await
        }
        (&Method::POST, "/tokenharbor/v1/chat/completions") => {
            crate::gateway::chat(
                state,
                request,
                Some(crate::gateway::Scope::Provider(ProviderId::TokenHarbor)),
            )
            .await
        }
        (&Method::GET, "/nvidia/v1") => json(
            StatusCode::OK,
            serde_json::json!({
                "provider": "nvidia",
                "status": "ok",
                "endpoints": ["/nvidia/v1/models", "/nvidia/v1/chat/completions"]
            }),
        ),
        (&Method::GET, "/nvidia/v1/models") => {
            crate::gateway::models(state, Some(ProviderId::Nvidia)).await
        }
        (&Method::POST, "/nvidia/v1/chat/completions") => {
            crate::gateway::chat(
                state,
                request,
                Some(crate::gateway::Scope::Provider(ProviderId::Nvidia)),
            )
            .await
        }
        (&Method::GET, "/sandbase/v1") => json(
            StatusCode::OK,
            serde_json::json!({
                "provider": "sandbase",
                "status": "ok",
                "endpoints": ["/sandbase/v1/models", "/sandbase/v1/chat/completions"]
            }),
        ),
        (&Method::GET, "/sandbase/v1/models") => {
            crate::gateway::models(state, Some(ProviderId::Sandbase)).await
        }
        (&Method::POST, "/sandbase/v1/chat/completions") => {
            crate::gateway::chat(
                state,
                request,
                Some(crate::gateway::Scope::Provider(ProviderId::Sandbase)),
            )
            .await
        }
        (&Method::GET, "/tokenrouter/v1") => json(
            StatusCode::OK,
            serde_json::json!({
                "provider": "tokenrouter",
                "status": "ok",
                "endpoints": ["/tokenrouter/v1/models", "/tokenrouter/v1/chat/completions"]
            }),
        ),
        (&Method::GET, "/tokenrouter/v1/models") => {
            crate::gateway::models(state, Some(ProviderId::TokenRouter)).await
        }
        (&Method::POST, "/tokenrouter/v1/chat/completions") => {
            crate::gateway::chat(
                state,
                request,
                Some(crate::gateway::Scope::Provider(ProviderId::TokenRouter)),
            )
            .await
        }
        (&Method::GET, "/ccode/v1") => json(
            StatusCode::OK,
            serde_json::json!({
                "provider": "ccode",
                "status": "ok",
                "endpoints": ["/ccode/v1/models", "/ccode/v1/chat/completions", "/ccode/v1/limits"]
            }),
        ),
        (&Method::GET, "/ccode/v1/models") => {
            crate::gateway::models(state, Some(ProviderId::Ccode)).await
        }
        (&Method::POST, "/ccode/v1/chat/completions") => {
            crate::gateway::chat(
                state,
                request,
                Some(crate::gateway::Scope::Provider(ProviderId::Ccode)),
            )
            .await
        }
        (&Method::GET, "/ccode/v1/limits") => match crate::gateway::ccode_limits(&state).await {
            Ok(value) => json(StatusCode::OK, value),
            Err(message) => error(StatusCode::BAD_GATEWAY, "upstream_error", message),
        },
        (
            method,
            "/v1/models"
            | "/v1/combos"
            | "/combos/v1"
            | "/combos/v1/models"
            | "/combos/v1/chat/completions"
            | "/v1/chat/completions"
            | "/health"
            | "/live"
            | "/metrics",
        ) => {
            let allow = if path.ends_with("chat/completions") {
                "POST"
            } else {
                "GET"
            };
            let _ = method;
            method_not_allowed(allow)
        }
        _ if path.starts_with("/custom/") => custom_route(state, request).await,
        _ if path.starts_with("/v1/") || path.contains("/v1/") => {
            error(StatusCode::NOT_FOUND, "invalid_request", "unknown route")
        }
        _ => error(StatusCode::NOT_FOUND, "invalid_request", "not found"),
    }
}

async fn custom_route(state: Arc<AppState>, request: Request<Incoming>) -> Response<Body> {
    use crate::gateway::Scope;
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method, segments.as_slice()) {
        (Method::GET, ["custom", "v1"]) => {
            let config = state.config();
            let providers: Vec<serde_json::Value> = config
                .custom_providers
                .iter()
                .map(|custom| {
                    serde_json::json!({
                        "id": custom.id,
                        "name": custom.name,
                        "baseUrl": custom.base_url,
                        "endpoints": [
                            format!("/custom/{}/v1/models", custom.id),
                            format!("/custom/{}/v1/chat/completions", custom.id),
                        ],
                    })
                })
                .collect();
            json(
                StatusCode::OK,
                serde_json::json!({"provider": "custom", "status": "ok", "providers": providers}),
            )
        }
        (Method::GET, ["custom", "v1", "models"]) => {
            crate::gateway::models(state, Some(ProviderId::Custom)).await
        }
        (Method::GET, ["custom", slug, "v1"]) => {
            if !state
                .config()
                .custom_providers
                .iter()
                .any(|c| c.id == *slug)
            {
                return error(
                    StatusCode::NOT_FOUND,
                    "invalid_request",
                    format!("unknown custom provider: {slug}"),
                );
            }
            json(
                StatusCode::OK,
                serde_json::json!({
                    "provider": "custom",
                    "id": slug,
                    "status": "ok",
                    "endpoints": [
                        format!("/custom/{slug}/v1/models"),
                        format!("/custom/{slug}/v1/chat/completions"),
                    ],
                }),
            )
        }
        (Method::GET, ["custom", slug, "v1", "models"]) => {
            crate::gateway::custom_models(state, slug).await
        }
        (Method::POST, ["custom", slug, "v1", "chat", "completions"]) => {
            crate::gateway::chat(state, request, Some(Scope::Custom(slug.to_string()))).await
        }
        (Method::POST, ["custom", "v1", "chat", "completions"]) => {
            crate::gateway::chat(state, request, None).await
        }
        _ => error(StatusCode::NOT_FOUND, "invalid_request", "not found"),
    }
}

pub fn json(status: StatusCode, value: serde_json::Value) -> Response<Body> {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .body(crate::full_response(status, body).into_body())
        .expect("valid response")
}

pub fn html(status: StatusCode, body: impl Into<String>) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "text/html; charset=utf-8")
        .header("cache-control", "no-store")
        .body(crate::full_response(status, body.into().into_bytes()).into_body())
        .expect("valid response")
}

pub fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response<Body> {
    json(
        status,
        serde_json::json!({
            "error": {
                "message": message.into(),
                "type": "astral_error",
                "code": code,
            }
        }),
    )
}

fn method_not_allowed(allow: &str) -> Response<Body> {
    let mut response = error(
        StatusCode::METHOD_NOT_ALLOWED,
        "invalid_request",
        "method not allowed",
    );
    if let Ok(value) = HeaderValue::from_str(allow) {
        response.headers_mut().insert("allow", value);
    }
    response
}

#[allow(clippy::result_large_err)]
fn gateway_authorized(
    state: &AppState,
    request: &Request<Incoming>,
    peer: SocketAddr,
) -> Result<(), Response<Body>> {
    let config = state.config();
    let keys = &config.gateway.api_keys;
    let presented = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    let presented_bytes = presented.as_bytes();

    if !keys.is_empty() {
        if keys
            .iter()
            .any(|key| constant_time_eq(key.expose().as_bytes(), presented_bytes))
        {
            return Ok(());
        }
        return Err(error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid gateway key",
        ));
    }

    // no gateway key configured: loopback allowed, remote needs one.
    if peer.ip().is_loopback() {
        return Ok(());
    }
    Err(error(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "gateway key required for non-loopback clients",
    ))
}

fn admin_authorized(request: &Request<Incoming>) -> bool {
    match std::env::var("ASTRAL_ADMIN_TOKEN") {
        Ok(token) if !token.is_empty() => request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|presented| constant_time_eq(token.as_bytes(), presented.as_bytes())),
        _ => true,
    }
}

fn host_is_loopback(request: &Request<Incoming>) -> bool {
    let Some(host) = request
        .headers()
        .get("host")
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let host = host.trim();
    if let Some(rest) = host.strip_prefix('[') {
        return rest.starts_with("::1]");
    }
    let name = host.split(':').next().unwrap_or(host);
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

fn origin_is_loopback(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    url.host_str()
        .and_then(|host| host.parse::<IpAddr>().ok())
        .map(|ip| ip.is_loopback())
        .unwrap_or_else(|| {
            url.host_str()
                .is_some_and(|host| host.eq_ignore_ascii_case("localhost"))
        })
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

/// crockford base32 ulid: 48-bit millisecond timestamp plus 80 random bits.
pub fn ulid() -> String {
    use rand::RngCore;
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let mut random = [0u8; 10];
    rand::rng().fill_bytes(&mut random);
    let mut out = String::with_capacity(26);
    for shift in (0..10).rev() {
        out.push(ALPHABET[((now >> (shift * 5)) & 31) as usize] as char);
    }
    let mut bits: u128 = 0;
    for byte in random {
        bits = (bits << 8) | u128::from(byte);
    }
    for shift in (0..16).rev() {
        out.push(ALPHABET[((bits >> (shift * 5)) & 31) as usize] as char);
    }
    out
}

pub fn request_id() -> String {
    ulid()
}
