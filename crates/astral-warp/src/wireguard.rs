//! wireguard over udp via `boringtun`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use astral_core::config::EgressRoute;
use astral_egress::client::{EgressClient, EgressRequest};
use http::Method;
use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::sync::Mutex;

use crate::packet::{build_udp, parse_udp, UdpPacket};
use crate::registration::{Registration, TunnelKey};

const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);
const DNS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

#[derive(Debug, thiserror::Error)]
pub enum WireGuardError {
    #[error("socket: {0}")]
    Io(String),
    #[error("handshake did not complete")]
    Handshake,
    #[error("no reply from the tunnel")]
    NoReply,
    #[error("packet build failed")]
    Packet,
    #[error("api: {0}")]
    Api(String),
}

pub struct WireGuardTunnel {
    tunnel: Mutex<boringtun::noise::Tunn>,
    socket: UdpSocket,
    peer: SocketAddr,
    source_ip: Ipv4Addr,
    source_ip6: Option<smoltcp::wire::Ipv6Address>,
    gateway6: Option<smoltcp::wire::Ipv6Address>,
    mtu: usize,
}

impl WireGuardTunnel {
    pub async fn register_and_connect(
        client: &EgressClient,
        api_base: &str,
    ) -> Result<(Self, Registration), WireGuardError> {
        let key = TunnelKey::generate();
        let payload = crate::registration::registration_payload(
            &key,
            &crate::registration::DeviceInfo::for_platform(),
            &crate::registration::now_rfc3339(),
        );
        let reg = crate::registration::register(client, api_base, &payload)
            .await
            .map_err(|e| WireGuardError::Api(e.to_string()))?;
        let tunnel = Self::connect(&key, &reg).await?;
        Ok((tunnel, reg))
    }

    pub async fn connect(key: &TunnelKey, reg: &Registration) -> Result<Self, WireGuardError> {
        let peer_ip = pick_endpoint(reg)
            .ok_or_else(|| WireGuardError::Io("no usable endpoint".to_string()))?;
        let port = reg.ports.first().copied().unwrap_or(2408);
        let peer = SocketAddr::new(peer_ip, port);
        let bind: SocketAddr = if peer.is_ipv4() {
            "0.0.0.0:0".parse().unwrap()
        } else {
            "[::]:0".parse().unwrap()
        };
        let socket = UdpSocket::bind(bind)
            .await
            .map_err(|e| WireGuardError::Io(e.to_string()))?;
        socket
            .connect(peer)
            .await
            .map_err(|e| WireGuardError::Io(e.to_string()))?;

        let peer_public = decode_peer_key(&reg.peer_public_key)?;
        let static_secret = boringtun::x25519::StaticSecret::from(key.secret_bytes());
        let tunn = boringtun::noise::Tunn::new(static_secret, peer_public, None, Some(25), 0, None);
        let source_ip = reg
            .interface_v4
            .split('/')
            .next()
            .and_then(|ip| ip.parse().ok())
            .unwrap_or(Ipv4Addr::new(172, 16, 0, 2));
        let source_ip6 = reg
            .interface_v6
            .split('/')
            .next()
            .filter(|ip| !ip.is_empty())
            .and_then(|ip| ip.parse::<std::net::Ipv6Addr>().ok())
            .map(|ip| smoltcp::wire::Ipv6Address::from(ip.octets()));
        let gateway6 = source_ip6;

        let tunnel = Self {
            tunnel: Mutex::new(tunn),
            socket,
            peer,
            source_ip,
            source_ip6,
            gateway6,
            mtu: 1420,
        };
        tunnel.handshake().await?;
        Ok(tunnel)
    }

    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    pub fn source_ip(&self) -> Ipv4Addr {
        self.source_ip
    }

    pub fn source_ip6(&self) -> Option<smoltcp::wire::Ipv6Address> {
        self.source_ip6
    }

    pub fn gateway6(&self) -> Option<smoltcp::wire::Ipv6Address> {
        self.gateway6
    }

    pub fn mtu(&self) -> usize {
        self.mtu
    }

