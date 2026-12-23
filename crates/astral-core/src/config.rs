use crate::types::ModelInfo;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// a string never printed by debug or tracing.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("Secret(<empty>)")
        } else {
            f.write_str("Secret(***)")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    OpenCode,
    TokenHarbor,
    Nvidia,
    Sandbase,
    TokenRouter,
    Ccode,
    /// a user-defined openai-compatible endpoint; the concrete one is named by
    /// the requested model's `<slug>/` prefix.
    Custom,
}

impl ProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode",
            Self::TokenHarbor => "tokenharbor",
            Self::Nvidia => "nvidia",
            Self::Sandbase => "sandbase",
            Self::TokenRouter => "tokenrouter",
            Self::Ccode => "ccode",
            Self::Custom => "custom",
        }
    }

    /// display label used by the provider list and accounts strategy view.
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenCode => "OpenCode",
            Self::TokenHarbor => "Token Harbor",
            Self::Nvidia => "NVIDIA NIM",
            Self::Sandbase => "SandBase",
            Self::TokenRouter => "TokenRouter",
            Self::Ccode => "CCode",
            Self::Custom => "custom",
        }
    }

    /// default upstream base url (the path before `/chat/completions` and `/models`).
    pub fn default_base(self) -> &'static str {
        match self {
            Self::OpenCode => "https://opencode.ai/inference",
            Self::TokenHarbor => "https://tokenharbor.ai/v1",
            Self::Nvidia => "https://integrate.api.nvidia.com/v1",
            Self::Sandbase => "https://api.sandbase.ai/v1",
            Self::TokenRouter => "https://api.tokenrouter.com/v1",
            Self::Ccode => "https://api.ccode.si/v1",
            // custom endpoints carry their own base url per provider.
            Self::Custom => "",
        }
    }

    /// providers whose chat/models speak the plain openai schema.
    pub fn is_openai_compatible(self) -> bool {
        !matches!(self, Self::OpenCode)
    }
}

