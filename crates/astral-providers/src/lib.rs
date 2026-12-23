//! provider-specific request shaping.
//!
//! no transport lives here: this crate prepares headers and bodies and
//! transforms response bytes, while the server drives the bridge.

pub mod identity;
pub mod openai;
pub mod opencode;
pub mod registry;
pub mod shape;

use astral_core::config::ProviderId;
use bytes::Bytes;

/// how the server reaches the upstream for a prepared request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// opencode goes through the bun bridge to keep its tls fingerprint.
    Bridge,
    /// standard https via the rust egress client.
    Egress,
}

/// how a streaming response body must be reshaped before it reaches the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamKind {
    /// passthrough, only tool names are restored.
    #[default]
    OpenAi,
    /// the upstream streams responses api events; they are folded into chat
    /// completion chunks before the client sees them.
    Responses,
}

#[derive(Debug, Clone)]
pub struct PreparedChat {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub upstream_model: String,
    pub transport: Transport,
    pub renames: std::collections::BTreeMap<String, String>,
    pub forced_stream: bool,
    pub stream: StreamKind,
}

#[derive(Debug, Clone)]
pub struct PreparedGet {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub transport: Transport,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("provider request is invalid: {0}")]
    Invalid(String),
    #[error("provider model is missing")]
    MissingModel,
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

pub fn resolve_model(
    requested: &str,
    aliases: &std::collections::BTreeMap<String, String>,
) -> Result<(ProviderId, String), ProviderError> {
    registry::resolve_model(requested, aliases)
}