    /// handshake loop bounded by `HANDSHAKE_TIMEOUT`.
    async fn handshake(&self) -> Result<(), WireGuardError> {
        let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
        let mut buf = vec![0u8; 2048];
        let mut scratch = vec![0u8; 2048];

        loop {
            let initiation = {
                let mut tunn = self.tunnel.lock().await;
                match tunn.format_handshake_initiation(&mut buf, false) {
                    boringtun::noise::TunnResult::WriteToNetwork(packet) => packet.to_vec(),
                    _ => Vec::new(),
                }
            };
            if !initiation.is_empty() {
                self.socket
                    .send(&initiation)
                    .await
                    .map_err(|e| WireGuardError::Io(e.to_string()))?;
            }

            let wait = tokio::time::timeout_at(deadline, self.recv_datagram(&mut scratch));
            match wait.await {
                Ok(Ok(datagram)) => {
                    let mut tunn = self.tunnel.lock().await;
                    match tunn.decapsulate(Some(self.peer.ip()), &datagram, &mut buf) {
                        boringtun::noise::TunnResult::WriteToNetwork(reply) => {
                            let reply = reply.to_vec();
                            drop(tunn);
                            self.socket
                                .send(&reply)
                                .await
                                .map_err(|e| WireGuardError::Io(e.to_string()))?;
                        }
                        boringtun::noise::TunnResult::Done => {}
                        _ => continue,
                    }
                    if self.session_ready().await {
                        return Ok(());
                    }
                }
                Ok(Err(_)) => continue,
                Err(_) => return Err(WireGuardError::Handshake),
            }
        }
    }

    async fn session_ready(&self) -> bool {
        // empty encapsulate succeeds only with session; also flushes pending handshake response.
        let mut out = vec![0u8; 2048];
        let mut tunn = self.tunnel.lock().await;
        match tunn.encapsulate(&[], &mut out) {
            boringtun::noise::TunnResult::WriteToNetwork(packet) => {
                let packet = packet.to_vec();
                drop(tunn);
                let _ = self.socket.send(&packet).await;
                true
            }
            boringtun::noise::TunnResult::Done => true,
            _ => false,
        }
    }

    /// flush packets queued while handshaking (e.g. held `syn`) after session re-established.
    pub async fn flush_queued(&self) -> Result<(), WireGuardError> {
        let mut out = vec![0u8; 2048];
        let mut tunn = self.tunnel.lock().await;
        while let boringtun::noise::TunnResult::WriteToNetwork(packet) =
            tunn.decapsulate(None, &[], &mut out)
        {
            let p = packet.to_vec();
            drop(tunn);
            let _ = self.socket.send(&p).await;
            tunn = self.tunnel.lock().await;
        }
        Ok(())
    }

    /// flush pending handshake/keepalive; driver calls continuously to avoid idle timeout/502.
    pub async fn keepalive(&self) {
        let _ = self.session_ready().await;
    }

    /// rekey; `noise::Tunn` has no timers, session rejected after ~2 min without this.
    pub async fn force_rehandshake(&self) {
        let mut out = vec![0u8; 2048];
        let to_network = {
            let mut tunn = self.tunnel.lock().await;
            match tunn.format_handshake_initiation(&mut out, false) {
                boringtun::noise::TunnResult::WriteToNetwork(packet) => Some(packet.to_vec()),
                _ => None,
            }
        };
        if let Some(packet) = to_network {
            let _ = self.socket.send(&packet).await;
        }
    }

    async fn recv_datagram(&self, buf: &mut [u8]) -> Result<Vec<u8>, WireGuardError> {
        let n = self
            .socket
            .recv(buf)
            .await
            .map_err(|e| WireGuardError::Io(e.to_string()))?;
        Ok(buf[..n].to_vec())
    }

    pub async fn send_packet(&self, packet: &[u8]) -> Result<(), WireGuardError> {
        let mut out = vec![0u8; packet.len() + 64];
        let to_network = {
            let mut tunn = self.tunnel.lock().await;
            match tunn.encapsulate(packet, &mut out) {
                boringtun::noise::TunnResult::WriteToNetwork(data) => Some(data.to_vec()),
                _ => None,
            }
        };
        if let Some(data) = to_network {
            self.socket
                .send(&data)
                .await
                .map_err(|e| WireGuardError::Io(e.to_string()))?;
        }
        Ok(())
    }

    pub async fn send_udp(
        &self,
        dst: Ipv4Addr,
        port: u16,
        payload: &[u8],
    ) -> Result<(), WireGuardError> {
        let packet = build_udp(&UdpPacket {
            src_ip: self.source_ip.octets(),
            dst_ip: dst.octets(),
            src_port: 40000,
            dst_port: port,
            payload: payload.to_vec(),
        });
        self.send_packet(&packet).await
    }