impl std::str::FromStr for ProviderId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "opencode" => Ok(Self::OpenCode),
            "tokenharbor" => Ok(Self::TokenHarbor),
            "nvidia" => Ok(Self::Nvidia),
            "sandbase" => Ok(Self::Sandbase),
            "tokenrouter" => Ok(Self::TokenRouter),
            "ccode" => Ok(Self::Ccode),
            "custom" => Ok(Self::Custom),
            other => Err(format!("unknown provider: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EgressRoute {
    Direct,
    Warp,
    #[default]
    Auto,
}

impl EgressRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Warp => "warp",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AccountMode {
    #[serde(rename = "fallback")]
    #[default]
    Fallback,
    #[serde(rename = "round-robin")]
    RoundRobin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: Secret,
    #[serde(default)]
    pub account_mode: AccountMode,
    /// administrator override for the upstream request body cap; most specific
    /// after the per-account limit and before the provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<usize>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            api_key: Secret::default(),
            account_mode: AccountMode::Fallback,
            max_request_bytes: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProvidersConfig {
    #[serde(default)]
    pub opencode: ProviderConfig,
    #[serde(default)]
    pub tokenharbor: ProviderConfig,
    #[serde(default)]
    pub nvidia: ProviderConfig,
    #[serde(default)]
    pub sandbase: ProviderConfig,
    #[serde(default)]
    pub tokenrouter: ProviderConfig,
    #[serde(default)]
    pub ccode: ProviderConfig,
    #[serde(default)]
    pub custom: ProviderConfig,
}

impl ProvidersConfig {
    /// provider config by id, so callers never hardcode a field name twice.
    pub fn get(&self, id: ProviderId) -> &ProviderConfig {
        match id {
            ProviderId::OpenCode => &self.opencode,
            ProviderId::TokenHarbor => &self.tokenharbor,
            ProviderId::Nvidia => &self.nvidia,
            ProviderId::Sandbase => &self.sandbase,
            ProviderId::TokenRouter => &self.tokenrouter,
            ProviderId::Ccode => &self.ccode,
            ProviderId::Custom => &self.custom,
        }
    }

    pub fn get_mut(&mut self, id: ProviderId) -> &mut ProviderConfig {
        match id {
            ProviderId::OpenCode => &mut self.opencode,
            ProviderId::TokenHarbor => &mut self.tokenharbor,
            ProviderId::Nvidia => &mut self.nvidia,
            ProviderId::Sandbase => &mut self.sandbase,
            ProviderId::TokenRouter => &mut self.tokenrouter,
            ProviderId::Ccode => &mut self.ccode,
            ProviderId::Custom => &mut self.custom,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PayloadGuardConfig {
    #[serde(default = "default_payload_guard_enabled")]
    pub enabled: bool,
    #[serde(default = "default_payload_safety_permille")]
    pub safety_permille: u16,
    #[serde(default = "default_payload_recovery_attempts")]
    pub recovery_attempts: u32,
    #[serde(default = "default_payload_default_limit_bytes")]
    pub default_limit_bytes: usize,
}

fn default_payload_guard_enabled() -> bool {
    true
}

fn default_payload_safety_permille() -> u16 {
    875
}

fn default_payload_recovery_attempts() -> u32 {
    3
}

fn default_payload_default_limit_bytes() -> usize {
    32 * 1024 * 1024
}

impl Default for PayloadGuardConfig {
    fn default() -> Self {
        Self {
            enabled: default_payload_guard_enabled(),
            safety_permille: default_payload_safety_permille(),
            recovery_attempts: default_payload_recovery_attempts(),
            default_limit_bytes: default_payload_default_limit_bytes(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayConfig {
    #[serde(default)]
    pub api_keys: Vec<Secret>,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    #[serde(default = "default_request_timeout_ms")]
    pub request_timeout_ms: u64,
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
    #[serde(default)]
    pub default_route: EgressRoute,
    #[serde(default = "default_warp_id")]
    pub default_warp_id: String,
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default)]
    pub payload: PayloadGuardConfig,
}

fn default_max_attempts() -> u32 {
    3
}
fn default_request_timeout_ms() -> u64 {
    300_000
}
fn default_max_body_bytes() -> usize {
    32 * 1024 * 1024
}
fn default_warp_id() -> String {
    "warp-1".to_string()
}

fn default_bind() -> String {
    "127.0.0.1:4319".to_string()
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            api_keys: Vec::new(),
            max_attempts: default_max_attempts(),
            request_timeout_ms: default_request_timeout_ms(),
            max_body_bytes: default_max_body_bytes(),
            default_route: EgressRoute::Auto,
            default_warp_id: default_warp_id(),
            bind: default_bind(),
            payload: PayloadGuardConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarpInstance {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_loopback")]
    pub host: String,
    pub port: u16,
    #[serde(default = "default_true")]
    pub manage: bool,
    #[serde(default = "default_true")]
    pub auto_start: bool,
}

fn default_true() -> bool {
    true
}
fn default_loopback() -> String {
    "127.0.0.1".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum WarpBackend {
    /// native in-process tunnels and connect proxies.
    #[default]
    Native,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarpConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub manage: bool,
    #[serde(default)]
    pub backend: WarpBackend,
    #[serde(default = "default_health_url")]
    pub health_url: String,
    #[serde(default = "default_probe_ttl_ms")]
    pub ttl_ms: u64,
    #[serde(default = "default_true")]
    pub fallback_direct: bool,
    #[serde(default)]
    pub instances: Vec<WarpInstance>,
}

fn default_health_url() -> String {
    "https://www.cloudflare.com/cdn-cgi/trace".to_string()
}
fn default_probe_ttl_ms() -> u64 {
    15_000
}

impl WarpConfig {
    /// pick the next free numeric slot so the ui can add an egress in one click.
    pub fn next_instance(&self) -> WarpInstance {
        let mut n = self.instances.len() + 1;
        loop {
            let id = format!("warp-{n}");
            let used = self.instances.iter().any(|instance| instance.id == id);
            if !used {
                break;
            }
            n += 1;
        }
        let port = self.free_port(n);
        let label = if n == 1 {
            "WARP".to_string()
        } else {
            format!("WARP {n}")
        };
        WarpInstance {
            id: format!("warp-{n}"),
            label,
            enabled: true,
            host: default_loopback(),
            port,
            manage: true,
            auto_start: true,
        }
    }

    /// first free port at or after `40000 + (n - 1)`, skipping used ports.
    fn free_port(&self, n: usize) -> u16 {
        let mut port = 40000u32 + (n.saturating_sub(1) as u32);
        loop {
            let candidate = u16::try_from(port).unwrap_or(u16::MAX);
            if !self
                .instances
                .iter()
                .any(|instance| instance.port == candidate)
            {
                return candidate;
            }
            port = port.saturating_add(1);
        }
    }

    /// ensure the default egresses exist so a fresh install starts with them.
    pub fn ensure_defaults(&mut self) {
        let defaults = WarpConfig::default();
        for instance in defaults.instances {
            if !self
                .instances
                .iter()
                .any(|existing| existing.id == instance.id)
            {
                self.instances.push(instance);
            }
        }
    }
}

/// a user-defined openai-compatible endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomProvider {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: Secret,
    #[serde(default)]
    pub account_mode: AccountMode,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub route: EgressRoute,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warp_id: Option<String>,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default = "default_concurrency")]
    pub concurrency: u32,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
}

impl CustomProvider {
    /// synthetic account backing this endpoint so the runtime pool can track
    /// its cooldown and concurrency like any other provider account.
    pub fn account(&self) -> Account {
        Account {
            id: format!("custom:{}", self.id),
            provider: ProviderId::Custom,
            label: if self.label.trim().is_empty() {
                self.name.clone()
            } else {
                self.label.clone()
            },
            credential: self.api_key.clone(),
            base_url: Some(self.base_url.trim_end_matches('/').to_string()),
            source: Some("custom".to_string()),
            refresh_token: None,
            expires_at: None,
            org_id: None,
            route: self.route,
            warp_id: self.warp_id.clone(),
            enabled: self.enabled,
            auto_disabled: None,
            rate_limited_until: None,
            rate_limit_reason: None,
            weight: self.weight,
            concurrency: self.concurrency,
            max_request_bytes: None,
            created_at: 0,
            updated_at: 0,
        }
    }
}

impl Default for WarpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            manage: true,
            backend: WarpBackend::default(),
            health_url: default_health_url(),
            ttl_ms: default_probe_ttl_ms(),
            fallback_direct: true,
            instances: vec![
                WarpInstance {
                    id: "warp-1".to_string(),
                    label: "WARP".to_string(),
                    enabled: true,
                    host: default_loopback(),
                    port: 40000,
                    manage: true,
                    auto_start: true,
                },
                WarpInstance {
                    id: "warp-2".to_string(),
                    label: "WARP 2".to_string(),
                    enabled: true,
                    host: default_loopback(),
                    port: 40001,
                    manage: true,
                    auto_start: true,
                },
            ],
        }
    }
}

/// how a combo tries its member models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ComboStrategy {
    /// try members in order until one answers.
    #[default]
    Fallback,
    /// start each request at the next member, rotating the primary.
    #[serde(rename = "round-robin")]
    RoundRobin,
}

impl ComboStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fallback => "fallback",
            Self::RoundRobin => "round-robin",
        }
    }
}

