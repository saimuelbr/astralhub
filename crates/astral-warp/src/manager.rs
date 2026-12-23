//! multi-sandbox manager: probe exits, verify distinct, rotate to fresh exit.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use astral_egress::client::EgressClient;
use tokio::sync::RwLock;

use crate::sandbox::{EgressSandbox, ExitInfo};
use crate::wireguard::WireGuardError;

const RETIRED_TTL: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error("wireguard: {0}")]
    Wireguard(#[from] WireGuardError),
    #[error("sandbox not found: {0}")]
    NotFound(String),
    #[error("exit ip collision: {a} and {b}")]
    Collision { a: String, b: String },
    #[error("rotation did not produce a new exit ip")]
    StaleExit,
}

struct ManagedEgress {
    sandbox: Arc<EgressSandbox>,
    exit: Option<ExitInfo>,
}

pub struct NativeWarp {
    client: EgressClient,
    api_base: String,
    egresses: RwLock<HashMap<String, ManagedEgress>>,
    retired: RwLock<HashMap<String, Vec<(Instant, String)>>>,
}

impl NativeWarp {
    pub fn new(client: EgressClient, api_base: impl Into<String>) -> Self {
        Self {
            client,
            api_base: api_base.into(),
            egresses: RwLock::new(HashMap::new()),
            retired: RwLock::new(HashMap::new()),
        }
    }

    pub fn from_defaults() -> Result<Self, ManagerError> {
        let client = crate::wireguard::direct_client()?;
        Ok(Self::new(client, crate::registration::DEFAULT_API_BASE))
    }

    pub async fn ids(&self) -> Vec<String> {
        self.egresses.read().await.keys().cloned().collect()
    }

    pub async fn ensure(&self, id: &str) -> Result<ExitInfo, ManagerError> {
        if let Some(exit) = self.exit(id).await {
            return Ok(exit);
        }
        let sandbox = Arc::new(
            EgressSandbox::open(id.to_string(), &self.client, &self.api_base, None).await?,
        );
        let exit = sandbox.exit_info().await?;
        self.egresses.write().await.insert(
            id.to_string(),
            ManagedEgress {
                sandbox,
                exit: Some(exit.clone()),
            },
        );
        Ok(exit)
    }

    pub async fn exit(&self, id: &str) -> Option<ExitInfo> {
        self.egresses
            .read()
            .await
            .get(id)
            .and_then(|entry| entry.exit.clone())
    }

    pub async fn probe(&self, id: &str) -> Result<ExitInfo, ManagerError> {
        let sandbox = self
            .egresses
            .read()
            .await
            .get(id)
            .map(|entry| Arc::clone(&entry.sandbox))
            .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
        let exit = sandbox.exit_info().await?;
        if let Some(entry) = self.egresses.write().await.get_mut(id) {
            entry.exit = Some(exit.clone());
        }
        Ok(exit)
    }

    /// every running sandbox must have a distinct public exit ip.
    pub async fn verify_distinct(&self) -> Result<Vec<(String, ExitInfo)>, ManagerError> {
        let entries: Vec<(String, Arc<EgressSandbox>)> = self
            .egresses
            .read()
            .await
            .iter()
            .map(|(id, entry)| (id.clone(), Arc::clone(&entry.sandbox)))
            .collect();
        let mut seen: HashMap<String, String> = HashMap::new();
        let mut out = Vec::new();
        for (id, sandbox) in entries {
            let exit = sandbox.exit_info().await?;
            if let Some(other) = seen.insert(exit.ip.clone(), id.clone()) {
                return Err(ManagerError::Collision { a: other, b: id });
            }
            out.push((id, exit));
        }
        Ok(out)
    }

    pub async fn rotate(&self, id: &str) -> Result<ExitInfo, ManagerError> {
        let old_ip = self.exit(id).await.map(|exit| exit.ip).unwrap_or_default();
        if !old_ip.is_empty() {
            self.retire(id, &old_ip).await;
        }
        self.egresses.write().await.remove(id);
        let exit = self.ensure(id).await?;
        if !old_ip.is_empty() && exit.ip == old_ip {
            self.retire(id, &exit.ip).await;
            self.egresses.write().await.remove(id);
            let retry = self.ensure(id).await?;
            if retry.ip == old_ip {
                return Err(ManagerError::StaleExit);
            }
            return Ok(retry);
        }
        Ok(exit)
    }

    pub async fn is_retired(&self, id: &str, ip: &str) -> bool {
        let mut retired = self.retired.write().await;
        let entry = retired.entry(id.to_string()).or_default();
        entry.retain(|(at, _)| at.elapsed() < RETIRED_TTL);
        entry.iter().any(|(_, seen)| seen == ip)
    }

    async fn retire(&self, id: &str, ip: &str) {
        if ip.is_empty() {
            return;
        }
        let mut retired = self.retired.write().await;
        let entry = retired.entry(id.to_string()).or_default();
        entry.retain(|(at, _)| at.elapsed() < RETIRED_TTL);
        if !entry.iter().any(|(_, seen)| seen == ip) {
            entry.push((Instant::now(), ip.to_string()));
        }
    }

    pub async fn sandbox(&self, id: &str) -> Option<Arc<EgressSandbox>> {
        self.egresses
            .read()
            .await
            .get(id)
            .map(|entry| Arc::clone(&entry.sandbox))
    }

    pub async fn health(&self) -> Vec<(String, Result<ExitInfo, String>)> {
        let entries: Vec<(String, Arc<EgressSandbox>)> = self
            .egresses
            .read()
            .await
            .iter()
            .map(|(id, entry)| (id.clone(), Arc::clone(&entry.sandbox)))
            .collect();
        let mut out = Vec::new();
        for (id, sandbox) in entries {
            out.push((id, sandbox.exit_info().await.map_err(|e| e.to_string())));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_ttl_logic_is_local() {
        // pure sanity: the ttl constant is positive.
        assert!(RETIRED_TTL.as_secs() > 0);
    }

    /// live: two egresses on warp + rotation to new exit.
    #[tokio::test]
    #[ignore = "registers devices and dials warp; set ASTRAL_WARP_LIVE=1"]
    async fn live_manager_rotates_and_verifies() {
        if !crate::registration::live_gate().await {
            return;
        }
        let manager = NativeWarp::from_defaults().expect("manager");
        let a = manager.ensure("warp-01").await.expect("ensure a");
        let b = manager.ensure("warp-02").await.expect("ensure b");
        assert!(a.warp && b.warp);
        let rotated = manager.rotate("warp-01").await.expect("rotate");
        assert!(rotated.warp);
        // the retired ip must be remembered.
        assert!(manager.is_retired("warp-01", &a.ip).await || rotated.ip != a.ip);
        let ids = manager.ids().await;
        assert!(ids.contains(&"warp-01".to_string()));
        assert!(ids.contains(&"warp-02".to_string()));
    }
}