    pub async fn recv_udp(
        &self,
        timeout: std::time::Duration,
    ) -> Result<UdpPacket, WireGuardError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut net = vec![0u8; 2048];
        let mut plain = vec![0u8; 2048];
        loop {
            let datagram =
                match tokio::time::timeout_at(deadline, self.recv_datagram(&mut net)).await {
                    Ok(Ok(datagram)) => datagram,
                    Ok(Err(error)) => return Err(error),
                    Err(_) => return Err(WireGuardError::NoReply),
                };
            let mut tunn = self.tunnel.lock().await;
            match tunn.decapsulate(Some(self.peer.ip()), &datagram, &mut plain) {
                boringtun::noise::TunnResult::WriteToTunnelV4(packet, _) => {
                    if let Some(udp) = parse_udp(packet) {
                        return Ok(udp);
                    }
                }
                boringtun::noise::TunnResult::WriteToNetwork(reply) => {
                    let reply = reply.to_vec();
                    drop(tunn);
                    let _ = self.socket.send(&reply).await;
                }
                boringtun::noise::TunnResult::Err(_) => {}
                _ => {}
            }
        }
    }

    pub async fn recv_ip(&self, timeout: std::time::Duration) -> Result<Vec<u8>, WireGuardError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut net = vec![0u8; 2048];
        let mut plain = vec![0u8; 2048];
        loop {
            let datagram =
                match tokio::time::timeout_at(deadline, self.recv_datagram(&mut net)).await {
                    Ok(Ok(datagram)) => datagram,
                    Ok(Err(error)) => return Err(error),
                    Err(_) => return Err(WireGuardError::NoReply),
                };
            let mut tunn = self.tunnel.lock().await;
            match tunn.decapsulate(Some(self.peer.ip()), &datagram, &mut plain) {
                boringtun::noise::TunnResult::WriteToTunnelV4(packet, _) => {
                    return Ok(packet.to_vec());
                }
                boringtun::noise::TunnResult::WriteToNetwork(reply) => {
                    let reply = reply.to_vec();
                    drop(tunn);
                    let _ = self.socket.send(&reply).await;
                }
                _ => {}
            }
        }
    }

    /// dns probe via tunnel (1.1.1.1) proves end-to-end traffic.
    pub async fn dns_probe(&self) -> Result<u16, WireGuardError> {
        let query = crate::packet::dns_query(0x1234, "cloudflare.com");
        self.send_udp(Ipv4Addr::new(1, 1, 1, 1), 53, &query).await?;
        let reply = self.recv_udp(DNS_TIMEOUT).await?;
        if reply.dst_port != 40000 || reply.payload.len() < 12 {
            return Err(WireGuardError::NoReply);
        }
        crate::packet::dns_answer_count(&reply.payload).ok_or(WireGuardError::NoReply)
    }
}

fn parse_endpoint_ip(value: &str) -> Option<IpAddr> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(rest) = value.strip_prefix('[') {
        let (host, _) = rest.split_once(']')?;
        return host.parse().ok();
    }
    if let Some((host, _port)) = value.rsplit_once(':') {
        if let Ok(ip) = host.parse() {
            return Some(ip);
        }
    }
    value.parse().ok()
}

fn pick_endpoint(reg: &Registration) -> Option<IpAddr> {
    if let Some(ip) = parse_endpoint_ip(&reg.endpoint_v4) {
        return Some(ip);
    }
    if let Some(ip) = parse_endpoint_ip(&reg.endpoint_v6) {
        return Some(ip);
    }
    // fall back to resolving the host (which may already carry a port).
    use std::net::ToSocketAddrs;
    let host = reg.endpoint_host.trim();
    let target = if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:2408")
    };
    target
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .map(|addr| addr.ip())
}

fn decode_peer_key(base64_key: &str) -> Result<boringtun::x25519::PublicKey, WireGuardError> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_key.trim())
        .map_err(|_| WireGuardError::Handshake)?;
    let array: [u8; 32] = bytes.try_into().map_err(|_| WireGuardError::Handshake)?;
    Ok(boringtun::x25519::PublicKey::from(array))
}