/// a named virtual model: a client requests `name` and the gateway tries the
/// listed real model ids in order (provider-prefixed or bare).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Combo {
    pub name: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub strategy: ComboStrategy,
}

/// native request transforms, applied in order before dispatch: `prompt_patch`
/// prepends the user instruction, `saver` compresses via lean-ctx, `rea_patch`
/// swaps security-policy paragraphs for reverse-engineering guidance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenConfig {
    #[serde(default = "default_true")]
    pub saver: bool,
    #[serde(default)]
    pub rea_patch: bool,
    #[serde(default)]
    pub prompt_patch: bool,
    #[serde(default)]
    pub prompt_patch_text: String,
}

impl Default for TokenConfig {
    fn default() -> Self {
        Self {
            saver: true,
            rea_patch: false,
            prompt_patch: false,
            prompt_patch_text: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: String,
    pub provider: ProviderId,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub credential: Secret,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    #[serde(default)]
    pub route: EgressRoute,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warp_id: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limited_until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_reason: Option<String>,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default = "default_concurrency")]
    pub concurrency: u32,
    /// the account's upstream request body cap, when the tier is known; absent
    /// means the tier is unknown and the provider default applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<usize>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

fn default_weight() -> u32 {
    1
}
fn default_concurrency() -> u32 {
    2
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubConfig {
    #[serde(default = "default_config_version")]
    pub version: u32,
    #[serde(default)]
    pub gateway: GatewayConfig,
    #[serde(default)]
    pub warp: WarpConfig,
    #[serde(default)]
    pub providers: ProvidersConfig,
    #[serde(default, deserialize_with = "deserialize_accounts")]
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    #[serde(default)]
    pub combos: Vec<Combo>,
    #[serde(default)]
    pub token: TokenConfig,
    #[serde(default)]
    pub custom_providers: Vec<CustomProvider>,
}

// skip accounts with an unknown provider so an older config still loads.
fn deserialize_accounts<'de, D>(deserializer: D) -> Result<Vec<Account>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<serde_json::Value>::deserialize(deserializer)?;
    let mut accounts = Vec::with_capacity(raw.len());
    for entry in raw {
        let known = entry
            .get("provider")
            .and_then(serde_json::Value::as_str)
            .and_then(|id| id.parse::<ProviderId>().ok())
            .is_some();
        if !known {
            continue;
        }
        accounts.push(serde_json::from_value(entry).map_err(serde::de::Error::custom)?);
    }
    Ok(accounts)
}

fn default_config_version() -> u32 {
    2
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            version: 2,
            gateway: GatewayConfig::default(),
            warp: WarpConfig::default(),
            providers: ProvidersConfig::default(),
            accounts: Vec::new(),
            aliases: BTreeMap::new(),
            combos: Vec::new(),
            token: TokenConfig::default(),
            custom_providers: Vec::new(),
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid config: {0}")]
pub struct ConfigError(pub String);

impl ConfigError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl From<String> for ConfigError {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ConfigError {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl HubConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.version != 2 {
            return Err(ConfigError::new(format!(
                "version must be 2, got {}",
                self.version
            )));
        }
        if self.gateway.max_attempts == 0 || self.gateway.max_attempts > 10 {
            return Err(ConfigError::new(
                "gateway.maxAttempts must be between 1 and 10",
            ));
        }
        if self.gateway.request_timeout_ms == 0 {
            return Err(ConfigError::new(
                "gateway.requestTimeoutMs must be positive",
            ));
        }
        if self.gateway.max_body_bytes == 0 {
            return Err(ConfigError::new("gateway.maxBodyBytes must be positive"));
        }
        if self.gateway.bind.parse::<std::net::SocketAddr>().is_err() {
            return Err(ConfigError::new(
                "gateway.bind must be an address like 127.0.0.1:4319",
            ));
        }
        if !(100..=1_000).contains(&self.gateway.payload.safety_permille) {
            return Err(ConfigError::new(
                "gateway.payload.safetyPermille must be between 100 and 1000",
            ));
        }
        if self.gateway.payload.recovery_attempts > 10 {
            return Err(ConfigError::new(
                "gateway.payload.recoveryAttempts must be at most 10",
            ));
        }
        if self.gateway.payload.default_limit_bytes == 0 {
            return Err(ConfigError::new(
                "gateway.payload.defaultLimitBytes must be positive",
            ));
        }
        validate_provider("providers.opencode", &self.providers.opencode)?;
        validate_provider("providers.tokenharbor", &self.providers.tokenharbor)?;
        validate_provider("providers.nvidia", &self.providers.nvidia)?;
        validate_provider("providers.sandbase", &self.providers.sandbase)?;
        validate_provider("providers.tokenrouter", &self.providers.tokenrouter)?;
        validate_provider("providers.ccode", &self.providers.ccode)?;
        validate_provider("providers.custom", &self.providers.custom)?;

        let mut custom_ids = std::collections::HashSet::new();
        for custom in &self.custom_providers {
            validate_custom_provider(custom)?;
            if !custom_ids.insert(custom.id.to_ascii_lowercase()) {
                return Err(ConfigError::new(format!(
                    "duplicate custom provider id: {}",
                    custom.id
                )));
            }
            if custom.weight == 0 || custom.weight > 20 {
                return Err(ConfigError::new(format!(
                    "custom provider {} weight must be between 1 and 20",
                    custom.id
                )));
            }
            if custom.concurrency == 0 || custom.concurrency > 64 {
                return Err(ConfigError::new(format!(
                    "custom provider {} concurrency must be between 1 and 64",
                    custom.id
                )));
            }
            if let Some(warp_id) = custom.warp_id.as_deref() {
                if !self.warp.instances.iter().any(|item| item.id == warp_id) {
                    return Err(ConfigError::new(format!(
                        "custom provider {} references unknown warp {}",
                        custom.id, warp_id
                    )));
                }
            }
            if custom.route == EgressRoute::Warp
                && custom
                    .warp_id
                    .as_deref()
                    .unwrap_or(&self.gateway.default_warp_id)
                    .is_empty()
            {
                return Err(ConfigError::new(format!(
                    "custom provider {} route=warp requires warpId or gateway.defaultWarpId",
                    custom.id
                )));
            }
        }

        let mut ids = std::collections::HashSet::new();
        let mut ports = std::collections::HashSet::new();
        for instance in &self.warp.instances {
            validate_warp_instance(instance)?;
            if !ids.insert(instance.id.clone()) {
                return Err(ConfigError::new(format!(
                    "duplicate warp id: {}",
                    instance.id
                )));
            }
            if !ports.insert((instance.host.clone(), instance.port)) {
                return Err(ConfigError::new(format!(
                    "duplicate warp endpoint: {}:{}",
                    instance.host, instance.port
                )));
            }
        }
        if !self.gateway.default_warp_id.is_empty()
            && !self
                .warp
                .instances
                .iter()
                .any(|item| item.id == self.gateway.default_warp_id)
        {
            return Err(ConfigError::new(format!(
                "gateway.defaultWarpId does not exist: {}",
                self.gateway.default_warp_id
            )));
        }

        let mut account_ids = std::collections::HashSet::new();
        for account in &self.accounts {
            if account.id.trim().is_empty() {
                return Err(ConfigError::new("account.id must not be empty"));
            }
            if !account_ids.insert(account.id.clone()) {
                return Err(ConfigError::new(format!(
                    "duplicate account id: {}",
                    account.id
                )));
            }
            if account.weight == 0 || account.weight > 20 {
                return Err(ConfigError::new(format!(
                    "account {} weight must be between 1 and 20",
                    account.id
                )));
            }
            if account.concurrency == 0 || account.concurrency > 64 {
                return Err(ConfigError::new(format!(
                    "account {} concurrency must be between 1 and 64",
                    account.id
                )));
            }
            if let Some(warp_id) = account.warp_id.as_deref() {
                if !self.warp.instances.iter().any(|item| item.id == warp_id) {
                    return Err(ConfigError::new(format!(
                        "account {} references unknown warp {}",
                        account.id, warp_id
                    )));
                }
            }
            if account.route == EgressRoute::Warp
                && account
                    .warp_id
                    .as_deref()
                    .unwrap_or(&self.gateway.default_warp_id)
                    .is_empty()
            {
                return Err(ConfigError::new(format!(
                    "account {} route=warp requires warpId or gateway.defaultWarpId",
                    account.id
                )));
            }
        }

        let mut combo_names = std::collections::HashSet::new();
        for combo in &self.combos {
            if combo.name.len() > 64
                || combo.name.is_empty()
                || !combo.name.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte == b'.'
                })
            {
                return Err(ConfigError::new(format!(
                    "combo name must match [a-zA-Z0-9_.-]{{1,64}}: {}",
                    combo.name
                )));
            }
            if !combo_names.insert(combo.name.clone()) {
                return Err(ConfigError::new(format!(
                    "duplicate combo name: {}",
                    combo.name
                )));
            }
            if combo.models.is_empty() {
                return Err(ConfigError::new(format!(
                    "combo {} must list at least one model",
                    combo.name
                )));
            }
        }
        Ok(())
    }

