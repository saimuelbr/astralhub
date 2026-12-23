//! native warp supervisor: in-process tunnels + per-sandbox proxy, no containers/daemons.

pub mod engine;
pub mod frontend;
pub mod manager;
pub mod masque;
pub mod masque_tunnel;
pub mod native;
pub mod netstack;
pub mod packet;
pub mod registration;
pub mod sandbox;
pub mod wireguard;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use astral_core::config::{EgressRoute, HubConfig, WarpConfig, WarpInstance};
use astral_egress::client::{EgressClient, EgressRequest};
use http::Method;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::native::NativeWarpRuntime;

/// stagger successive warp connects so registration bursts don't leave some down.
const EGRESS_STAGGER: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub enum WarpError {
    #[error("WARP instance not found: {0}")]
    NotFound(String),
    #[error("WARP instance is disabled: {0}")]
    Disabled(String),
    #[error("WARP instance is not managed: {0}")]
    NotManaged(String),
    #[error("WARP did not become healthy: {0}")]
    Unhealthy(String),
    #[error("WARP probe failed: {0}")]
    Probe(String),
    #[error("WARP instances share the same exit IP: {0} and {1}")]
    SameIp(String, String),
    #[error("WARP configuration error: {0}")]
    Config(String),
    #[error("native WARP error: {0}")]
    Runtime(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WarpProbe {
    pub ip: String,
    #[serde(default)]
    pub colo: String,
    #[serde(default)]
    pub loc: String,
    #[serde(default)]
    pub warp: String,
    pub checked_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarpStatus {
    pub id: String,
    pub proxy: String,
    pub enabled: bool,
    pub managed: bool,
    pub running: bool,
    pub health: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<WarpProbe>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RotateOutcome {
    pub id: String,
    pub old_ip: String,
    pub new_ip: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct WarpSupervisor {
    config: RwLock<WarpConfig>,
    #[allow(dead_code)]
    root: PathBuf,
    runtime: Arc<NativeWarpRuntime>,
    probes: Mutex<HashMap<String, (Instant, WarpProbe)>>,
}

impl WarpSupervisor {
    pub fn new(root: impl AsRef<Path>, config: WarpConfig) -> Result<Self, WarpError> {
        let hub = HubConfig {
            warp: config.clone(),
            ..HubConfig::default()
        };
        let egress = EgressClient::from_hub(&hub).map_err(|e| WarpError::Config(e.to_string()))?;
        let state_root = root.as_ref().join("data").join("warp");
        let runtime = NativeWarpRuntime::new_with(egress, crate::registration::DEFAULT_API_BASE)
            .with_state_root(state_root);
        Ok(Self {
            config: RwLock::new(config),
            root: root.as_ref().to_path_buf(),
            runtime: Arc::new(runtime),
            probes: Mutex::new(HashMap::new()),
        })
    }

    pub fn update_config(&self, config: WarpConfig) {
        if let Ok(mut guard) = self.config.write() {
            *guard = config;
        }
    }

    pub fn config(&self) -> WarpConfig {
        self.config
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn instance(&self, id: &str) -> Result<WarpInstance, WarpError> {
        self.config
            .read()
            .map_err(|_| WarpError::Config("warp config lock poisoned".to_string()))?
            .instances
            .iter()
            .find(|instance| instance.id == id)
            .cloned()
            .ok_or_else(|| WarpError::NotFound(id.to_string()))
    }

    fn listen(instance: &WarpInstance) -> Result<SocketAddr, WarpError> {
        format!("{}:{}", instance.host, instance.port)
            .parse()
            .map_err(|e| WarpError::Config(format!("invalid listen address: {e}")))
    }

    pub async fn up(&self, id: &str) -> Result<(), WarpError> {
        let instance = self.instance(id)?;
        if !instance.enabled {
            return Err(WarpError::Disabled(id.to_string()));
        }
        if !instance.manage {
            return Err(WarpError::NotManaged(id.to_string()));
        }
        let addr = Self::listen(&instance)?;
        self.runtime
            .ensure(id, addr)
            .await
            .map_err(|e| WarpError::Runtime(e.to_string()))?;
        Ok(())
    }

    pub async fn down(&self, id: &str) -> Result<(), WarpError> {
        let instance = self.instance(id)?;
        if !instance.manage {
            return Err(WarpError::NotManaged(id.to_string()));
        }
        self.runtime.remove(id).await;
        self.probes.lock().await.remove(id);
        Ok(())
    }

    pub async fn restart(&self, id: &str) -> Result<(), WarpError> {
        let instance = self.instance(id)?;
        if !instance.manage {
            return Err(WarpError::NotManaged(id.to_string()));
        }
        let addr = Self::listen(&instance)?;
        self.runtime
            .rotate(id, addr)
            .await
            .map_err(|e| WarpError::Runtime(e.to_string()))?;
        self.probes.lock().await.remove(id);
        Ok(())
    }

    pub async fn ensure(&self, id: &str) -> Result<WarpStatus, WarpError> {
        let instance = self.instance(id)?;
        if !instance.enabled {
            return Err(WarpError::Disabled(id.to_string()));
        }
        let down = self.runtime.addr(id).await.is_none();
        let dead = !self.runtime.is_alive(id).await;
        if down || dead {
            if !instance.auto_start {
                return Err(WarpError::Unhealthy(format!(
                    "{id} is not running and autoStart=false"
                )));
            }
            self.up(id).await?;
        }
        self.status(id).await
    }

    /// start enabled managed auto-start instances not yet up.
    /// masque exits already distinct (own ipv6); rotation is user-driven only.
    /// stagger connects when >1 so simultaneous registrations don't fail some instances.
    pub async fn ensure_all_auto(&self) -> Vec<WarpStatus> {
        let ids: Vec<String> = self
            .config()
            .instances
            .iter()
            .filter(|instance| instance.enabled && instance.manage && instance.auto_start)
            .map(|instance| instance.id.clone())
            .collect();
        let stagger = ids.len() > 1;
        let mut out = Vec::with_capacity(ids.len());
        let mut signaled = false;
        for id in &ids {
            let needs = self.runtime.addr(id).await.is_none() || !self.runtime.is_alive(id).await;
            if needs && stagger && signaled {
                tokio::time::sleep(EGRESS_STAGGER).await;
            }
            if needs {
                signaled = true;
            }
            match self.ensure(id).await {
                Ok(status) => out.push(status),
                Err(_) => out.push(self.status(id).await.unwrap_or_else(|error| WarpStatus {
                    id: id.clone(),
                    proxy: String::new(),
                    enabled: true,
                    managed: true,
                    running: false,
                    health: "error".to_string(),
                    probe: None,
                    error: Some(error.to_string()),
                })),
            }
        }
        out
    }

    pub async fn status(&self, id: &str) -> Result<WarpStatus, WarpError> {
        let instance = self.instance(id)?;
        let running = self.runtime.addr(id).await.is_some() && self.runtime.is_alive(id).await;
        let probe = self.last_probe(id).await;
        let health = if !instance.enabled {
            "disabled"
        } else if running {
            match &probe {
                Some(probe) if probe.warp == "on" => "healthy",
                Some(_) => "degraded",
                None => "starting",
            }
        } else {
            "missing"
        };
        Ok(WarpStatus {
            id: instance.id.clone(),
            proxy: format!("{}:{}", instance.host, instance.port),
            enabled: instance.enabled,
            managed: instance.manage,
            running,
            health: health.to_string(),
            probe,
            error: None,
        })
    }

    pub async fn status_all(&self) -> Vec<WarpStatus> {
        let ids: Vec<String> = self
            .config()
            .instances
            .iter()
            .map(|instance| instance.id.clone())
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            match self.status(&id).await {
                Ok(status) => out.push(status),
                Err(error) => out.push(WarpStatus {
                    id: id.clone(),
                    proxy: String::new(),
                    enabled: false,
                    managed: false,
                    running: false,
                    health: "error".to_string(),
                    probe: None,
                    error: Some(error.to_string()),
                }),
            }
        }
        out
    }

    pub async fn probe(&self, id: &str, force: bool) -> Result<WarpProbe, WarpError> {
        if !force {
            if let Ok(probe) = self.probe_cached(id).await {
                return Ok(probe);
            }
        }
        let (ip, colo, warp) = self
            .runtime
            .probe(id)
            .await
            .map_err(|e| WarpError::Probe(e.to_string()))?;
        let probe = WarpProbe {
            ip,
            colo,
            loc: String::new(),
            warp: if warp {
                "on".to_string()
            } else {
                "off".to_string()
            },
            checked_at_ms: now_ms(),
        };
        self.probes
            .lock()
            .await
            .insert(id.to_string(), (Instant::now(), probe.clone()));
        Ok(probe)
    }

    pub async fn verify_distinct(&self, ids: &[&str]) -> Result<Vec<WarpProbe>, WarpError> {
        let mut out = Vec::new();
        let mut ips: HashMap<String, String> = HashMap::new();
        for id in ids {
            let probe = self.probe(id, true).await?;
            if let Some(other) = ips.insert(probe.ip.clone(), (*id).to_string()) {
                return Err(WarpError::SameIp(other, (*id).to_string()));
            }
            out.push(probe);
        }
        Ok(out)
    }

    pub async fn rotate_all(&self) -> Vec<RotateOutcome> {
        let ids: Vec<String> = self
            .config()
            .instances
            .iter()
            .filter(|instance| instance.enabled && instance.manage)
            .map(|instance| instance.id.clone())
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.push(self.rotate_one(&id).await);
        }
        out
    }

    async fn rotate_one(&self, id: &str) -> RotateOutcome {
        let old_ip = self
            .probe(id, true)
            .await
            .map(|probe| probe.ip)
            .unwrap_or_default();
        let instance = match self.instance(id) {
            Ok(instance) => instance,
            Err(error) => {
                return RotateOutcome {
                    id: id.to_string(),
                    old_ip,
                    new_ip: String::new(),
                    ok: false,
                    error: Some(error.to_string()),
                };
            }
        };
        let addr = match Self::listen(&instance) {
            Ok(addr) => addr,
            Err(error) => {
                return RotateOutcome {
                    id: id.to_string(),
                    old_ip,
                    new_ip: String::new(),
                    ok: false,
                    error: Some(error.to_string()),
                };
            }
        };
        if let Err(error) = self.runtime.rotate(id, addr).await {
            return RotateOutcome {
                id: id.to_string(),
                old_ip,
                new_ip: String::new(),
                ok: false,
                error: Some(error.to_string()),
            };
        }
        self.probes.lock().await.remove(id);
        let new_ip = self
            .probe(id, true)
            .await
            .map(|probe| probe.ip)
            .unwrap_or_default();
        RotateOutcome {
            id: id.to_string(),
            old_ip,
            new_ip: new_ip.clone(),
            ok: !new_ip.is_empty(),
            error: None,
        }
    }

    async fn probe_cached(&self, id: &str) -> Result<WarpProbe, WarpError> {
        let ttl = Duration::from_millis(self.config().ttl_ms.max(1));
        let guard = self.probes.lock().await;
        match guard.get(id) {
            Some((at, probe)) if at.elapsed() <= ttl => Ok(probe.clone()),
            _ => Err(WarpError::Probe("not probed".to_string())),
        }
    }

    async fn last_probe(&self, id: &str) -> Option<WarpProbe> {
        self.probes
            .lock()
            .await
            .get(id)
            .map(|(_, probe)| probe.clone())
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// raw exit probe via direct egress, no sandbox.
pub async fn trace(client: &EgressClient, warp_id: Option<String>) -> Result<WarpProbe, WarpError> {
    let route = if warp_id.is_some() {
        EgressRoute::Warp
    } else {
        EgressRoute::Direct
    };
    let request = EgressRequest::new(Method::GET, "https://www.cloudflare.com/cdn-cgi/trace")
        .route(route, warp_id)
        .timeout(Duration::from_secs(15));
    let response = client
        .send(request)
        .await
        .map_err(|e| WarpError::Probe(e.to_string()))?;
    use http_body_util::BodyExt;
    let body = response
        .body
        .collect()
        .await
        .map_err(|e| WarpError::Probe(e.to_string()))?
        .to_bytes();
    Ok(parse_trace(&String::from_utf8_lossy(&body), now_ms()))
}

pub fn parse_trace(text: &str, checked_at_ms: u64) -> WarpProbe {
    let mut fields = HashMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            fields.insert(key.trim(), value.trim());
        }
    }
    WarpProbe {
        ip: fields.get("ip").copied().unwrap_or_default().to_string(),
        colo: fields.get("colo").copied().unwrap_or_default().to_string(),
        loc: fields.get("loc").copied().unwrap_or_default().to_string(),
        warp: fields.get("warp").copied().unwrap_or("off").to_string(),
        checked_at_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_parsing_keeps_warp_state() {
        let probe = parse_trace("ip=2001:db8::1\ncolo=FOR\nloc=BR\nwarp=on\n", 7);
        assert_eq!(probe.ip, "2001:db8::1");
        assert_eq!(probe.colo, "FOR");
        assert_eq!(probe.loc, "BR");
        assert_eq!(probe.warp, "on");
        assert_eq!(probe.checked_at_ms, 7);
    }

    #[tokio::test]
    async fn supervisor_status_lists_configured_instances() {
        let supervisor = WarpSupervisor::new("/tmp", WarpConfig::default()).unwrap();
        let statuses = supervisor.status_all().await;
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].id, "warp-1");
        assert!(supervisor.instance("nope").is_err());
    }
}
