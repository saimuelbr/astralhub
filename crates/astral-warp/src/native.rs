//! in-process warp egress (sandbox + local connect proxy), no external processes/drivers.

use std::sync::Arc;

use tokio::sync::RwLock;

use crate::sandbox::EgressSandbox;
use crate::wireguard::WireGuardError;

pub struct NativeProxies {
    inner: RwLock<std::collections::HashMap<String, String>>,
}

impl NativeProxies {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(std::collections::HashMap::new()),
        }
    }
}

impl Default for NativeProxies {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NativeWarpError {
    #[error("wireguard: {0}")]
    WireGuard(#[from] WireGuardError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub struct NativeWarpRuntime {
    client: astral_egress::client::EgressClient,
    api_base: String,
    proxies: NativeProxies,
    sandboxes: RwLock<std::collections::HashMap<String, Arc<EgressSandbox>>>,
    /// bound local proxy tasks per instance; aborted on removal.
    handles: RwLock<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>,
    state_root: std::path::PathBuf,
}

impl NativeWarpRuntime {
    pub fn new() -> Result<Self, NativeWarpError> {
        Ok(Self {
            client: crate::wireguard::direct_client()?,
            api_base: crate::registration::DEFAULT_API_BASE.to_string(),
            proxies: NativeProxies::new(),
            sandboxes: RwLock::new(std::collections::HashMap::new()),
            handles: RwLock::new(std::collections::HashMap::new()),
            state_root: std::env::temp_dir().join("astral-warp-state"),
        })
    }

    pub fn new_with(
        client: astral_egress::client::EgressClient,
        api_base: impl Into<String>,
    ) -> Self {
        Self {
            client,
            api_base: api_base.into(),
            proxies: NativeProxies::new(),
            sandboxes: RwLock::new(std::collections::HashMap::new()),
            handles: RwLock::new(std::collections::HashMap::new()),
            state_root: std::env::temp_dir().join("astral-warp-state"),
        }
    }

    /// set `state_root` so restarts resume devices.
    pub fn with_state_root(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.state_root = dir.into();
        self
    }

    pub async fn ids(&self) -> Vec<String> {
        self.sandboxes.read().await.keys().cloned().collect()
    }

    pub async fn addr(&self, id: &str) -> Option<String> {
        self.proxies.inner.read().await.get(id).cloned()
    }

    pub async fn is_alive(&self, id: &str) -> bool {
        self.sandboxes
            .read()
            .await
            .get(id)
            .map(|s| s.alive())
            .unwrap_or(false)
    }

    pub async fn ensure(
        &self,
        id: &str,
        listen: std::net::SocketAddr,
    ) -> Result<String, NativeWarpError> {
        if let Some(addr) = self.addr(id).await {
            // rebuild if session died (masque sessions re-established on death).
            let alive = self
                .sandboxes
                .read()
                .await
                .get(id)
                .map(|s| s.alive())
                .unwrap_or(false);
            if alive {
                return Ok(addr);
            }
            self.remove(id).await;
        }
        let state_dir = self.state_root.join(id);
        let sandbox = Arc::new(
            EgressSandbox::open(
                id.to_string(),
                &self.client,
                &self.api_base,
                Some(&state_dir),
            )
            .await?,
        );
        let (bound, handle) = sandbox.clone().serve_connect_proxy(listen).await?;
        let bound = bound.to_string();
        self.sandboxes.write().await.insert(id.to_string(), sandbox);
        self.proxies
            .inner
            .write()
            .await
            .insert(id.to_string(), bound.clone());
        self.handles.write().await.insert(id.to_string(), handle);
        Ok(bound)
    }

    pub async fn probe(&self, id: &str) -> Result<(String, String, bool), NativeWarpError> {
        let sandbox = self
            .sandboxes
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| {
                NativeWarpError::WireGuard(WireGuardError::Api(format!("sandbox not found: {id}")))
            })?;
        let info = sandbox.exit_info().await?;
        Ok((info.ip, info.colo, info.warp))
    }

    /// teardown + delete persisted registration for fresh re-register.
    pub async fn remove(&self, id: &str) {
        if let Some(handle) = self.handles.write().await.remove(id) {
            handle.abort();
        }
        if let Some(sandbox) = self.sandboxes.write().await.remove(id) {
            sandbox.stop();
        }
        self.proxies.inner.write().await.remove(id);
        let _ = std::fs::remove_dir_all(self.state_root.join(id));
    }

    /// register replacement first, swap after; keeps working device if reg rate-limited (429).
    pub async fn rotate(
        &self,
        id: &str,
        listen: std::net::SocketAddr,
    ) -> Result<String, NativeWarpError> {
        let dir = self.state_root.join(id);
        // forget the saved device so `open` registers a fresh one (new exit ip).
        let _ = std::fs::remove_dir_all(&dir);
        let new_sandbox =
            EgressSandbox::open(id.to_string(), &self.client, &self.api_base, Some(&dir)).await?;
        if let Some(handle) = self.handles.write().await.remove(id) {
            handle.abort();
        }
        if let Some(old) = self.sandboxes.write().await.remove(id) {
            old.stop();
        }
        self.proxies.inner.write().await.remove(id);
        let sandbox = Arc::new(new_sandbox);
        let (bound, handle) = sandbox.clone().serve_connect_proxy(listen).await?;
        let bound = bound.to_string();
        self.sandboxes.write().await.insert(id.to_string(), sandbox);
        self.proxies
            .inner
            .write()
            .await
            .insert(id.to_string(), bound.clone());
        self.handles.write().await.insert(id.to_string(), handle);
        Ok(bound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn registry_starts_empty() {
        let rt = NativeWarpRuntime::new().unwrap();
        assert!(rt.ids().await.is_empty());
        assert!(rt.addr("warp-1").await.is_none());
    }

    /// live: runtime serves proxy through warp.
    #[tokio::test]
    #[ignore = "registers a device and dials warp; set ASTRAL_WARP_LIVE=1"]
    async fn live_native_runtime_serves_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if !crate::registration::live_gate().await {
            return;
        }
        let rt = NativeWarpRuntime::new().unwrap();
        let bound = rt
            .ensure("warp-01", "127.0.0.1:0".parse().unwrap())
            .await
            .expect("ensure");
        let (_ip, _colo, warp) = rt.probe("warp-01").await.expect("probe");
        assert!(warp, "native sandbox not on warp");
        let mut stream = tokio::net::TcpStream::connect(&bound).await.unwrap();
        stream
            .write_all(b"CONNECT www.cloudflare.com:80 HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut head = [0u8; 39];
        stream.read_exact(&mut head).await.unwrap();
        assert!(String::from_utf8_lossy(&head).contains("200"));
        stream
            .write_all(b"GET /cdn-cgi/trace HTTP/1.1\r\nHost: www.cloudflare.com\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut body = Vec::new();
        let _ = stream.read_to_end(&mut body).await;
        assert!(String::from_utf8_lossy(&body).contains("warp=on"));
        rt.remove("warp-01").await;
        assert!(rt.ids().await.is_empty());
    }
}