    /// look up a combo by name.
    pub fn combo(&self, name: &str) -> Option<&Combo> {
        self.combos.iter().find(|combo| combo.name == name)
    }

    /// look up a custom provider by id.
    pub fn custom_provider(&self, id: &str) -> Option<&CustomProvider> {
        self.custom_providers.iter().find(|p| p.id == id)
    }

    /// look up a custom provider by id, mutable.
    pub fn custom_provider_mut(&mut self, id: &str) -> Option<&mut CustomProvider> {
        self.custom_providers.iter_mut().find(|p| p.id == id)
    }

    /// accounts that back a provider id. custom endpoints use synthetic
    /// accounts derived from `custom_providers`, one per configured slug.
    pub fn accounts_for(&self, provider: ProviderId) -> Vec<Account> {
        if provider == ProviderId::Custom {
            return self
                .custom_providers
                .iter()
                .map(CustomProvider::account)
                .collect();
        }
        self.accounts
            .iter()
            .filter(|account| account.provider == provider)
            .cloned()
            .collect()
    }

    pub fn default_warp(&self) -> Option<&WarpInstance> {
        self.warp
            .instances
            .iter()
            .find(|item| item.id == self.gateway.default_warp_id)
    }

    /// first free label for a provider: `base`, else `base 2`, `base 3`, ... so a
    /// second account of the same kind never collides with an existing one.
    pub fn unique_account_label(&self, provider: ProviderId, base: &str) -> String {
        let base = base.trim();
        let base = if base.is_empty() {
            provider.as_str()
        } else {
            base
        };
        let taken = |candidate: &str| {
            self.accounts.iter().any(|account| {
                account.provider == provider && account.label.eq_ignore_ascii_case(candidate)
            })
        };
        if !taken(base) {
            return base.to_string();
        }
        let mut n = 2u32;
        loop {
            let candidate = format!("{base} {n}");
            if !taken(&candidate) {
                return candidate;
            }
            n = n.saturating_add(1);
        }
    }

