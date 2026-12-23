//! donate proxy: forwards the desktop's requests to the official donations
//! worker over a direct egress (never warp), so the api url never has to be
//! baked into the ui. enabled only when the build provides the worker url.

use std::sync::Arc;
use std::time::Duration;

use astral_core::config::EgressRoute;
use astral_egress::client::EgressRequest;
use bytes::Bytes;
use hyper::{Method, Response, StatusCode};
use serde_json::Value;

use crate::router;
use crate::state::AppState;
use crate::Body;

// the official worker url, injected at build time. accepts either the CI variable
// name (`ASTRAL_DONATIONS_API_URL`) or the local script name (`ASTRAL_DONATE_API_URL`).
// empty in local/fork builds.
pub const DONATE_API_URL: &str = match option_env!("ASTRAL_DONATIONS_API_URL") {
    Some(url) if !url.is_empty() => url,
    _ => match option_env!("ASTRAL_DONATE_API_URL") {
        Some(url) => url,
        None => "",
    },
};

pub fn donate_enabled() -> bool {
    !DONATE_API_URL.is_empty()
}

/// forward one request to the worker. `suffix` is everything after `/api/`.
/// the worker is always reached directly, bypassing warp entirely.
#[allow(clippy::result_large_err)]
pub async fn proxy(
    state: Arc<AppState>,
    method: Method,
    suffix: &str,
    body_bytes: Bytes,
) -> Result<(StatusCode, Value), Response<Body>> {
    if !donate_enabled() {
        return Err(router::error(
            StatusCode::NOT_FOUND,
            "donate_disabled",
            "donate is not enabled in this build",
        ));
    }
    let base = DONATE_API_URL.trim_end_matches('/');
    let url = format!("{base}/api/{suffix}");
    let mut request = EgressRequest::new(method, url)
        .route(EgressRoute::Direct, None)
        .timeout(Duration::from_secs(20))
        .header("content-type", "application/json")
        .header("user-agent", "astral-hub");
    if !body_bytes.is_empty() {
        request = request.body(body_bytes);
    }
    let response = state.egress.send(request).await.map_err(|error| {
        router::error(
            StatusCode::BAD_GATEWAY,
            "donate_unreachable",
            format!("donate worker unreachable: {error}"),
        )
    })?;
    let status = response.status;
    let bytes = collect_body(response).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, value))
}

async fn collect_body(mut response: astral_egress::client::EgressResponse) -> Bytes {
    use http_body_util::BodyExt;
    let mut out = bytes::BytesMut::new();
    while let Some(frame) = response.body.frame().await {
        let Ok(frame) = frame else { break };
        if let Some(data) = frame.data_ref() {
            out.extend_from_slice(data);
        }
    }
    out.freeze()
}

#[cfg(test)]
mod tests {
    use super::{donate_enabled, DONATE_API_URL};

    #[test]
    fn enabled_matches_compiled_url() {
        assert_eq!(donate_enabled(), !DONATE_API_URL.is_empty());
    }

    #[test]
    fn compiled_url_is_a_secure_target_or_empty() {
        if DONATE_API_URL.is_empty() {
            return;
        }
        // release builds bake the configured worker url; only https or a local
        // dev url is accepted, so plaintext remote endpoints are rejected.
        let allowed = DONATE_API_URL.starts_with("https://")
            || DONATE_API_URL.starts_with("http://127.0.0.1")
            || DONATE_API_URL.starts_with("http://localhost");
        assert!(allowed, "unexpected compiled donate url: {DONATE_API_URL}");
    }
}
