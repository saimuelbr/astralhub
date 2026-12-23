use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::{interval, Instant, MissedTickBehavior};

use crate::api::Api;
use crate::model::ViewState;
use crate::model::{self, FilterState, SettingsSnapshot, StateResponse, SystemInfo, WarpResponse};

pub enum Command {
    Launch {
        args: Vec<String>,
    },
    Refresh,
    RefreshModels,
    ToggleAccount(String),
    TestAccount(String),
    CreateAccount {
        provider: String,
        label: String,
        credential: String,
        route: String,
    },
    SaveCombo {
        name: String,
        round_robin: bool,
        models: String,
        original: String,
    },
    DeleteCombo(String),
    SetTokenSaver(bool),
    SetTokenRea(bool),
    SetTokenPromptPatch(bool),
    SetTokenPromptPatchText(String),
    SetAccountRoute {
        id: String,
        route: String,
    },
    SetAccountStrategy {
        provider: String,
        round_robin: bool,
    },
    RenameAccount {
        id: String,
        label: String,
    },
    DeleteAccount(String),
    AddWarp,
    RemoveWarp {
        id: String,
    },
    Warp {
        id: String,
        action: String,
    },
    RotateAllWarps,
    CheckWarps,
    ClearConsole,
    MarkConsoleRead,
    SaveSettings {
        port: String,
        route: String,
        warp: String,
        fallback: bool,
        attempts: String,
        body_mb: String,
        gateway_key: String,
    },
    AddCustomProvider {
        id: String,
        name: String,
        base_url: String,
        api_key: String,
    },
    RemoveCustomProvider(String),
    ClearGatewayKey,
    FilterAccounts(String),
    FilterModelProvider(String),
    FilterModelFree(bool),
    FilterModelQuery(String),
    FilterRequests(i32),
    ClearRequests,
    Playground {
        model: String,
        system: String,
        message: String,
        stream: bool,
        temperature: f32,
    },
    CancelPlayground,
    Login(String),
    CancelLogin(String),
    ExportConfig,
    // create a pix donation and start polling it.
    CreateDonation {
        amount: String,
        name: String,
        message: String,
    },
    // re-read the current donation's status now (also the poll tick).
    RefreshDonation,
    // lazy-load the public donation config (limits/presets/pix key).
    RefreshDonateConfig,
    // user dismissed the update popup (persist the version) or opened its url.
    DismissUpdate {
        version: String,
        open: bool,
        url: String,
    },
    // guarded poll tick; ignored when the generation is stale.
    PollDonation(u64),
    // delayed success card after a confirmation (3s), guarded by token.
    DonationSucceeded(u64),
    // explicit recovery for a corrupt persisted intent.
    RepairDonateStore,
    // close the pay window locally; the charge stays pending.
    ClearDonation,
}

pub enum AppEvent {
    State(Box<ViewState>),
    Offline(String),
    Notice(String),
    /// surfaced to the os as a desktop notification.
    Notify {
        level: String,
        message: String,
    },
    PlaygroundDelta(String),
    PlaygroundDone {
        meta: String,
        error: String,
    },
    Login(LoginView),
    Donate(crate::model::DonateView),
    /// a newer stable release is available; carries the info to show the popup.
    Update(Box<crate::update::UpdateInfo>),
}

#[derive(Clone, Debug, Default)]
pub struct LoginView {
    pub provider: String,
    pub status: String,
    pub message: String,
    pub url: String,
    pub code: String,
    pub done: bool,
    pub ok: bool,
}

struct Snapshot {
    state: StateResponse,
    system: SystemInfo,
    warp: WarpResponse,
}

pub struct Worker {
    api: Api,
    cmd: UnboundedSender<Command>,
    tx: UnboundedSender<AppEvent>,
    filters: FilterState,
    snapshot: Option<Snapshot>,
    settings: Option<SettingsSnapshot>,
    settings_dirty: bool,
    first: bool,
    warming: bool,
    playing: Option<Arc<AtomicBool>>,
    /// highest console id already raised as an os notification.
    notified: Option<u64>,
    // donate flow state (intent lifecycle, polling guards, config/stats, success).
    donate: crate::donate_flow::DonateFlow<GatewayApi>,
    donate_poll_spawned: bool,
    /// signals the running poll loop to exit after a terminal/clear.
    donate_poll_stop: Arc<AtomicBool>,
    /// the 3-second delayed success card, guarded by a token.
    donate_success: bool,
    success_token: u64,
    /// a create request is in flight; the ui shows a spinner and ignores clicks.
    donate_busy: bool,
    /// this build ships a donations api url.
    donate_enabled: bool,
}

pub struct GatewayApi {
    api: Api,
}

impl crate::donate_flow::DonateApi for GatewayApi {
    async fn create(&self, body: Value) -> Result<Value, String> {
        self.api
            .donate_create(body)
            .await
            .map_err(|error| format!("{error:#}"))
    }
    async fn get(&self, id: &str) -> Result<Value, String> {
        self.api
            .donate_get(id)
            .await
            .map_err(|error| format!("{error:#}"))
    }
    async fn fetch_config(&self) -> Option<Value> {
        self.api.get_value("/api/donate/config").await.ok()
    }
    async fn fetch_stats(&self) -> Option<Value> {
        self.api.get_value("/api/donations/stats").await.ok()
    }
}