    pub fn redacted(&self) -> Self {
        let mut clone = self.clone();
        clone.gateway.api_keys = clone
            .gateway
            .api_keys
            .iter()
            .map(|_| Secret::new("***"))
            .collect();
        clone.providers.opencode.api_key = Secret::new("***");
        clone.providers.tokenharbor.api_key = Secret::new("***");
        clone.providers.nvidia.api_key = Secret::new("***");
        clone.providers.sandbase.api_key = Secret::new("***");
        clone.providers.tokenrouter.api_key = Secret::new("***");
        clone.providers.ccode.api_key = Secret::new("***");
        clone.providers.custom.api_key = Secret::new("***");
        for custom in &mut clone.custom_providers {
            if !custom.api_key.is_empty() {
                custom.api_key = Secret::new("***");
            }
        }
        for account in &mut clone.accounts {
            if !account.credential.is_empty() {
                account.credential = Secret::new("***");
            }
            if account.refresh_token.is_some() {
                account.refresh_token = Some(Secret::new("***"));
            }
        }
        clone
    }
}

fn validate_provider(name: &str, provider: &ProviderConfig) -> Result<(), ConfigError> {
    if provider.base_url.len() > 500 {
        return Err(ConfigError::new(format!("{name}.baseUrl is too long")));
    }
    if !provider.base_url.is_empty() {
        let parsed = url::Url::parse(&provider.base_url)
            .map_err(|error| ConfigError::new(format!("{name}.baseUrl: {error}")))?;
        if parsed.scheme() != "https" && parsed.scheme() != "http" {
            return Err(ConfigError::new(format!("{name}.baseUrl must be http(s)")));
        }
    }
    Ok(())
}

