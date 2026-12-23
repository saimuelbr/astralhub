//! one warp device + tunnel + stack per sandbox; masque gives distinct ipv6/exit per device.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use astral_egress::client::EgressClient;

use crate::masque_tunnel::MasqueTunnel;
use crate::netstack::{IpTransport, TunnelStack};
use crate::registration::{self, Registration};
use crate::wireguard::WireGuardError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    pub ip: String,
    pub colo: String,
    pub warp: bool,
}

pub struct EgressSandbox {
    pub id: String,
    registration: Registration,
    transport: IpTransport,
    stack: Arc<TunnelStack>,
}

impl EgressSandbox {
    /// register over masque, persist under `state_dir` to resume without re-registering.
    pub async fn open(
        id: impl Into<String>,
        client: &EgressClient,
        api_base: &str,
        state_dir: Option<&Path>,
    ) -> Result<Self, WireGuardError> {
        let tunnel = MasqueTunnel::open_or_resume(client, api_base, state_dir).await?;
        let registration = tunnel.registration().clone();
        let transport = IpTransport::Masque(Arc::new(tunnel));
        Ok(Self::from_parts(id, registration, transport))
    }

    fn from_parts(
        id: impl Into<String>,
        registration: Registration,
        transport: IpTransport,
    ) -> Self {
        let stack = Arc::new(TunnelStack::new(transport.clone()));
        // keep tunnel alive when idle so later requests don't 502.
        stack.spawn_driver();
        Self {
            id: id.into(),
            registration,
            transport,
            stack,
        }
    }

    pub fn stop(&self) {
        self.stack.stop();
    }

    pub fn alive(&self) -> bool {
        self.transport.alive()
    }

    pub fn registration(&self) -> &Registration {
        &self.registration
    }

    pub fn peer(&self) -> std::net::SocketAddr {
        self.transport.peer()
    }

    pub fn stack(&self) -> Arc<TunnelStack> {
        Arc::clone(&self.stack)
    }

    /// serve http connect proxy via this sandbox.
    pub async fn serve_connect_proxy(
        self: std::sync::Arc<Self>,
        addr: std::net::SocketAddr,
    ) -> std::io::Result<(std::net::SocketAddr, tokio::task::JoinHandle<()>)> {
        let io: Arc<dyn crate::frontend::IoBackend> =
            Arc::new(crate::netstack::TunnelIoBackend::new(self.stack()));
        crate::frontend::HttpConnectProxy::serve(addr, io).await
    }

    pub async fn get(&self, url: &str) -> Result<String, WireGuardError> {
        let (host, path) =
            split_url(url).ok_or_else(|| WireGuardError::Api(format!("unsupported url: {url}")))?;
        self.stack
            .http_get(&host, &path, Duration::from_secs(20))
            .await
            .map_err(|e| WireGuardError::Api(e.to_string()))
    }

    pub async fn exit_info(&self) -> Result<ExitInfo, WireGuardError> {
        let response = self.get("http://www.cloudflare.com/cdn-cgi/trace").await?;
        let body = response.split("\r\n\r\n").nth(1).unwrap_or_default();
        let mut ip = String::new();
        let mut colo = String::new();
        let mut warp = false;
        for line in body.lines() {
            if let Some(value) = line.strip_prefix("ip=") {
                ip = value.trim().to_string();
            } else if let Some(value) = line.strip_prefix("colo=") {
                colo = value.trim().to_string();
            } else if let Some(value) = line.strip_prefix("warp=") {
                warp = value.trim() == "on";
            }
        }
        if ip.is_empty() {
            return Err(WireGuardError::Api("trace returned no ip".to_string()));
        }
        Ok(ExitInfo { ip, colo, warp })
    }
}

fn split_url(url: &str) -> Option<(String, String)> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_string()),
    };
    let host = authority
        .split('@')
        .next_back()?
        .split(':')
        .next()?
        .to_string();
    if host.is_empty() {
        return None;
    }
    Some((host, path))
}

pub async fn open_many(
    ids: &[String],
    client: &EgressClient,
    api_base: &str,
) -> Vec<Result<EgressSandbox, WireGuardError>> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(EgressSandbox::open(id.clone(), client, api_base, None).await);
    }
    out
}

pub const DEFAULT_API_BASE: &str = registration::DEFAULT_API_BASE;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_splits_host_and_path() {
        assert_eq!(
            split_url("http://www.cloudflare.com/cdn-cgi/trace"),
            Some((
                "www.cloudflare.com".to_string(),
                "/cdn-cgi/trace".to_string()
            ))
        );
        assert_eq!(
            split_url("https://example.com"),
            Some(("example.com".to_string(), "/".to_string()))
        );
        assert_eq!(split_url("ftp://example.com"), None);
    }

    /// live: two sandboxes egress via own tunnels to warp.
    #[tokio::test]
    #[ignore = "registers two devices and dials warp; set ASTRAL_WARP_LIVE=1"]
    async fn live_two_sandboxes_egress_through_warp() {
        if !crate::registration::live_gate().await {
            return;
        }
        let client = crate::wireguard::direct_client().expect("client");
        let a = EgressSandbox::open("warp-01", &client, DEFAULT_API_BASE, None)
            .await
            .expect("sandbox a");
        let b = EgressSandbox::open("warp-02", &client, DEFAULT_API_BASE, None)
            .await
            .expect("sandbox b");
        let a_info = a.exit_info().await.expect("exit a");
        let b_info = b.exit_info().await.expect("exit b");
        assert!(a_info.warp, "sandbox a not on warp: {a_info:?}");
        assert!(b_info.warp, "sandbox b not on warp: {b_info:?}");
        assert!(!a_info.ip.is_empty() && !b_info.ip.is_empty());
    }

    /// live: native connect proxy serves http through warp.
    #[tokio::test]
    #[ignore = "registers a device and dials warp; set ASTRAL_WARP_LIVE=1"]
    async fn live_connect_proxy_serves_through_warp() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if !crate::registration::live_gate().await {
            return;
        }
        let client = crate::wireguard::direct_client().expect("client");
        let sandbox = Arc::new(
            EgressSandbox::open("warp-01", &client, DEFAULT_API_BASE, None)
                .await
                .expect("sandbox"),
        );
        let (addr, handle) = sandbox
            .clone()
            .serve_connect_proxy("127.0.0.1:0".parse().unwrap())
            .await
            .expect("proxy");
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                b"CONNECT www.cloudflare.com:80 HTTP/1.1\r\nHost: www.cloudflare.com\r\n\r\n",
            )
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
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("warp=on"), "expected warp=on: {text:.200}");
        handle.abort();
    }
}