pub async fn run(
    api: Api,
    cmd_tx: UnboundedSender<Command>,
    mut rx: UnboundedReceiver<Command>,
    tx: UnboundedSender<AppEvent>,
    donations_enabled: bool,
) {
    let mut worker = Worker {
        api: api.clone(),
        tx: tx.clone(),
        filters: FilterState::default(),
        cmd: cmd_tx.clone(),
        snapshot: None,
        settings: None,
        settings_dirty: false,
        first: true,
        warming: false,
        playing: None,
        notified: None,
        donate: crate::donate_flow::DonateFlow::new(
            GatewayApi { api: api.clone() },
            crate::donate::IntentStore::new(
                crate::tray::project_root()
                    .join("data")
                    .join("donate-intent.json"),
            ),
        ),
        donate_poll_spawned: false,
        donate_poll_stop: Arc::new(AtomicBool::new(false)),
        donate_success: false,
        success_token: 0,
        donate_busy: false,
        donate_enabled: donations_enabled,
    };
    worker.refresh().await;
    worker.bootstrap_donate().await;
    // background update check: never blocks startup, services, or ui.
    {
        let check_tx = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            if let Some(info) = crate::update::check().await {
                let _ = check_tx.send(AppEvent::Update(Box::new(info)));
            }
        });
    }
    let sse_api = api.clone();
    tokio::spawn(async move { sse_loop(sse_api, cmd_tx).await });

    let mut ticker = interval(Duration::from_secs(15));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            command = rx.recv() => {
                let Some(command) = command else { break };
                worker.handle(command).await;
            }
            _ = ticker.tick() => {
                if worker.snapshot.is_some() {
                    worker.refresh().await;
                }
            }
        }
    }
}