fn validate_custom_provider(provider: &CustomProvider) -> Result<(), ConfigError> {
    let id = provider.id.as_str();
    if id.is_empty()
        || id.len() > 32
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        || id.parse::<ProviderId>().is_ok()
        || id == "combos"
    {
        return Err(ConfigError::new(format!(
            "custom provider id must be a unique [a-z0-9-]{{1,32}} slug, not a built-in provider: {id}"
        )));
    }
    if provider.name.trim().is_empty() || provider.name.chars().count() > 80 {
        return Err(ConfigError::new(format!(
            "custom provider {} name is empty or too long",
            provider.id
        )));
    }
    if provider.base_url.len() > 500 || provider.base_url.trim().is_empty() {
        return Err(ConfigError::new(format!(
            "custom provider {} baseUrl is required",
            provider.id
        )));
    }
    let parsed = url::Url::parse(&provider.base_url).map_err(|error| {
        ConfigError::new(format!("custom provider {} baseUrl: {error}", provider.id))
    })?;
    if parsed.scheme() != "https" && parsed.scheme() != "http" {
        return Err(ConfigError::new(format!(
            "custom provider {} baseUrl must be http(s)",
            provider.id
        )));
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return Err(ConfigError::new(format!(
            "custom provider {} baseUrl must not embed credentials",
            provider.id
        )));
    }
    Ok(())
}

