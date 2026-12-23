use chrono::{Local, TimeZone};
use serde::Deserialize;
use serde_json::Value;
use slint::SharedString;

use crate::{
    AccountItem, ComboItem, ConsoleItem, CustomEndpointItem, ModelItem, RequestItem, WarpItem,
};

#[derive(Clone, Default)]
pub struct SettingsSnapshot {
    pub port: SharedString,
    pub default_route: SharedString,
    pub default_warp: SharedString,
    pub fallback_direct: bool,
    pub max_attempts: SharedString,
    pub max_body_mb: SharedString,
    pub config_path: SharedString,
    pub config_version: SharedString,
    pub gateway_key: SharedString,
    pub gateway_key_set: bool,
}

/// a real model with metadata to compute combo effective windows.
#[derive(Clone, Default)]
pub struct CatalogEntry {
    pub id: String, // provider/model
    pub label: String,
    pub provider: String,
    pub context: u64,
    pub output: u64,
}

#[derive(Clone, Default)]
pub struct ViewState {
    pub accounts: Vec<AccountItem>,
    pub requests: Vec<RequestItem>,
    pub console: Vec<ConsoleItem>,
    pub notifications: Vec<ConsoleItem>,
    pub console_unread: i32,
    pub warps: Vec<WarpItem>,
    pub models: Vec<ModelItem>,
    pub model_names: Vec<String>,
    /// provider models with context/output, used by the combo picker.
    pub catalog: Vec<CatalogEntry>,
    pub combos: Vec<ComboItem>,
    pub connected: bool,
    pub version: String,
    pub requests_value: String,
    pub success_value: String,
    pub inflight_value: String,
    pub p95_value: String,
    pub uptime: String,
    pub rss: String,
    pub bridge: String,
    pub bridge_up: bool,
    pub bind: String,
    pub config_path: String,
    pub model_filter: String,
    pub model_free_only: bool,
    pub request_filter: i32,
    pub settings: Option<SettingsSnapshot>,
    pub provider_names: Vec<String>,
    pub provider_ids: Vec<String>,
    pub provider_strategies: Vec<i32>,
    pub token_saver: bool,
    pub token_rea_patch: bool,
    pub token_prompt_patch: bool,
    pub token_prompt_patch_text: String,
    pub custom_providers: Vec<CustomEndpointItem>,
}

// transient state for the donate form and its charge.
#[derive(Clone, Default)]
pub struct DonateView {
    pub id: String,
    pub amount: String,
    pub status: String,
    #[allow(dead_code)]
    pub donor_name: String,
    #[allow(dead_code)]
    pub message: String,
    pub copy_paste: String,
    pub qr_base64: String,
    pub paid: bool,
    /// show the "Pay with Pix" card (a live, unresolved charge).
    pub show_pay_card: bool,
    /// show the success card (set 3s after confirmation).
    pub success: bool,
    /// a corrupt persisted store blocks new charges until repaired.
    pub blocked: bool,
    /// a charge request is in flight; the button shows a spinner and ignores clicks.
    pub busy: bool,
    /// this build ships a donations api url; when false the button stays inert.
    pub enabled: bool,
    pub stats: String,
    pub presets: Vec<i32>,
}