impl Worker {
    async fn handle(&mut self, command: Command) {
        match command {
            Command::Launch { args } => {
                let root = crate::tray::project_root();
                let outcome = tokio::task::spawn_blocking(move || {
                    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
                    crate::tray::launcher(&root, &borrowed)
                })
                .await;
                let message = match outcome {
                    Ok(message) => message,
                    Err(error) => format!("launcher failed: {error}"),
                };
                self.notice(message);
                self.refresh().await;
            }
            Command::Refresh => {
                self.refresh().await;
            }
            Command::RefreshModels => self.refresh_catalog().await,
            Command::ToggleAccount(id) => self.toggle_account(&id).await,
            Command::TestAccount(id) => {
                let path = format!("/api/accounts/{id}/test");
                match self.api.post(&path).await {
                    Ok(value) => self.notice(format!("Account tested: {value}")),
                    Err(error) => self.notice(format!("Test failed: {error:#}")),
                }
            }
            Command::CreateAccount {
                provider,
                label,
                credential,
                route,
            } => {
                self.create_account(provider, label, credential, route)
                    .await
            }
            Command::SaveCombo {
                name,
                round_robin,
                models,
                original,
            } => self.save_combo(name, round_robin, models, original).await,
            Command::DeleteCombo(name) => self.delete_combo(&name).await,
            Command::SetTokenSaver(value) => self.set_token(json!({"saver": value})).await,
            Command::SetTokenRea(value) => self.set_token(json!({"reaPatch": value})).await,
            Command::SetTokenPromptPatch(value) => {
                self.set_token(json!({"promptPatch": value})).await
            }
            Command::SetTokenPromptPatchText(text) => {
                self.set_token(json!({"promptPatchText": text})).await
            }
            Command::SetAccountRoute { id, route } => self.set_account_route(&id, &route).await,
            Command::SetAccountStrategy {
                provider,
                round_robin,
            } => self.set_account_strategy(&provider, round_robin).await,
            Command::RenameAccount { id, label } => self.rename_account(&id, label).await,
            Command::DeleteAccount(id) => self.delete_account(&id).await,
            Command::AddWarp => self.add_warp().await,
            Command::RemoveWarp { id } => self.remove_warp(&id).await,
            Command::Warp { id, action } => self.warp_action(&id, &action).await,
            Command::RotateAllWarps => self.rotate_all_warps().await,
            Command::CheckWarps => self.check_warps().await,
            Command::ClearConsole => match self.api.delete("/api/console").await {
                Ok(()) => {
                    self.notice("Console cleared".to_string());
                    self.refresh().await;
                }
                Err(error) => self.notice(format!("Clear console failed: {error:#}")),
            },
            Command::MarkConsoleRead => {
                let max = self
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.state.console.iter().map(|line| line.id).max())
                    .unwrap_or(0);
                if max > self.filters.console_seen {
                    self.filters.console_seen = max;
                    self.publish();
                }
            }
            Command::SaveSettings {
                port,
                route,
                warp,
                fallback,
                attempts,
                body_mb,
                gateway_key,
            } => {
                self.save_settings(port, route, warp, fallback, attempts, body_mb, gateway_key)
                    .await
            }
            Command::AddCustomProvider {
                id,
                name,
                base_url,
                api_key,
            } => self.add_custom_provider(id, name, base_url, api_key).await,
            Command::RemoveCustomProvider(id) => self.remove_custom_provider(&id).await,
            Command::ClearGatewayKey => self.clear_gateway_key().await,
            Command::FilterAccounts(query) => {
                self.filters.account_query = query;
                self.publish();
            }
            Command::FilterModelProvider(provider) => {
                self.filters.model_provider = provider;
                self.publish();
            }
            Command::FilterModelFree(free_only) => {
                self.filters.model_free_only = free_only;
                self.publish();
            }
            Command::FilterModelQuery(query) => {
                self.filters.model_query = query;
                self.publish();
            }
            Command::FilterRequests(status) => {
                self.filters.request_status = status;
                self.publish();
            }
            Command::ClearRequests => match self.api.delete("/api/logs").await {
                Ok(()) => {
                    self.notice("History cleared".to_string());
                    self.refresh().await;
                }
                Err(error) => self.notice(format!("Clear failed: {error:#}")),
            },
            Command::Playground {
                model,
                system,
                message,
                stream,
                temperature,
            } => self.playground(model, system, message, stream, temperature),
            Command::CancelPlayground => {
                if let Some(flag) = &self.playing {
                    flag.store(true, Ordering::Relaxed);
                    self.notice("Cancelling stream…".to_string());
                }
            }
            Command::Login(provider) => self.login(&provider).await,
            Command::CancelLogin(provider) => {
                let path = format!("/api/login/{provider}/cancel");
                match self.api.post(&path).await {
                    Ok(_) => {
                        let _ = self.tx.send(AppEvent::Login(LoginView {
                            provider: provider.clone(),
                            status: "canceled".to_string(),
                            message: "login cancelled".to_string(),
                            done: true,
                            ok: false,
                            ..LoginView::default()
                        }));
                    }
                    Err(error) => self.notice(format!("Cancel login: {error:#}")),
                }
            }
            Command::ExportConfig => {
                self.notice(format!("Local config at {}", self.config_path()));
            }
            Command::CreateDonation {
                amount,
                name,
                message,
            } => self.create_donation(amount, name, message).await,
            Command::RefreshDonation => self.refresh_donation().await,
            Command::RefreshDonateConfig => self.ensure_donate_config().await,
            Command::PollDonation(generation) => {
                if self.donate.should_act(generation) {
                    self.refresh_donation().await;
                }
            }
            Command::DonationSucceeded(token) => self.show_success(token),
            Command::RepairDonateStore => self.repair_donation(),
            Command::ClearDonation => self.close_donation(),
            Command::DismissUpdate { version, open, url } => {
                if open && crate::update::is_trusted_release_url(&url) {
                    crate::update::open_and_dismiss(&url, &version);
                } else {
                    crate::update::dismiss(&version).await;
                }
            }
        }
    }

    async fn refresh(&mut self) {
        let (state, system, warp) =
            tokio::join!(self.api.state(), self.api.system(), self.api.warp());
        match state {
            Ok(state) => {
                let system = system.unwrap_or_default();
                let warp = warp.unwrap_or_default();
                if self.settings.is_none() {
                    let config = self.api.config().await.unwrap_or(Value::Null);
                    self.settings = Some(model::settings_snapshot(&config, &system));
                }
                self.snapshot = Some(Snapshot {
                    state,
                    system,
                    warp,
                });
                self.publish();
                let empty = self
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.state.models.opencode.is_empty());
                if empty && !self.warming {
                    self.warming = true;
                    let api = self.api.clone();
                    let command = self.cmd.clone();
                    tokio::spawn(async move {
                        let _ = api.refresh_models().await;
                        let _ = command.send(Command::Refresh);
                    });
                }
            }
            Err(error) => {
                self.notice(format!("gateway offline: {error:#}"));
                let _ = self.tx.send(AppEvent::Offline(error.to_string()));
            }
        }
    }

    async fn refresh_catalog(&mut self) {
        self.warming = true;
        match self.api.refresh_models().await {
            Ok(_) => self.refresh().await,
            Err(error) => {
                self.warming = false;
                self.notice(format!("Catalog refresh failed: {error:#}"));
            }
        }
    }

    fn publish(&mut self) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        // notify new console lines; first snapshot only sets the watermark.
        let mut fresh: Vec<(String, String)> = Vec::new();
        let max_id = snapshot
            .state
            .console
            .iter()
            .filter(|line| line.notify)
            .map(|line| line.id)
            .max()
            .unwrap_or(0);
        match self.notified {
            None => self.notified = Some(max_id),
            Some(seen) if max_id > seen => {
                let mut pending: Vec<&crate::model::ConsoleDto> = snapshot
                    .state
                    .console
                    .iter()
                    .filter(|line| line.notify && line.id > seen)
                    .collect();
                pending.sort_by_key(|line| line.id);
                for line in pending {
                    fresh.push((line.level.clone(), line.message.clone()));
                }
                self.notified = Some(max_id);
            }
            _ => {}
        }
        let settings = if self.first || self.settings_dirty {
            self.first = false;
            self.settings_dirty = false;
            self.settings.clone()
        } else {
            None
        };
        let view = model::build(
            &snapshot.state,
            &snapshot.system,
            &snapshot.warp,
            &self.filters,
            settings,
        );
        let _ = self.tx.send(AppEvent::State(Box::new(view)));
        for (level, message) in fresh {
            let _ = self.tx.send(AppEvent::Notify { level, message });
        }
    }

    async fn create_account(
        &mut self,
        provider: String,
        label: String,
        credential: String,
        route: String,
    ) {
        let provider = provider.trim().to_ascii_lowercase();
        let custom_slug = provider.strip_prefix("custom:").map(str::to_string);
        let known_custom = custom_slug.as_deref().is_some_and(|slug| {
            self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot
                    .state
                    .custom_providers
                    .iter()
                    .any(|custom| custom.id == slug)
            })
        });
        if custom_slug.is_some() && !known_custom {
            return self.notice("Unknown custom provider".to_string());
        }
        if custom_slug.is_none()
            && !matches!(
                provider.as_str(),
                "opencode" | "tokenharbor" | "nvidia" | "sandbase" | "tokenrouter" | "ccode"
            )
        {
            return self.notice("Unknown provider".to_string());
        }
        if custom_slug.is_none() && credential.trim().len() < 4 {
            return self.notice("Credential is empty or too short".to_string());
        }
        if credential.len() > 8192 {
            return self.notice("Credential is too long".to_string());
        }
        let known_warps: Vec<String> = self
            .snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .warp
                    .instances
                    .iter()
                    .map(|warp| warp.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let (route, warp_id) = match route.trim() {
            "direct" => ("direct", Value::Null),
            "warp" => ("warp", Value::Null),
            "auto" => ("auto", Value::Null),
            other if known_warps.iter().any(|id| id == other) => ("warp", json!(other)),
            _ => return self.notice("Route must be direct, a configured WARP or auto".to_string()),
        };
        let default_label = if let Some(slug) = custom_slug.as_deref() {
            self.snapshot
                .as_ref()
                .and_then(|snapshot| {
                    snapshot
                        .state
                        .providers
                        .iter()
                        .find(|entry| entry.id == provider)
                        .map(|entry| entry.name.clone())
                })
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| slug.to_string())
        } else {
            model::provider_label(&provider)
        };
        let label = if label.trim().is_empty() {
            default_label
        } else {
            label.trim().chars().take(80).collect()
        };
        let mut body = json!({
            "provider": provider,
            "label": label,
            "route": route,
            "warpId": warp_id,
            "enabled": true,
        });
        if !credential.trim().is_empty() || custom_slug.is_none() {
            body["credential"] = json!(credential.trim());
        }
        match self.api.post_json("/api/accounts", body).await {
            Ok(value) => {
                let id = value.get("id").and_then(Value::as_str).unwrap_or("account");
                self.notice(format!("Account created: {id}"));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Create account failed: {error:#}")),
        }
    }

    async fn save_combo(
        &mut self,
        name: String,
        round_robin: bool,
        models: String,
        original: String,
    ) {
        let members: Vec<String> = models
            .split(['\n', ','])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if members.is_empty() {
            return self.notice("Combo must list at least one model".to_string());
        }
        let body = json!({
            "name": name.trim(),
            "strategy": if round_robin { "round-robin" } else { "fallback" },
            "models": members,
        });
        let result = if original.is_empty() {
            self.api.post_json("/api/combos", body).await.map(|_| ())
        } else {
            self.api
                .patch_json(&format!("/api/combos/{}", original), body)
                .await
                .map(|_| ())
        };
        match result {
            Ok(()) => {
                self.notice(format!("Combo saved: {}", name.trim()));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Save combo failed: {error:#}")),
        }
    }

    async fn delete_combo(&mut self, name: &str) {
        match self.api.delete(&format!("/api/combos/{}", name)).await {
            Ok(()) => {
                self.notice(format!("Combo deleted: {name}"));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Delete combo failed: {error:#}")),
        }
    }

    async fn set_token(&mut self, body: Value) {
        match self.api.patch_json("/api/token", body).await {
            Ok(_) => self.refresh().await,
            Err(error) => self.notice(format!("Token settings failed: {error:#}")),
        }
    }

    async fn login(&mut self, provider: &str) {
        let path = format!("/api/login/{provider}/start");
        let result = self.api.post_json(&path, json!({})).await;
        match result {
            Ok(value) => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("starting")
                    .to_string();
                let url = value
                    .pointer("/session/verificationUri")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let code = value
                    .pointer("/session/userCode")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !url.is_empty() {
                    crate::open_url(&url);
                }
                let _ = self.tx.send(AppEvent::Login(LoginView {
                    provider: provider.to_string(),
                    status: "starting".to_string(),
                    message,
                    url,
                    code,
                    done: false,
                    ok: false,
                }));
                let api = self.api.clone();
                let cmd = self.cmd.clone();
                let tx = self.tx.clone();
                let provider = provider.to_string();
                tokio::spawn(async move { poll_login(api, cmd, tx, provider).await });
            }
            Err(error) => {
                let message = format!("{error:#}");
                self.notice(format!("login {provider}: {message}"));
                let _ = self.tx.send(AppEvent::Login(LoginView {
                    provider: provider.to_string(),
                    status: "error".to_string(),
                    message,
                    done: true,
                    ok: false,
                    ..LoginView::default()
                }));
            }
        }
    }

    async fn set_account_route(&mut self, id: &str, route: &str) {
        let known_warps: Vec<String> = self
            .snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .warp
                    .instances
                    .iter()
                    .map(|warp| warp.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let (route, warp_id) = match route {
            "direct" => ("direct", Value::Null),
            "warp" => ("warp", Value::Null),
            "auto" => ("auto", Value::Null),
            other if known_warps.iter().any(|id| id == other) => ("warp", json!(other)),
            _ => return self.notice("Route must be direct, a configured WARP or auto".to_string()),
        };
        match self
            .api
            .patch_account(id, json!({ "route": route, "warpId": warp_id }))
            .await
        {
            Ok(()) => {
                self.notice(format!("Route updated: {route}"));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Route update failed: {error:#}")),
        }
    }

    async fn set_account_strategy(&mut self, provider: &str, round_robin: bool) {
        if !provider.starts_with("custom:")
            && !matches!(
                provider,
                "opencode" | "tokenharbor" | "nvidia" | "sandbase" | "tokenrouter" | "ccode"
            )
        {
            return self.notice("Unknown provider".to_string());
        }
        let strategy = if round_robin {
            "round-robin"
        } else {
            "fallback"
        };
        match self
            .api
            .patch_provider(provider, json!({ "accountMode": strategy }))
            .await
        {
            Ok(()) => {
                self.notice(format!("{provider} strategy: {strategy}"));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Strategy update failed: {error:#}")),
        }
    }

    async fn rename_account(&mut self, id: &str, label: String) {
        let label = label.trim();
        if label.is_empty() {
            return self.notice("Account label cannot be empty".to_string());
        }
        if label.chars().count() > 80 {
            return self.notice("Account label is too long".to_string());
        }
        match self.api.patch_account(id, json!({ "label": label })).await {
            Ok(()) => {
                self.notice(format!("Account renamed: {label}"));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Rename failed: {error:#}")),
        }
    }

    async fn toggle_account(&mut self, id: &str) {
        let enabled = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| {
                snapshot
                    .state
                    .accounts
                    .iter()
                    .find(|account| account.id == id)
            })
            .map(|account| account.enabled);
        let Some(enabled) = enabled else {
            self.notice("Account not found".to_string());
            return;
        };
        match self
            .api
            .patch_account(id, json!({ "enabled": !enabled }))
            .await
        {
            Ok(()) => {
                self.notice(format!(
                    "Account {} {}",
                    if enabled { "disabled" } else { "enabled" },
                    id
                ));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Account: {error:#}")),
        }
    }

    async fn delete_account(&mut self, id: &str) {
        match self.api.delete(&format!("/api/accounts/{id}")).await {
            Ok(()) => {
                self.notice(format!("Account deleted: {id}"));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Delete account failed: {error:#}")),
        }
    }

    async fn add_warp(&mut self) {
        let mut config = match self.api.config().await {
            Ok(config) => config,
            Err(error) => return self.notice(format!("Config: {error:#}")),
        };
        let Some(instances) = config
            .get_mut("warp")
            .and_then(|warp| warp.get_mut("instances"))
            .and_then(Value::as_array_mut)
        else {
            return self.notice("Config has no warp.instances".to_string());
        };
        // pick the next `warp-N` slot and a free port; the user never sets either.
        let (id, label, port) = next_warp_slot(instances);
        instances.push(json!({
            "id": id,
            "label": label,
            "enabled": true,
            "host": "127.0.0.1",
            "port": port,
            "manage": true,
            "autoStart": true
        }));
        match self
            .api
            .patch_config(json!({ "warp": { "instances": instances } }))
            .await
        {
            Ok(()) => {
                self.notice(format!("{label} added, starting..."));
                self.refresh().await;
                // bring the new sidecar up now, or probes and routes fail until restarted.
                match self.api.post(&format!("/api/warp/{id}/connect")).await {
                    Ok(_) => self.notice(format!("{label} added; starting")),
                    Err(error) => {
                        self.notice(format!("{label} added, but it did not start: {error}"))
                    }
                }
                let _ = self.api.post(&format!("/api/warp/{id}/check")).await;
                self.refresh().await;
            }
            Err(error) => self.notice(format!("WARP add failed: {error:#}")),
        }
    }

    async fn remove_warp(&mut self, id: &str) {
        let mut config = match self.api.config().await {
            Ok(config) => config,
            Err(error) => return self.notice(format!("Config: {error:#}")),
        };
        let Some(instances) = config
            .get_mut("warp")
            .and_then(|warp| warp.get_mut("instances"))
            .and_then(Value::as_array_mut)
        else {
            return self.notice("Config has no warp.instances".to_string());
        };
        let before = instances.len();
        instances.retain(|instance| instance.get("id").and_then(Value::as_str) != Some(id));
        if instances.len() == before {
            return self.notice(format!("WARP {id} not found"));
        }
        // bring the sidecar down first so it never lingers as an orphan.
        let _ = self.api.post(&format!("/api/warp/{id}/disconnect")).await;
        match self
            .api
            .patch_config(json!({ "warp": { "instances": instances } }))
            .await
        {
            Ok(()) => {
                self.notice(format!("WARP {id} removed"));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("WARP remove failed: {error:#}")),
        }
    }

    async fn warp_action(&mut self, id: &str, action: &str) {
        let path = format!("/api/warp/{id}/{action}");
        match self.api.post(&path).await {
            Ok(_) => {
                self.notice(format!("WARP {id}: {action}"));
                self.refresh().await;
            }
            Err(error) => self.notice(format!("WARP {id}: {error:#}")),
        }
    }

    async fn rotate_all_warps(&mut self) {
        match self.api.post("/api/warp/rotate-all").await {
            Ok(_) => {
                self.notice("Rotating all WARP connections…".to_string());
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Rotate all failed: {error:#}")),
        }
    }

    async fn check_warps(&mut self) {
        let ids: Vec<String> = self
            .snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .warp
                    .instances
                    .iter()
                    .map(|warp| warp.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let checks = ids.into_iter().map(|id| {
            let api = self.api.clone();
            async move { api.post(&format!("/api/warp/{id}/check")).await }
        });
        let outcomes = futures_util::future::join_all(checks).await;
        let failed = outcomes.iter().filter(|outcome| outcome.is_err()).count();
        if failed == 0 {
            self.notice("WARP health checked".to_string());
        } else {
            self.notice(format!("{failed} WARP check(s) failed"));
        }
        self.refresh().await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn save_settings(
        &mut self,
        port: String,
        route: String,
        warp: String,
        fallback: bool,
        attempts: String,
        body_mb: String,
        gateway_key: String,
    ) {
        let attempts: i64 = attempts.trim().parse().unwrap_or(3).clamp(1, 10);
        let body_mb: i64 = body_mb.trim().parse().unwrap_or(32).clamp(1, 256);
        let port: u16 = match port.trim().parse() {
            Ok(port) if port >= 1024 => port,
            _ => return self.notice("Endpoint port must be between 1024 and 65535".to_string()),
        };
        // base address is fixed; only the port is configurable.
        let bind = format!("127.0.0.1:{port}");
        let new_key = gateway_key.trim();
        let mut gateway = json!({
            "bind": bind,
            "defaultRoute": route,
            "defaultWarpId": warp,
            "maxAttempts": attempts,
            "maxBodyBytes": body_mb * 1_048_576,
        });
        // empty means keep the current key; non-empty replaces it.
        if !new_key.is_empty() {
            gateway["apiKeys"] = json!([new_key]);
        }
        let patch = json!({
            "gateway": gateway,
            "warp": { "fallbackDirect": fallback }
        });
        match self.api.patch_config(patch).await {
            Ok(()) => {
                if let Some(settings) = &mut self.settings {
                    settings.port = port.to_string().into();
                    settings.default_route = route.into();
                    settings.default_warp = warp.into();
                    settings.max_attempts = attempts.to_string().into();
                    settings.max_body_mb = body_mb.to_string().into();
                    if !new_key.is_empty() {
                        settings.gateway_key = "".into();
                        settings.gateway_key_set = true;
                    }
                }
                self.settings_dirty = true;
                self.api.set_base(format!("http://127.0.0.1:{port}"));
                self.notice("Settings saved".to_string());
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Save failed: {error:#}")),
        }
    }

    async fn add_custom_provider(
        &mut self,
        id: String,
        name: String,
        base_url: String,
        api_key: String,
    ) {
        let mut id = id.trim().to_ascii_lowercase();
        let name = name.trim().to_string();
        if id.is_empty() {
            id = name
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() {
                        ch.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
                .trim_matches('-')
                .to_string();
        }
        if id.is_empty() {
            return self.notice("Custom provider needs an id".to_string());
        }
        if name.is_empty() {
            return self.notice("Custom provider needs a name".to_string());
        }
        if base_url.trim().is_empty() {
            return self.notice("Custom provider needs a base URL".to_string());
        }
        let body = json!({
            "id": id,
            "name": name,
            "baseUrl": base_url.trim(),
            "apiKey": api_key.trim(),
        });
        match self.api.post_json("/api/custom", body).await {
            Ok(_) => {
                self.notice(format!("Custom provider added: {id}"));
                self.refresh().await;
                self.refresh_catalog().await;
            }
            Err(error) => self.notice(format!("Add custom provider failed: {error:#}")),
        }
    }

    async fn remove_custom_provider(&mut self, id: &str) {
        if self.filters.model_provider == format!("custom:{id}") {
            self.filters.model_provider.clear();
        }
        match self.api.delete(&format!("/api/custom/{id}")).await {
            Ok(()) => {
                self.notice(format!("Custom provider removed: {id}"));
                self.refresh().await;
                self.refresh_catalog().await;
            }
            Err(error) => self.notice(format!("Remove custom provider failed: {error:#}")),
        }
    }

    async fn clear_gateway_key(&mut self) {
        let patch = json!({ "gateway": { "apiKeys": [] } });
        match self.api.patch_config(patch).await {
            Ok(()) => {
                if let Some(settings) = &mut self.settings {
                    settings.gateway_key = "".into();
                    settings.gateway_key_set = false;
                }
                self.settings_dirty = true;
                self.notice("Gateway key cleared".to_string());
                self.refresh().await;
            }
            Err(error) => self.notice(format!("Clear key failed: {error:#}")),
        }
    }

    fn playground(
        &mut self,
        model: String,
        system: String,
        message: String,
        stream: bool,
        temperature: f32,
    ) {
        if message.trim().is_empty() {
            self.notice("Message is empty".to_string());
            return;
        }
        if let Some(flag) = self.playing.take() {
            flag.store(true, Ordering::Relaxed);
        }
        let flag = Arc::new(AtomicBool::new(false));
        self.playing = Some(flag.clone());
        let api = self.api.clone();
        let tx = self.tx.clone();
        let config_path = self.config_path();
        tokio::spawn(async move {
            let hub_key = read_gateway_key(&config_path).await;
            let result = stream_chat(
                &api,
                &tx,
                flag,
                ChatRequest {
                    model,
                    system,
                    message,
                    stream,
                    temperature,
                },
                hub_key,
            )
            .await;
            if let Err(error) = result {
                let _ = tx.send(AppEvent::PlaygroundDone {
                    meta: "failed".to_string(),
                    error: format!("{error:#}"),
                });
            }
        });
    }

    async fn bootstrap_donate(&mut self) {
        let out = self.donate.recover(now_ms()).await;
        self.apply(out);
        let out = self.donate.reopen();
        self.apply(out);
        // the community card only needs the stats; config is fetched on the donate page.
        let out = self.donate.refresh_stats().await;
        self.apply(out);
    }

    /// load the public donation config on demand (donate page opened or first charge).
    async fn ensure_donate_config(&mut self) {
        if !self.donate_enabled || self.donate.config().is_some() {
            return;
        }
        let out = self.donate.refresh_config().await;
        self.apply(out);
    }

    async fn create_donation(&mut self, amount: String, name: String, message: String) {
        if !self.donate_enabled {
            self.notice("Donations are not configured on this build".to_string());
            return;
        }
        if self.donate_busy || self.donate.show_pay_card() || self.donate.is_corrupt() {
            return;
        }
        // the limits/presets come from config; load it once before the first charge.
        self.ensure_donate_config().await;
        // a new intent cancels any pending success animation.
        self.donate_success = false;
        self.success_token = self.success_token.wrapping_add(1);
        self.donate_busy = true;
        self.emit_donate();
        let out = self
            .donate
            .create(&amount, &name, &message, now_ms(), || {
                uuid::Uuid::new_v4().to_string()
            })
            .await;
        self.donate_busy = false;
        self.apply(out);
    }

    async fn refresh_donation(&mut self) {
        let out = self.donate.refresh(now_ms()).await;
        let paid_now = out.paid_now;
        self.apply(out);
        if paid_now {
            // hide the pay card immediately, show success after 3s.
            self.schedule_success();
            // config is already loaded; only the community totals changed.
            let stats = self.donate.refresh_stats().await;
            self.apply(stats);
        }
    }

    fn close_donation(&mut self) {
        // closing the window never cancels the charge: hide it, keep the intent.
        self.donate_success = false;
        self.success_token = self.success_token.wrapping_add(1);
        let out = self.donate.close_window();
        self.apply(out);
    }

    fn repair_donation(&mut self) {
        let out = self.donate.resolve_corrupt(now_ms());
        self.apply(out);
    }

    fn schedule_success(&mut self) {
        self.success_token = self.success_token.wrapping_add(1);
        let token = self.success_token;
        let cmd = self.cmd.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let _ = cmd.send(Command::DonationSucceeded(token));
        });
    }

    fn show_success(&mut self, token: u64) {
        // ignore a timer from a previous charge.
        if token == self.success_token && self.donate.paid() {
            self.donate_success = true;
            self.emit_donate();
        }
    }

    // poll the pending charge every five seconds until it reaches a terminal state.
    fn spawn_poll(&mut self) {
        if self.donate_poll_spawned {
            return;
        }
        self.donate_poll_spawned = true;
        let generation = self.donate.begin_poll();
        let stop = self.donate_poll_stop.clone();
        let cmd = self.cmd.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if cmd.send(Command::PollDonation(generation)).is_err() {
                    break;
                }
            }
        });
    }

    fn stop_poll(&mut self) {
        self.donate.bump_generation();
        self.donate_poll_spawned = false;
        self.donate_poll_stop.store(true, Ordering::SeqCst);
        self.donate_poll_stop = Arc::new(AtomicBool::new(false));
    }

    fn apply(&mut self, out: crate::donate_flow::Outcomes) {
        for message in out.notices {
            self.notice(message);
        }
        if out.changed {
            self.emit_donate();
        }
        if out.stop_poll {
            self.stop_poll();
        }
        if out.start_poll {
            self.spawn_poll();
        }
    }

    fn emit_donate(&self) {
        let mut view = crate::model::DonateView::default();
        if let Some(charge) = self.donate.charge() {
            view.id = charge.id.clone();
            view.amount = charge.amount.clone();
            view.status = charge.status.clone();
            view.donor_name = charge.donor_name.clone();
            view.message = charge.message.clone();
            view.copy_paste = charge.copy_paste.clone();
            view.qr_base64 = charge.qr_base64.clone();
            view.paid = charge.paid;
        }
        view.show_pay_card = self.donate.show_pay_card();
        view.success = self.donate_success && self.donate.paid();
        view.blocked = self.donate.is_corrupt();
        view.busy = self.donate_busy;
        view.enabled = self.donate_enabled;
        view.stats = self
            .donate
            .stats()
            .map(|stats| {
                format!(
                    "{} donations · {} raised",
                    stats.total_paid,
                    crate::donate::format_brl(stats.total_brl)
                )
            })
            .unwrap_or_default();
        if let Some(config) = self.donate.config() {
            view.presets = config
                .presets_brl()
                .into_iter()
                .map(|value| value as i32)
                .collect();
        }
        let _ = self.tx.send(AppEvent::Donate(view));
    }

    fn config_path(&self) -> String {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.system.config_path.clone())
            .unwrap_or_else(|| "data/config.json".to_string())
    }

    fn notice(&self, message: String) {
        let _ = self.tx.send(AppEvent::Notice(message));
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// read the hub key from local config; `None` means loopback is open.
async fn read_gateway_key(path: &str) -> Option<String> {
    let bytes = tokio::fs::read(path).await.ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("gateway")?
        .get("apiKeys")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|key| !key.is_empty())
        .map(str::to_string)
}

struct ChatRequest {
    model: String,
    system: String,
    message: String,
    stream: bool,
    temperature: f32,
}

async fn poll_login(
    api: Api,
    cmd: UnboundedSender<Command>,
    tx: UnboundedSender<AppEvent>,
    provider: String,
) {
    let path = format!("/api/login/{provider}/state");
    let mut last = String::new();
    for _ in 0..300 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let value = match api.get_value(&path).await {
            Ok(value) => value,
            Err(error) => {
                let _ = tx.send(AppEvent::Login(LoginView {
                    provider: provider.clone(),
                    status: "error".to_string(),
                    message: format!("{error:#}"),
                    done: true,
                    ok: false,
                    ..LoginView::default()
                }));
                return;
            }
        };
        let status = value.get("status").and_then(Value::as_str).unwrap_or("");
        let terminal = matches!(
            status,
            "completed" | "failed" | "expired" | "canceled" | "done" | "error" | "idle"
        );
        if status == last && !terminal {
            continue;
        }
        last = status.to_string();
        let ok = matches!(status, "completed" | "done");
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(status)
            .to_string();
        let url = value
            .pointer("/session/verificationUri")
            .and_then(Value::as_str)
            .or_else(|| value.get("url").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let code = value
            .pointer("/session/userCode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let _ = tx.send(AppEvent::Login(LoginView {
            provider: provider.clone(),
            status: status.to_string(),
            message,
            url,
            code,
            done: terminal,
            ok,
        }));
        if !terminal {
            continue;
        }
        if ok {
            let _ = cmd.send(Command::Refresh);
        }
        return;
    }
    let _ = tx.send(AppEvent::Login(LoginView {
        provider,
        status: "expired".to_string(),
        message: "login timed out".to_string(),
        done: true,
        ok: false,
        ..LoginView::default()
    }));
}

async fn stream_chat(
    api: &Api,
    tx: &UnboundedSender<AppEvent>,
    flag: Arc<AtomicBool>,
    request: ChatRequest,
    hub_key: Option<String>,
) -> Result<()> {
    let ChatRequest {
        model,
        system,
        message,
        stream,
        temperature,
    } = request;
    let mut messages = Vec::new();
    if !system.trim().is_empty() {
        messages.push(json!({ "role": "system", "content": system }));
    }
    messages.push(json!({ "role": "user", "content": message }));
    let body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "temperature": temperature
    });
    let response = api.chat(body, hub_key.as_deref()).await.context("chat")?;
    let started = Instant::now();
    let mut buffer: Vec<u8> = Vec::new();
    let mut output = String::new();
    let mut body_stream = response.bytes_stream();
    let mut finished = false;
    while let Some(chunk) = body_stream.next().await {
        if flag.load(Ordering::Relaxed) {
            break;
        }
        let chunk = chunk.context("chunk")?;
        buffer.extend_from_slice(&chunk);
        while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=position).collect();
            let line = String::from_utf8_lossy(&line[..line.len().saturating_sub(1)]);
            let line = line.trim_end_matches('\r');
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                finished = true;
                break;
            }
            let Ok(value) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(error) = value.get("error") {
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream error");
                let _ = tx.send(AppEvent::PlaygroundDone {
                    meta: "error".to_string(),
                    error: text.to_string(),
                });
                return Ok(());
            }
            if let Some(delta) = value
                .get("choices")
                .and_then(|choices| choices.get(0))
                .and_then(|choice| choice.get("delta"))
                .and_then(|delta| delta.get("content"))
                .and_then(Value::as_str)
            {
                if !delta.is_empty() {
                    output.push_str(delta);
                    if stream {
                        let _ = tx.send(AppEvent::PlaygroundDelta(delta.to_string()));
                    }
                }
            }
        }
        if finished {
            break;
        }
    }
    let output_chars = output.chars().count();
    if !stream && !output.is_empty() {
        let _ = tx.send(AppEvent::PlaygroundDelta(output));
    }
    let elapsed = started.elapsed().as_millis();
    let meta = if stream {
        format!("{elapsed}ms · stream")
    } else {
        format!("{elapsed}ms · {output_chars} chars")
    };
    let _ = tx.send(AppEvent::PlaygroundDone {
        meta,
        error: if flag.load(Ordering::Relaxed) {
            "cancelled".to_string()
        } else {
            String::new()
        },
    });
    Ok(())
}

async fn sse_loop(api: Api, tx: UnboundedSender<Command>) {
    loop {
        match api.events().await {
            Ok(response) => {
                let mut last = Instant::now() - Duration::from_secs(1);
                let mut buffer: Vec<u8> = Vec::new();
                let mut stream = response.bytes_stream();
                while let Some(Ok(chunk)) = stream.next().await {
                    buffer.extend_from_slice(&chunk);
                    while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = buffer.drain(..=position).collect();
                        let line = String::from_utf8_lossy(&line[..line.len().saturating_sub(1)]);
                        if line.starts_with("data:") && last.elapsed() > Duration::from_millis(300)
                        {
                            if tx.send(Command::Refresh).is_err() {
                                return;
                            }
                            last = Instant::now();
                        }
                    }
                }
            }
            Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// pick the next `warp-N` id, label and free port; the user never sets these.
fn next_warp_slot(instances: &[Value]) -> (String, String, u16) {
    let mut n = instances.len() + 1;
    loop {
        let id = format!("warp-{n}");
        let used = instances
            .iter()
            .any(|instance| instance.get("id").and_then(Value::as_str) == Some(id.as_str()));
        if !used {
            break;
        }
        n += 1;
    }
    let mut port = 40000u32 + (n.saturating_sub(1) as u32);
    while instances
        .iter()
        .any(|instance| instance.get("port").and_then(Value::as_u64) == Some(port as u64))
    {
        port += 1;
    }
    let label = if n == 1 {
        "WARP".to_string()
    } else {
        format!("WARP {n}")
    };
    (format!("warp-{n}"), label, port as u16)
}

#[cfg(test)]
mod tests {
    use super::next_warp_slot;
    use serde_json::json;

    fn instances(ids: &[&str]) -> Vec<serde_json::Value> {
        ids.iter()
            .enumerate()
            .map(|(i, id)| json!({ "id": id, "port": 40000 + i as u64 }))
            .collect()
    }

    #[test]
    fn next_slot_appends_warp_three_by_default() {
        let existing = instances(&["warp-1", "warp-2"]);
        let (id, label, port) = next_warp_slot(&existing);
        assert_eq!(id, "warp-3");
        assert_eq!(label, "WARP 3");
        assert_eq!(port, 40002);
    }

    #[test]
    fn next_slot_keeps_counting() {
        let existing = instances(&["warp-1", "warp-2", "warp-3", "warp-4"]);
        let (id, label, port) = next_warp_slot(&existing);
        assert_eq!(id, "warp-5");
        assert_eq!(label, "WARP 5");
        assert_eq!(port, 40004);
    }

    #[test]
    fn next_slot_skips_a_used_port() {
        let existing = vec![
            json!({ "id": "warp-1", "port": 40000 }),
            json!({ "id": "warp-2", "port": 40002 }),
        ];
        let (_id, _label, port) = next_warp_slot(&existing);
        assert_eq!(port, 40003);
    }

    #[test]
    fn first_slot_is_named_warp() {
        let (id, label, port) = next_warp_slot(&[]);
        assert_eq!(id, "warp-1");
        assert_eq!(label, "WARP");
        assert_eq!(port, 40000);
    }
}