fn validate_warp_instance(instance: &WarpInstance) -> Result<(), ConfigError> {
    if instance.id.len() > 32
        || instance.id.is_empty()
        || !instance
            .id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(ConfigError::new(format!(
            "warp id must match [a-z0-9-]{{1,32}}: {}",
            instance.id
        )));
    }
    if instance.host != "127.0.0.1" && instance.host != "::1" {
        return Err(ConfigError::new(format!(
            "warp {} host must be loopback, got {}",
            instance.id, instance.host
        )));
    }
    if instance.port < 1024 {
        return Err(ConfigError::new(format!(
            "warp {} port must be >= 1024",
            instance.id
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_guard_defaults_are_conservative() {
        let config = HubConfig::default();
        assert!(config.gateway.payload.enabled);
        assert_eq!(config.gateway.payload.safety_permille, 875);
        assert_eq!(config.gateway.payload.recovery_attempts, 3);
        assert_eq!(config.gateway.payload.default_limit_bytes, 32 * 1024 * 1024);
        // an old config with no `payload` block loads with the same defaults.
        let old: HubConfig = serde_json::from_value(serde_json::json!({"version": 2})).unwrap();
        assert_eq!(old.gateway.payload, PayloadGuardConfig::default());
    }

    #[test]
    fn payload_guard_validation_bounds() {
        let mut config = HubConfig::default();
        config.gateway.payload.safety_permille = 99;
        assert!(config.validate().is_err());
        config.gateway.payload.safety_permille = 1001;
        assert!(config.validate().is_err());
        config.gateway.payload.safety_permille = 875;
        config.gateway.payload.recovery_attempts = 11;
        assert!(config.validate().is_err());
        config.gateway.payload.recovery_attempts = 3;
        config.gateway.payload.default_limit_bytes = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn account_max_request_bytes_is_optional() {
        let account: Account =
            serde_json::from_value(serde_json::json!({"id": "a", "provider": "tokenharbor"}))
                .unwrap();
        assert_eq!(account.max_request_bytes, None);
        let account: Account = serde_json::from_value(
            serde_json::json!({"id": "a", "provider": "tokenharbor", "maxRequestBytes": 104857600}),
        )
        .unwrap();
        assert_eq!(account.max_request_bytes, Some(104_857_600));
    }

    #[test]
    fn default_warp_config_ships_two_egresses() {
        let config = WarpConfig::default();
        assert_eq!(config.instances.len(), 2);
        assert_eq!(config.instances[0].id, "warp-1");
        assert_eq!(config.instances[1].id, "warp-2");
        assert_eq!(config.instances[0].label, "WARP");
        assert_eq!(config.instances[1].label, "WARP 2");
        assert_eq!(config.instances[0].port, 40000);
        assert_eq!(config.instances[1].port, 40001);
    }

    #[test]
    fn next_instance_appends_the_next_number_and_port() {
        let config = WarpConfig::default();
        let third = config.next_instance();
        assert_eq!(third.id, "warp-3");
        assert_eq!(third.label, "WARP 3");
        assert_eq!(third.port, 40002);

        let mut config = config;
        config.instances.push(third);
        let fourth = config.next_instance();
        assert_eq!(fourth.id, "warp-4");
        assert_eq!(fourth.port, 40003);
    }

    #[test]
    fn next_instance_skips_used_ports() {
        let mut config = WarpConfig::default();
        config.instances[1].port = 40002;
        let next = config.next_instance();
        assert_eq!(next.id, "warp-3");
        assert_eq!(next.port, 40003);
    }

    #[test]
    fn ensure_defaults_restores_the_two_egresses() {
        let mut config = WarpConfig {
            instances: Vec::new(),
            ..WarpConfig::default()
        };
        config.ensure_defaults();
        assert_eq!(config.instances.len(), 2);
        // idempotent.
        config.ensure_defaults();
        assert_eq!(config.instances.len(), 2);
    }

    fn opencode_account(label: &str) -> Account {
        Account {
            id: label.to_string(),
            provider: ProviderId::OpenCode,
            label: label.to_string(),
            credential: Secret::new("token"),
            base_url: None,
            source: None,
            refresh_token: None,
            expires_at: None,
            org_id: None,
            route: EgressRoute::Direct,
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
    fn unique_account_label_numbers_duplicates() {
        let mut config = HubConfig::default();
        assert_eq!(
            config.unique_account_label(ProviderId::OpenCode, "OpenCode"),
            "OpenCode"
        );
        config.accounts.push(opencode_account("OpenCode"));
        assert_eq!(
            config.unique_account_label(ProviderId::OpenCode, "OpenCode"),
            "OpenCode 2"
        );
        config.accounts.push(opencode_account("OpenCode 2"));
        assert_eq!(
            config.unique_account_label(ProviderId::OpenCode, "OpenCode"),
            "OpenCode 3"
        );
        // case-insensitive: an existing "opencode" blocks "OpenCode".
        config.accounts.push(opencode_account("opencode 3"));
        assert_eq!(
            config.unique_account_label(ProviderId::OpenCode, "OpenCode"),
            "OpenCode 4"
        );
    }

    #[test]
    fn unique_account_label_scoped_per_provider() {
        // a tokenharbor account named "OpenCode" must not bump opencode's numbering.
        let mut config = HubConfig::default();
        let mut other = opencode_account("OpenCode");
        other.provider = ProviderId::TokenHarbor;
        config.accounts.push(other);
        assert_eq!(
            config.unique_account_label(ProviderId::OpenCode, "OpenCode"),
            "OpenCode"
        );
        assert_eq!(
            config.unique_account_label(ProviderId::TokenHarbor, "OpenCode"),
            "OpenCode 2"
        );
    }

    #[test]
    fn unique_account_label_falls_back_to_provider_name() {
        let config = HubConfig::default();
        assert_eq!(
            config.unique_account_label(ProviderId::Nvidia, "  "),
            "nvidia"
        );
    }

    fn custom(id: &str, base_url: &str) -> CustomProvider {
        CustomProvider {
            id: id.to_string(),
            name: format!("{id} endpoint"),
            label: String::new(),
            base_url: base_url.to_string(),
            api_key: Secret::new("key"),
            account_mode: AccountMode::Fallback,
            enabled: true,
            route: EgressRoute::Auto,
            warp_id: None,
            weight: 1,
            concurrency: 2,
            models: Vec::new(),
        }
    }

    #[test]
    fn custom_providers_validate_and_back_synthetic_accounts() {
        let mut config = HubConfig::default();
        config
            .custom_providers
            .push(custom("acme", "https://api.acme.dev/v1"));
        config.validate().unwrap();
        let accounts = config.accounts_for(ProviderId::Custom);
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].id, "custom:acme");
        assert_eq!(accounts[0].provider, ProviderId::Custom);
        assert_eq!(
            accounts[0].base_url.as_deref(),
            Some("https://api.acme.dev/v1")
        );

        // a second endpoint is independent, and duplicate slugs are rejected.
        config
            .custom_providers
            .push(custom("beta", "http://127.0.0.1:8080/v1"));
        config.validate().unwrap();
        assert_eq!(config.accounts_for(ProviderId::Custom).len(), 2);
        config
            .custom_providers
            .push(custom("acme", "https://api.acme.dev/v1"));
        assert!(config.validate().is_err());
    }

    #[test]
    fn custom_provider_rejects_bad_slug_and_url() {
        let mut config = HubConfig::default();
        for id in ["opencode", "combos", "Upper", "has space", ""] {
            config.custom_providers = vec![custom(id, "https://api.acme.dev/v1")];
            assert!(config.validate().is_err(), "slug {id:?} must be rejected");
        }
        for url in [
            "",
            "ftp://api.acme.dev",
            "https://user:pass@api.acme.dev/v1",
        ] {
            config.custom_providers = vec![custom("acme", url)];
            assert!(config.validate().is_err(), "url {url:?} must be rejected");
        }
    }
}