impl DonateView {
    pub fn status_label(&self) -> String {
        match self.status.as_str() {
            "paid" => "Donation confirmed. Thank you!".to_string(),
            "expired" => "Charge expired. Please generate a new one.".to_string(),
            "failed" => "Payment failed. Please try again.".to_string(),
            "pending" | "creating" => "Waiting for payment…".to_string(),
            other => other.to_string(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateResponse {
    #[serde(default)]
    pub accounts: Vec<AccountDto>,
    #[serde(default)]
    pub models: ModelsDto,
    #[serde(default)]
    pub stats: StatsDto,
    #[serde(default)]
    pub logs: Vec<LogDto>,
    #[serde(default)]
    pub console: Vec<ConsoleDto>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub uptime_ms: u64,
    #[serde(default)]
    pub providers: Vec<ProviderDto>,
    #[serde(default)]
    pub custom_providers: Vec<CustomProviderDto>,
    #[serde(default)]
    pub combos: Vec<ComboDto>,
    #[serde(default)]
    pub token: Option<TokenDto>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomProviderDto {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub models: Vec<Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ComboDto {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub strategy: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenDto {
    #[serde(default = "default_true_bool")]
    pub saver: bool,
    #[serde(default)]
    pub rea_patch: bool,
    #[serde(default)]
    pub prompt_patch: bool,
    #[serde(default)]
    pub prompt_patch_text: String,
}

impl Default for TokenDto {
    fn default() -> Self {
        Self {
            saver: true,
            rea_patch: false,
            prompt_patch: false,
            prompt_patch_text: String::new(),
        }
    }
}

fn default_true_bool() -> bool {
    true
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDto {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub account_mode: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDto {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub route: String,
    #[serde(default)]
    pub warp_id: Option<String>,
    #[serde(default)]
    pub weight: i32,
    #[serde(default)]
    pub concurrency: i32,
    #[serde(default)]
    pub runtime: AccountRuntime,
    #[serde(default)]
    pub credits: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRuntime {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub requests: u64,
    #[serde(default)]
    pub failures: u64,
    #[serde(default)]
    pub cooldown_until: i64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsDto {
    #[serde(default)]
    pub opencode: Vec<ModelDto>,
    #[serde(default)]
    pub tokenharbor: Vec<ModelDto>,
    #[serde(default)]
    pub nvidia: Vec<ModelDto>,
    #[serde(default)]
    pub sandbase: Vec<ModelDto>,
    #[serde(default)]
    pub tokenrouter: Vec<ModelDto>,
    #[serde(default)]
    pub custom: Vec<ModelDto>,
    #[serde(default)]
    pub ccode: Vec<ModelDto>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ModelDto {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub owned_by: String,
    #[serde(default)]
    pub context_window: u64,
    #[serde(default)]
    pub max_output_tokens: u64,
    #[serde(default)]
    pub free: bool,
    #[serde(default)]
    pub pricing: Option<PricingDto>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PricingDto {
    #[serde(default)]
    pub input_usd_per_1m: Option<f64>,
    #[serde(default)]
    pub output_usd_per_1m: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsDto {
    #[serde(default)]
    pub requests: u64,
    #[serde(default)]
    pub failures: u64,
    #[serde(default)]
    pub inflight: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct LogDto {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub at: i64,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub account_label: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub egress: String,
    #[serde(default)]
    pub status: i32,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub latency_ms: i64,
    #[serde(default)]
    pub first_byte_ms: Option<i64>,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
}

/// one console line from the daemon event feed.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ConsoleDto {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub at: i64,
    #[serde(default)]
    pub level: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub notify: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeDto {
    #[serde(default)]
    pub configured: bool,
    #[serde(default)]
    pub up: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub uptime_ms: u64,
    #[serde(default)]
    pub bind: String,
    #[serde(default)]
    pub config_path: String,
    #[serde(default)]
    pub bridge: BridgeDto,
    #[serde(default)]
    pub rss: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct WarpResponse {
    #[serde(default)]
    pub instances: Vec<WarpInstance>,
    #[serde(default)]
    pub status: Vec<WarpStatus>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarpInstance {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct WarpStatus {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub health: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub probe: Option<WarpProbe>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarpProbe {
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub colo: String,
    #[serde(default)]
    pub loc: String,
    #[serde(default)]
    pub warp: String,
    #[serde(default)]
    pub checked_at_ms: u64,
}

#[derive(Default)]
pub struct FilterState {
    pub account_query: String,
    pub model_query: String,
    pub model_provider: String,
    pub model_free_only: bool,
    pub request_status: i32,
    /// highest console line id seen; newer warn/error lines count as unread.
    pub console_seen: u64,
}

pub fn build(
    state: &StateResponse,
    system: &SystemInfo,
    warp: &WarpResponse,
    filters: &FilterState,
    settings: Option<SettingsSnapshot>,
) -> ViewState {
    let query = filters.account_query.trim().to_lowercase();
    let provider_ids: Vec<String> = state.providers.iter().map(|p| p.id.clone()).collect();
    let accounts: Vec<AccountItem> = state
        .accounts
        .iter()
        .filter(|account| {
            query.is_empty()
                || account.label.to_lowercase().contains(&query)
                || account.id.to_lowercase().contains(&query)
                || account.provider.to_lowercase().contains(&query)
        })
        .map(|account| AccountItem {
            id: account.id.clone().into(),
            label: if account.label.is_empty() {
                account.id.clone()
            } else {
                account.label.clone()
            }
            .into(),
            provider: account.provider.clone().into(),
            provider_name: account_provider_name(state, account).into(),
            enabled: account.enabled,
            route: if account.route.is_empty() {
                "auto".to_string()
            } else {
                account.route.clone()
            }
            .into(),
            warp: account.warp_id.clone().unwrap_or_default().into(),
            // route-label shows "warp 1" instead of "warp-1".
            route_label: if account.route == "warp" {
                let warp_id = account.warp_id.clone().unwrap_or_default();
                warp.instances
                    .iter()
                    .find(|inst| inst.id == warp_id)
                    .map(|inst| {
                        if inst.label.is_empty() {
                            inst.id.clone()
                        } else {
                            inst.label.clone()
                        }
                    })
                    .unwrap_or_else(|| warp_id)
            } else if account.route == "direct" {
                "DIRECT".to_string()
            } else if account.route.is_empty() || account.route == "auto" {
                "AUTO".to_string()
            } else {
                account.route.clone()
            }
            .into(),
            weight: account.weight,
            concurrency: account.concurrency,
            requests: account.runtime.requests as i32,
            failures: account.runtime.failures as i32,
            state: if account.runtime.state.is_empty() {
                if account.enabled {
                    "unknown"
                } else {
                    "off"
                }
            } else {
                account.runtime.state.as_str()
            }
            .into(),
            credential: true,
            base_url: String::new().into(),
            cooldown: cooldown_label(account.runtime.cooldown_until).into(),
            credits: account.credits.clone().into(),
        })
        .collect();

    let mut models = model_items(state);
    let catalog = catalog_entries(state);
    // the playground can exercise any real model, not only free ones.
    let mut model_names: Vec<String> = catalog.iter().map(|entry| entry.id.clone()).collect();
    // combos are usable model names too; the gateway expands them by bare name.
    for combo in &state.combos {
        if !model_names.iter().any(|name| name == &combo.name) {
            model_names.push(combo.name.clone());
        }
    }
    let combos: Vec<ComboItem> = state
        .combos
        .iter()
        .map(|combo| combo_item(combo, &catalog))
        .collect();
    let mq = filters.model_query.trim().to_lowercase();
    let selected_provider = if provider_ids.iter().any(|id| id == &filters.model_provider) {
        filters.model_provider.clone()
    } else {
        String::new()
    };
    models.retain(|model| {
        let provider_ok =
            selected_provider.is_empty() || model.provider_key.as_str() == selected_provider;
        // use the provider's own free flag; a blank note must not count as free.
        let cost_free = model.free;
        let free_ok = !filters.model_free_only || cost_free;
        provider_ok
            && free_ok
            && (mq.is_empty()
                || model.name.as_str().to_lowercase().contains(&mq)
                || model.id.as_str().to_lowercase().contains(&mq))
    });

    let mut logs = state.logs.clone();
    logs.sort_by_key(|log| std::cmp::Reverse(log.at));
    let requests: Vec<RequestItem> = logs
        .iter()
        .filter(|log| match filters.request_status {
            1 => log.ok,
            2 => !log.ok,
            _ => true,
        })
        .take(500)
        .map(|log| RequestItem {
            id: log.id.clone().into(),
            time: clock(log.at).into(),
            status: log.status,
            provider: request_provider_label(state, log).into(),
            account: log
                .account_label
                .clone()
                .or_else(|| log.account_id.clone())
                .unwrap_or_else(|| "—".to_string())
                .into(),
            egress: log.egress.clone().into(),
            model: log.model.clone().into(),
            latency: log.latency_ms.max(0) as i32,
            first_byte: log.first_byte_ms.unwrap_or(0).max(0) as i32,
            tokens: token_pair(log.prompt_tokens, log.completion_tokens).into(),
            stream: log.stream,
            ok: log.ok,
        })
        .collect();

    // console feed is newest-first so the latest line is visible without scrolling.
    // embedded newlines would break a row's height, so they collapse to spaces.
    let single_row = |text: &str| -> String {
        text.chars()
            .map(|ch| {
                if ch == '\n' || ch == '\r' || ch == '\t' {
                    ' '
                } else {
                    ch
                }
            })
            .collect()
    };
    let mut console: Vec<ConsoleItem> = state
        .console
        .iter()
        .map(|line| ConsoleItem {
            id: line.id as i32,
            time: clock(line.at).into(),
            level: line.level.clone().into(),
            kind: line.kind.clone().into(),
            message: single_row(&line.message).into(),
        })
        .collect();
    // notifications are the lines the daemon flagged, newest first.
    let notifications: Vec<ConsoleItem> = state
        .console
        .iter()
        .filter(|line| line.notify)
        .take(40)
        .map(|line| ConsoleItem {
            id: line.id as i32,
            time: clock(line.at).into(),
            level: line.level.clone().into(),
            kind: line.kind.clone().into(),
            message: single_row(&line.message).into(),
        })
        .collect();
    let console_unread = notifications
        .iter()
        .filter(|line| (line.id.max(0) as u64) > filters.console_seen)
        .count() as i32;
    console.truncate(400);

    let stats = &state.stats;
    let success = if stats.requests == 0 {
        "—".to_string()
    } else {
        let rate =
            100.0 * (stats.requests.saturating_sub(stats.failures)) as f64 / stats.requests as f64;
        format!("{rate:.1}%")
    };
    let p95 = percentile95(&logs);

    ViewState {
        accounts,
        requests,
        console,
        notifications,
        console_unread,
        warps: warp_items(warp),
        models,
        model_names,
        catalog,
        combos,
        connected: true,
        version: if system.version.is_empty() {
            state.version.clone()
        } else {
            system.version.clone()
        },
        requests_value: count(stats.requests),
        success_value: success,
        inflight_value: stats.inflight.to_string(),
        p95_value: p95,
        uptime: duration(system.uptime_ms.max(state.uptime_ms)),
        rss: format!("{} MB", system.rss / 1_048_576),
        bridge: if system.bridge.up {
            "online".to_string()
        } else if system.bridge.configured {
            "configured".to_string()
        } else {
            "unavailable".to_string()
        },
        bridge_up: system.bridge.up,
        bind: system.bind.clone(),
        config_path: system.config_path.clone(),
        model_filter: selected_provider,
        model_free_only: filters.model_free_only,
        request_filter: filters.request_status,

        provider_strategies: state
            .providers
            .iter()
            .map(|p| i32::from(p.account_mode == "round-robin"))
            .collect(),
        settings,
        provider_names: state
            .providers
            .iter()
            .map(|provider| {
                if provider.name.trim().is_empty() {
                    provider_label(&provider.id)
                } else {
                    provider.name.clone()
                }
            })
            .collect(),
        provider_ids: state
            .providers
            .iter()
            .map(|provider| provider.id.clone())
            .collect(),
        token_saver: state
            .token
            .as_ref()
            .map(|token| token.saver)
            .unwrap_or(true),
        token_rea_patch: state
            .token
            .as_ref()
            .map(|token| token.rea_patch)
            .unwrap_or(false),
        token_prompt_patch: state
            .token
            .as_ref()
            .map(|token| token.prompt_patch)
            .unwrap_or(false),
        token_prompt_patch_text: state
            .token
            .as_ref()
            .map(|token| token.prompt_patch_text.clone())
            .unwrap_or_default(),
        custom_providers: state
            .custom_providers
            .iter()
            .map(|custom| CustomEndpointItem {
                id: custom.id.clone().into(),
                name: if custom.name.is_empty() {
                    custom.id.clone()
                } else {
                    custom.name.clone()
                }
                .into(),
                base_url: custom.base_url.clone().into(),
                models: custom.models.len() as i32,
            })
            .collect(),
    }
}

/// provider label for a request log; custom providers use their configured name.
fn request_provider_label(state: &StateResponse, log: &LogDto) -> String {
    if log.provider == "custom" {
        if let Some(slug) = log.model.split('/').next() {
            if let Some(custom) = state
                .custom_providers
                .iter()
                .find(|custom| custom.id == slug)
            {
                if !custom.name.trim().is_empty() {
                    return custom.name.clone();
                }
            }
        }
    }
    provider_label(&log.provider)
}

/// provider id -> display label.
pub fn provider_label(id: &str) -> String {
    match id {
        "opencode" => "OpenCode",
        "tokenharbor" => "Token Harbor",
        "nvidia" => "NVIDIA NIM",
        "sandbase" => "SandBase",
        "tokenrouter" => "TokenRouter",
        "ccode" => "CCode",
        other => other,
    }
    .to_string()
}

/// 0 = fallback, 1 = round-robin for a provider.
#[allow(dead_code)]
fn strategy_of(providers: &[ProviderDto], id: &str) -> i32 {
    i32::from(
        providers
            .iter()
            .find(|provider| provider.id == id)
            .is_some_and(|provider| provider.account_mode == "round-robin"),
    )
}

fn cooldown_label(until: i64) -> String {
    let remaining = until - chrono::Utc::now().timestamp_millis();
    if remaining <= 0 {
        return String::new();
    }
    let seconds = (remaining + 999) / 1000;
    if seconds < 60 {
        format!("{seconds}s left")
    } else if seconds < 3_600 {
        format!("{}m left", (seconds + 59) / 60)
    } else if seconds < 86_400 {
        format!("{}h left", (seconds + 3_599) / 3_600)
    } else {
        let days = seconds / 86_400;
        let hours = (seconds % 86_400) / 3_600;
        format!("{days}d {hours}h left")
    }
}

fn model_items(state: &StateResponse) -> Vec<ModelItem> {
    let mut out: Vec<ModelItem> = Vec::new();
    let all = state
        .models
        .opencode
        .iter()
        .chain(state.models.tokenharbor.iter())
        .chain(state.models.nvidia.iter())
        .chain(state.models.sandbase.iter())
        .chain(state.models.tokenrouter.iter())
        .chain(state.models.custom.iter())
        .chain(state.models.ccode.iter());
    for model in all {
        if out
            .iter()
            .any(|seen| seen.id.as_str() == model.id && seen.provider.as_str() == model.provider)
        {
            continue;
        }
        out.push(ModelItem {
            id: model.id.clone().into(),
            name: display_name(model).into(),
            provider: model.provider.clone().into(),
            provider_key: model_provider_key(model).into(),
            provider_name: model_provider_name(state, model).into(),
            context: tokens(model.context_window).into(),
            output: tokens(model.max_output_tokens).into(),
            note: cost_label(model).into(),
            free: model.free,
        });
    }
    out.sort_by(|a, b| {
        a.provider
            .as_str()
            .cmp(b.provider.as_str())
            .then_with(|| a.name.as_str().cmp(b.name.as_str()))
    });
    out
}

/// provider key used by the models filter; custom models carry their endpoint slug.
fn model_provider_key(model: &ModelDto) -> String {
    if model.provider == "custom" {
        let slug = if !model.owned_by.is_empty() {
            model.owned_by.clone()
        } else {
            model.id.split('/').next().unwrap_or("").to_string()
        };
        format!("custom:{slug}")
    } else {
        model.provider.clone()
    }
}

fn account_provider_name(state: &StateResponse, account: &AccountDto) -> String {
    if account.provider == "custom" {
        if let Some(slug) = account.id.strip_prefix("custom:") {
            if let Some(custom) = state
                .custom_providers
                .iter()
                .find(|custom| custom.id == slug)
            {
                if !custom.name.trim().is_empty() {
                    return custom.name.clone();
                }
            }
        }
    }
    provider_label(&account.provider)
}

/// provider column label; a custom endpoint shows its own name instead of the
/// generic provider label so many endpoints stay distinguishable in the list.
fn model_provider_name(state: &StateResponse, model: &ModelDto) -> String {
    if model.provider == "custom" {
        if let Some(custom) = state
            .custom_providers
            .iter()
            .find(|custom| custom.id == model.owned_by)
        {
            if !custom.name.trim().is_empty() {
                return custom.name.clone();
            }
            return custom.id.clone();
        }
    }
    provider_label(&model.provider)
}

/// every real model across providers as `provider/id`, with context/output.
fn catalog_entries(state: &StateResponse) -> Vec<CatalogEntry> {
    let mut out: Vec<CatalogEntry> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let all = state
        .models
        .opencode
        .iter()
        .chain(state.models.tokenharbor.iter())
        .chain(state.models.nvidia.iter())
        .chain(state.models.sandbase.iter())
        .chain(state.models.tokenrouter.iter())
        .chain(state.models.custom.iter())
        .chain(state.models.ccode.iter());
    for model in all {
        // custom endpoint models already carry their `<slug>/<model>` id and
        // route through that slug, so they must not be prefixed with "custom/".
        let id = if model.provider == "custom" {
            model.id.clone()
        } else {
            format!("{}/{}", model.provider, model.id)
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        out.push(CatalogEntry {
            id,
            label: display_name(model),
            provider: model_provider_name(state, model),
            context: model.context_window,
            output: model.max_output_tokens,
        });
    }
    out.sort_by(|a, b| {
        a.provider
            .cmp(&b.provider)
            .then_with(|| a.label.cmp(&b.label))
    });
    out
}

/// combo window is the smallest member context; output is the largest member output.
fn combo_item(combo: &ComboDto, catalog: &[CatalogEntry]) -> ComboItem {
    let strategy = if combo.strategy.is_empty() {
        "fallback".to_string()
    } else {
        combo.strategy.clone()
    };
    let mut detail_lines = Vec::with_capacity(combo.models.len());
    let mut min_context: Option<u64> = None;
    let mut max_output: u64 = 0;
    for member in &combo.models {
        let entry = catalog
            .iter()
            .find(|entry| &entry.id == member)
            .or_else(|| {
                catalog
                    .iter()
                    .find(|entry| entry.id.ends_with(&format!("/{member}")))
            });
        match entry {
            Some(entry) => {
                detail_lines.push(format!(
                    "{}  ·  {}  ·  ctx {}  ·  out {}",
                    entry.id,
                    entry.provider,
                    tokens(entry.context),
                    tokens(entry.output),
                ));
                if entry.context > 0 {
                    min_context = Some(min_context.map_or(entry.context, |m| m.min(entry.context)));
                }
                if entry.output > 0 {
                    max_output = max_output.max(entry.output);
                }
            }
            None => detail_lines.push(format!("{member}  ·  unknown")),
        }
    }
    ComboItem {
        name: combo.name.clone().into(),
        strategy: strategy.into(),
        models: combo.models.join(", ").into(),
        count: combo.models.len() as i32,
        detail: detail_lines.join("\n").into(),
        context: min_context
            .map(tokens)
            .unwrap_or_else(|| "—".to_string())
            .into(),
        output: if max_output > 0 {
            tokens(max_output)
        } else {
            "—".to_string()
        }
        .into(),
    }
}

fn warp_items(warp: &WarpResponse) -> Vec<WarpItem> {
    warp.instances
        .iter()
        .map(|instance| {
            let status = warp.status.iter().find(|status| status.id == instance.id);
            let running = status.map(|status| status.running).unwrap_or(false);
            let health = status
                .map(|status| status.health.as_str())
                .filter(|value| !value.is_empty())
                .unwrap_or(if running { "running" } else { "offline" });
            let probe = status.and_then(|status| status.probe.as_ref());
            let probe_label = match probe {
                Some(probe) if !probe.warp.is_empty() => format!(
                    "{} · {}",
                    if probe.loc.is_empty() {
                        "—"
                    } else {
                        &probe.loc
                    },
                    probe.warp
                ),
                Some(probe) if probe.checked_at_ms > 0 => {
                    format!("checked {}", clock(probe.checked_at_ms as i64))
                }
                Some(_) => "checked".to_string(),
                None if running => "awaiting probe".to_string(),
                None => "no probe".to_string(),
            };
            WarpItem {
                id: instance.id.clone().into(),
                label: if instance.label.is_empty() {
                    instance.id.clone()
                } else {
                    instance.label.clone()
                }
                .into(),
                endpoint: if instance.host.is_empty() {
                    format!("127.0.0.1:{}", instance.port)
                } else {
                    format!("{}:{}", instance.host, instance.port)
                }
                .into(),
                state: if running { "running" } else { "stopped" }.into(),
                health: status
                    .and_then(|status| status.error.as_deref())
                    .filter(|value| !value.is_empty())
                    .unwrap_or(health)
                    .to_string()
                    .into(),
                ip: probe
                    .map(|probe| probe.ip.clone())
                    .unwrap_or_default()
                    .into(),
                colo: probe
                    .map(|probe| probe.colo.clone())
                    .unwrap_or_default()
                    .into(),
                latency: 0,
                probe: probe_label.into(),
                enabled: instance.enabled,
            }
        })
        .collect()
}

pub fn settings_snapshot(config: &Value, system: &SystemInfo) -> SettingsSnapshot {
    let gateway = config.get("gateway").cloned().unwrap_or(Value::Null);
    let warp = config.get("warp").cloned().unwrap_or(Value::Null);
    let gateway_key_set = gateway
        .get("apiKeys")
        .and_then(Value::as_array)
        .is_some_and(|keys| {
            keys.iter()
                .any(|key| key.as_str().is_some_and(|value| !value.is_empty()))
        });
    let bind = if system.bind.is_empty() {
        "127.0.0.1:4319".to_string()
    } else {
        system.bind.clone()
    };
    let port = bind.rsplit(':').next().unwrap_or("4319").to_string();
    SettingsSnapshot {
        port: port.into(),
        default_route: string_at(&gateway, "defaultRoute", "direct").into(),
        default_warp: string_at(&gateway, "defaultWarpId", "warp-1").into(),
        fallback_direct: warp
            .get("fallbackDirect")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        max_attempts: gateway
            .get("maxAttempts")
            .and_then(Value::as_i64)
            .unwrap_or(3)
            .to_string()
            .into(),
        max_body_mb: (gateway
            .get("maxBodyBytes")
            .and_then(Value::as_i64)
            .unwrap_or(32 * 1024 * 1024)
            / 1_048_576)
            .max(1)
            .to_string()
            .into(),
        config_path: system.config_path.clone().into(),
        config_version: config
            .get("version")
            .and_then(Value::as_u64)
            .unwrap_or(2)
            .to_string()
            .into(),
        // the gateway key is never sent back to the ui; only whether one is set.
        gateway_key: "".into(),
        gateway_key_set,
    }
}

fn string_at(value: &Value, key: &str, fallback: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_string()
}

fn count(value: u64) -> String {
    let raw = value.to_string();
    let mut out = String::new();
    for (index, ch) in raw.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

pub(crate) fn tokens(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{}M", value / 1_000_000)
    } else if value >= 1_000 {
        format!("{}k", value / 1_000)
    } else if value == 0 {
        "—".to_string()
    } else {
        value.to_string()
    }
}

/// prefer the provider's name; a bare id falls back to its last path segment.
fn display_name(model: &ModelDto) -> String {
    if !model.name.is_empty() && model.name != model.id {
        return model.name.clone();
    }
    let tail = model.id.rsplit('/').next().unwrap_or(&model.id);
    tail.to_string()
}

/// free/unpriced models are labelled; priced ones show input/output per million.
fn cost_label(model: &ModelDto) -> String {
    if model.free {
        return "free".to_string();
    }
    let Some(pricing) = &model.pricing else {
        return "paid".to_string();
    };
    match (pricing.input_usd_per_1m, pricing.output_usd_per_1m) {
        (Some(input), Some(output)) => format!("${}/{}", trim_price(input), trim_price(output)),
        (Some(input), None) => format!("${} in", trim_price(input)),
        (None, Some(output)) => format!("${} out", trim_price(output)),
        (None, None) => "paid".to_string(),
    }
}

fn trim_price(value: f64) -> String {
    let text = format!("{value:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn token_pair(prompt: Option<u64>, completion: Option<u64>) -> String {
    match (prompt, completion) {
        (Some(prompt), Some(completion)) => format!("{} / {}", count(prompt), count(completion)),
        _ => "—".to_string(),
    }
}

fn clock(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|time| time.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn percentile95(logs: &[LogDto]) -> String {
    let mut latencies: Vec<i64> = logs
        .iter()
        .map(|log| log.latency_ms)
        .filter(|ms| *ms > 0)
        .collect();
    if latencies.is_empty() {
        return "—".to_string();
    }
    latencies.sort_unstable();
    let index = ((latencies.len() as f64 * 0.95).ceil() as usize).saturating_sub(1);
    format!("{}ms", latencies[index.min(latencies.len() - 1)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, context: u64, output: u64) -> CatalogEntry {
        CatalogEntry {
            id: id.to_string(),
            label: id.to_string(),
            provider: "ccode".to_string(),
            context,
            output,
        }
    }

    fn combo(models: &[&str]) -> ComboDto {
        ComboDto {
            name: "c".to_string(),
            models: models.iter().map(|m| m.to_string()).collect(),
            strategy: "fallback".to_string(),
        }
    }

    #[test]
    fn combo_context_is_min_and_output_is_max() {
        let catalog = vec![
            entry("ccode/a", 1_000_000, 384_000),
            entry("ccode/b", 1_000_000, 131_000),
            entry("x/c", 128_000, 900_000),
        ];
        // two 1m members -> combo window stays 1m, output is the larger cap.
        let two = combo_item(&combo(&["ccode/a", "ccode/b"]), &catalog);
        assert_eq!(two.context.as_str(), "1M");
        assert_eq!(two.output.as_str(), "384k");
        // a smaller member lowers the window; the largest output wins.
        let mixed = combo_item(&combo(&["ccode/a", "x/c"]), &catalog);
        assert_eq!(mixed.context.as_str(), "128k");
        assert_eq!(mixed.output.as_str(), "900k");
    }

    #[test]
    fn custom_provider_filters_match_their_own_slug() {
        let mut state = StateResponse::default();
        state.providers.push(ProviderDto {
            id: "custom:acme".to_string(),
            name: "Acme AI".to_string(),
            account_mode: String::new(),
        });
        state.custom_providers.push(CustomProviderDto {
            id: "acme".to_string(),
            name: "Acme AI".to_string(),
            base_url: "https://api.acme.dev/v1".to_string(),
            models: Vec::new(),
        });
        state.models.custom.push(ModelDto {
            id: "acme/gpt-4o".to_string(),
            name: "GPT-4o".to_string(),
            provider: "custom".to_string(),
            owned_by: "acme".to_string(),
            ..ModelDto::default()
        });
        let mut filters = FilterState::default();
        filters.model_provider = "custom:acme".to_string();
        let view = build(
            &state,
            &SystemInfo::default(),
            &WarpResponse::default(),
            &filters,
            None,
        );
        assert_eq!(view.provider_ids, vec!["custom:acme".to_string()]);
        assert_eq!(view.provider_names, vec!["Acme AI".to_string()]);
        assert_eq!(view.models.len(), 1);
        assert_eq!(view.models[0].provider_key.as_str(), "custom:acme");
        assert_eq!(view.models[0].provider_name.as_str(), "Acme AI");
    }
}