pub async fn trace(
    client: &EgressClient,
    warp_id: Option<String>,
) -> Result<(String, String, bool), WireGuardError> {
    let route = if warp_id.is_some() {
        EgressRoute::Warp
    } else {
        EgressRoute::Direct
    };
    let request = EgressRequest::new(Method::GET, "https://www.cloudflare.com/cdn-cgi/trace")
        .route(route, warp_id)
        .timeout(std::time::Duration::from_secs(15));
    let response = client
        .send(request)
        .await
        .map_err(|e| WireGuardError::Api(e.to_string()))?;
    use http_body_util::BodyExt;
    let body = response
        .body
        .collect()
        .await
        .map_err(|e| WireGuardError::Api(e.to_string()))?
        .to_bytes();
    let text = String::from_utf8_lossy(&body);
    let mut ip = String::new();
    let mut colo = String::new();
    let mut warp = false;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("ip=") {
            ip = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("colo=") {
            colo = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("warp=") {
            warp = value.trim() == "on";
        }
    }
    Ok((ip, colo, warp))
}

pub fn direct_client() -> Result<EgressClient, WireGuardError> {
    let hub = astral_core::config::HubConfig::default();
    EgressClient::from_hub(&hub).map_err(|e| WireGuardError::Api(e.to_string()))
}

/// debug copy with secrets redacted.
pub fn redact(value: &Value) -> Value {
    let mut copy = value.clone();
    if let Some(obj) = copy.as_object_mut() {
        for key in ["token", "key", "license", "private_key"] {
            if obj.contains_key(key) {
                obj.insert(key.to_string(), Value::String("<redacted>".to_string()));
            }
        }
    }
    copy
}

pub type SharedTunnel = Arc<WireGuardTunnel>;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_registration() -> Registration {
        Registration {
            id: "id".to_string(),
            token: "token".to_string(),
            account_id: "acct".to_string(),
            account_type: "free".to_string(),
            license: None,
            interface_v4: "172.16.0.2".to_string(),
            interface_v6: String::new(),
            peer_public_key: "bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo=".to_string(),
            endpoint_host: "engage.cloudflareclient.com".to_string(),
            endpoint_v4: "162.159.192.1".to_string(),
            endpoint_v6: String::new(),
            ports: vec![2408, 500, 1701, 4500],
            pkix_config: Default::default(),
        }
    }

    #[test]
    fn peer_key_decodes_from_base64() {
        assert!(decode_peer_key("bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo=").is_ok());
        assert!(decode_peer_key("not base64!!").is_err());
    }

    #[test]
    fn endpoint_prefers_v4() {
        let reg = sample_registration();
        assert_eq!(
            pick_endpoint(&reg),
            Some(IpAddr::V4(Ipv4Addr::new(162, 159, 192, 1)))
        );
    }

    #[test]
    fn endpoint_ip_strips_port_and_brackets() {
        assert_eq!(
            parse_endpoint_ip("162.159.192.9:0"),
            Some("162.159.192.9".parse().unwrap())
        );
        assert_eq!(
            parse_endpoint_ip("[2606:4700:d0::a29f:c002]:0"),
            Some("2606:4700:d0::a29f:c002".parse().unwrap())
        );
        assert_eq!(parse_endpoint_ip(""), None);
    }

    #[test]
    fn source_ip_parses_cidr() {
        let reg = sample_registration();
        let ip = reg
            .interface_v4
            .split('/')
            .next()
            .unwrap()
            .parse::<Ipv4Addr>()
            .unwrap();
        assert_eq!(ip, Ipv4Addr::new(172, 16, 0, 2));
    }

    #[test]
    fn redact_hides_secrets() {
        let value = serde_json::json!({ "token": "abc", "id": "keep" });
        let redacted = redact(&value);
        assert_eq!(redacted["token"], "<redacted>");
        assert_eq!(redacted["id"], "keep");
    }

    /// live: real tunnel + dns; creates device, opt-in only.
    #[tokio::test]
    #[ignore = "registers a device and dials the real warp edge; set ASTRAL_WARP_LIVE=1"]
    async fn live_wireguard_tunnel_carries_dns() {
        if !crate::registration::live_gate().await {
            return;
        }
        let client = direct_client().expect("client");
        let (tunnel, reg) =
            WireGuardTunnel::register_and_connect(&client, crate::registration::DEFAULT_API_BASE)
                .await
                .expect("connect");
        assert!(!reg.id.is_empty());
        assert_eq!(tunnel.peer().port(), 2408);
        let answers = tunnel.dns_probe().await.expect("dns through tunnel");
        assert!(
            answers >= 1,
            "expected at least one dns answer, got {answers}"
        );
    }

    /// live: http through warp, asserts exit is warp ip.
    #[tokio::test]
    #[ignore = "registers a device and does real http through warp; set ASTRAL_WARP_LIVE=1"]
    async fn live_tcp_over_tunnel_reaches_warp() {
        if !crate::registration::live_gate().await {
            return;
        }
        use std::sync::Arc;
        let client = direct_client().expect("client");
        let (tunnel, _reg) =
            WireGuardTunnel::register_and_connect(&client, crate::registration::DEFAULT_API_BASE)
                .await
                .expect("connect");
        let stack = crate::netstack::TunnelStack::new(crate::netstack::IpTransport::WireGuard(
            Arc::new(tunnel),
        ));
        let response = stack
            .http_get(
                "www.cloudflare.com",
                "/cdn-cgi/trace",
                std::time::Duration::from_secs(20),
            )
            .await
            .expect("http over tunnel");
        assert!(
            response.starts_with("HTTP/1."),
            "unexpected response: {response:.60}"
        );
        let body = response.split("\r\n\r\n").nth(1).unwrap_or_default();
        assert!(
            body.contains("warp=on"),
            "expected warp=on, body: {body:.200}"
        );
        assert!(
            body.contains("ip="),
            "expected an exit ip, body: {body:.200}"
        );
    }
}
