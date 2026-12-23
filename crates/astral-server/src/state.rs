use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use astral_core::config::HubConfig;
use astral_egress::bridge::{BridgeClient, BridgeSupervisor};
use astral_egress::client::EgressClient;
use astral_providers::registry::ModelCatalog;
use astral_runtime::{LogStore, Runtime};
use astral_store::ConfigStore;
use astral_warp::WarpSupervisor;
use serde_json::{json, Value};

use crate::login::LoginManager;

pub struct AppState {
    pub store: ConfigStore,
    pub runtime: Arc<Runtime>,
    pub catalog: Arc<ModelCatalog>,
    pub logs: Arc<LogStore>,
    pub egress: Arc<EgressClient>,
    pub bridge: Option<Arc<BridgeSupervisor>>,
    pub warp: Option<Arc<WarpSupervisor>>,
    pub logins: Arc<LoginManager>,
    pub started: Instant,
    pub service: &'static str,
    pub version: &'static str,
    /// currently bound address; wrapped so a rebind can update it.
    pub bind: Arc<tokio::sync::RwLock<SocketAddr>>,
    pub loopback: bool,
    /// fired when the config's bind address changes.
    pub rebind: Arc<tokio::sync::Notify>,
    /// per-account ccode quota summary, refreshed in the background.
    pub ccode_usage: Arc<tokio::sync::RwLock<HashMap<String, String>>>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("config", &self.store.path())
            .field(
                "bind",
                &self
                    .bind
                    .try_read()
                    .map(|addr| *addr)
                    .unwrap_or_else(|_| "127.0.0.1:0".parse().unwrap()),
            )
            .finish_non_exhaustive()
    }
}

impl AppState {
    pub async fn bridge_client(&self) -> Option<BridgeClient> {
        match &self.bridge {
            Some(supervisor) => supervisor.client().await,
            None => None,
        }
    }

    pub async fn bridge_up(&self) -> bool {
        match &self.bridge {
            Some(supervisor) => supervisor.is_up().await,
            None => false,
        }
    }

    pub fn config(&self) -> Arc<HubConfig> {
        self.store.current()
    }

    /// push a saved config into long-lived services that cache it, so no restart is needed.
    pub fn reload_runtime_config(&self, config: &HubConfig) {
        if let Some(warp) = &self.warp {
            warp.update_config(config.warp.clone());
        }
        self.egress.update_from_hub(config);
    }

    pub fn uptime_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub async fn health(&self) -> Value {
        let config = self.config();
        let bridge = self.bridge_up().await;
        let enabled = config
            .accounts
            .iter()
            .filter(|account| account.enabled)
            .count();
        json!({
            "status": "ok",
            "ready": true,
            "service": self.service,
            "version": self.version,
            "configPath": self.store.path().display().to_string(),
            "uptimeMs": self.uptime_ms(),
            "bind": self
                .bind
                .try_read()
                .map(|addr| addr.to_string())
                .unwrap_or_else(|_| "127.0.0.1:0".to_string()),
            "bridge": {
                "configured": self.bridge.is_some(),
                "up": bridge,
            },
            "warp": {
                "enabled": config.warp.enabled,
                "instances": config.warp.instances.iter().map(|instance| json!({
                    "id": instance.id,
                    "enabled": instance.enabled,
                    "host": instance.host,
                    "port": instance.port,
                })).collect::<Vec<_>>(),
            },
            "accounts": {
                "total": config.accounts.len(),
                "enabled": enabled,
            },
            "providers": ["opencode"],
            "inflight": self.logs.stats().inflight,
        })
    }
}
