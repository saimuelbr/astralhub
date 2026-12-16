use anyhow::{bail, Context, Result};
use reqwest::{Client, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::model::{StateResponse, SystemInfo, WarpResponse};

#[derive(Clone)]
pub struct Api {
    base: Arc<RwLock<String>>,
    client: Client,
}

impl Api {
    pub fn new(base: impl Into<String>) -> Result<Self> {
        let base = base.into().trim_end_matches('/').to_string();
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(30))
            .build()
            .context("http client")?;
        Ok(Self {
            base: Arc::new(RwLock::new(base)),
            client,
        })
    }

    /// change the gateway address after a runtime port change.
    pub fn set_base(&self, base: impl Into<String>) {
        let base = base.into().trim_end_matches('/').to_string();
        *self.base.write().unwrap() = base;
    }

    fn base(&self) -> String {
        self.base.read().unwrap().clone()
    }

    pub async fn get_value(&self, path: &str) -> Result<Value> {
        let response = self
            .client
            .get(format!("{}{path}", self.base()))
            .send()
            .await
            .with_context(|| format!("GET {path}"))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("{} {path}: {}", status.as_u16(), compact(&body));
        }
        serde_json::from_str(&body).with_context(|| format!("decode {path}"))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let value = self.get_value(path).await?;
        serde_json::from_value(value).with_context(|| format!("shape {path}"))
    }

    pub async fn state(&self) -> Result<StateResponse> {
        self.get("/api/state").await
    }

    pub async fn system(&self) -> Result<SystemInfo> {
        self.get("/api/system").await
    }

    pub async fn warp(&self) -> Result<WarpResponse> {
        self.get("/api/warp").await
    }

    pub async fn config(&self) -> Result<Value> {
        self.get_value("/api/config").await
    }

    pub async fn refresh_models(&self) -> Result<Value> {
        let response = self
            .client
            .post(format!("{}/api/models/refresh", self.base()))
            .timeout(Duration::from_secs(180))
            .json(&json!({}))
            .send()
            .await
            .context("POST /api/models/refresh")?;
        let response = ensure(response, "/api/models/refresh").await?;
        let text = response.text().await.unwrap_or_default();
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    pub async fn patch_config(&self, patch: Value) -> Result<()> {
        self.send_json(reqwest::Method::PATCH, "/api/config", patch)
            .await?;
        Ok(())
    }

    pub async fn post(&self, path: &str) -> Result<Value> {
        self.send_json(reqwest::Method::POST, path, json!({})).await
    }

    pub async fn post_json(&self, path: &str, body: Value) -> Result<Value> {
        self.send_json(reqwest::Method::POST, path, body).await
    }

    pub async fn patch_json(&self, path: &str, body: Value) -> Result<Value> {
        self.send_json(reqwest::Method::PATCH, path, body).await
    }

    pub async fn patch_account(&self, id: &str, body: Value) -> Result<()> {
        self.send_json(reqwest::Method::PATCH, &format!("/api/accounts/{id}"), body)
            .await?;
        Ok(())
    }

    pub async fn patch_provider(&self, provider: &str, body: Value) -> Result<()> {
        self.send_json(
            reqwest::Method::PATCH,
            &format!("/api/providers/{provider}"),
            body,
        )
        .await?;
        Ok(())
    }

    pub async fn donate_create(&self, body: Value) -> Result<Value> {
        self.post_json("/api/donations", body).await
    }

    pub async fn donate_get(&self, id: &str) -> Result<Value> {
        self.get_value(&format!("/api/donations/{id}")).await
    }

    pub async fn delete(&self, path: &str) -> Result<()> {
        let response = self
            .client
            .delete(format!("{}{path}", self.base()))
            .send()
            .await
            .with_context(|| format!("DELETE {path}"))?;
        ensure(response, path).await?;
        Ok(())
    }

    async fn send_json(&self, method: reqwest::Method, path: &str, body: Value) -> Result<Value> {
        let response = self
            .client
            .request(method, format!("{}{path}", self.base()))
            .json(&body)
            .send()
            .await
            .with_context(|| format!("request {path}"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("{} {path}: {}", status.as_u16(), compact(&text));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    pub async fn events(&self) -> Result<Response> {
        let response = self
            .client
            .get(format!("{}/api/events", self.base()))
            .timeout(Duration::from_secs(3_600))
            .send()
            .await
            .context("events request")?;
        ensure(response, "/api/events").await
    }

    pub async fn chat(&self, body: Value, hub_key: Option<&str>) -> Result<Response> {
        let mut request = self
            .client
            .post(format!("{}/v1/chat/completions", self.base()))
            .timeout(Duration::from_secs(300))
            .json(&body);
        // send the hub key when configured, matching cli auth; no key = open loopback.
        if let Some(key) = hub_key.filter(|value| !value.is_empty()) {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.context("chat request")?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            bail!("{}: {}", status.as_u16(), gateway_message(&text));
        }
        Ok(response)
    }
}

async fn ensure(response: Response, path: &str) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let text = response.text().await.unwrap_or_default();
    if status == StatusCode::NOT_IMPLEMENTED {
        bail!("unavailable in this build: {}", compact(&text));
    }
    bail!("{} {path}: {}", status.as_u16(), compact(&text));
}

/// collapse a gateway error body to one line. the gateway nests the upstream
/// payload as json strings, so walk the nesting and prefer the innermost message.
fn gateway_message(body: &str) -> String {
    fn dig(value: &serde_json::Value, depth: usize) -> Option<String> {
        if depth > 6 {
            return None;
        }
        match value {
            serde_json::Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.starts_with('{') || trimmed.starts_with('[') {
                    if let Ok(nested) = serde_json::from_str::<serde_json::Value>(trimmed) {
                        if let Some(found) = dig(&nested, depth + 1) {
                            return Some(found);
                        }
                    }
                }
                if trimmed.is_empty() {
                    None
                } else {
                    Some(compact(trimmed))
                }
            }
            serde_json::Value::Object(object) => {
                for key in ["message", "detail", "error"] {
                    if let Some(found) = object.get(key).and_then(|item| dig(item, depth + 1)) {
                        return Some(found);
                    }
                }
                None
            }
            serde_json::Value::Array(items) => items.iter().find_map(|item| dig(item, depth + 1)),
            _ => None,
        }
    }
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| dig(&value, 0))
        .unwrap_or_else(|| compact(body))
}

fn compact(body: &str) -> String {
    let body = body.trim();
    if body.len() > 240 {
        let head: String = body.chars().take(240).collect();
        format!("{head}…")
    } else {
        body.to_string()
    }
}
