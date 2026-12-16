//! tcp/ip stack over a tunnel via `smoltcp`, no os interface.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as SInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv6Address};
use tokio::sync::Mutex;

use crate::masque_tunnel::MasqueTunnel;
use crate::wireguard::WireGuardTunnel;

/// `wireguard` or masque connect-ip; masque edge hands out device ipv6, distinct per device.
#[derive(Clone)]
pub enum IpTransport {
    WireGuard(Arc<WireGuardTunnel>),
    Masque(Arc<MasqueTunnel>),
}

impl IpTransport {
    fn mtu(&self) -> usize {
        match self {
            Self::WireGuard(t) => t.mtu(),
            Self::Masque(t) => t.mtu(),
        }
    }
    fn source_ip(&self) -> Ipv4Addr {
        match self {
            Self::WireGuard(t) => t.source_ip(),
            Self::Masque(t) => t.source_ip(),
        }
    }
    fn source_ip6(&self) -> Option<Ipv6Address> {
        match self {
            Self::WireGuard(t) => t.source_ip6(),
            Self::Masque(t) => t.source_ip6(),
        }
    }
    fn gateway6(&self) -> Option<Ipv6Address> {
        match self {
            Self::WireGuard(t) => t.gateway6(),
            Self::Masque(t) => t.gateway6(),
        }
    }
    pub fn peer(&self) -> std::net::SocketAddr {
        match self {
            Self::WireGuard(t) => t.peer(),
            Self::Masque(t) => t.peer(),
        }
    }
    async fn recv_ip(&self, timeout: Duration) -> Option<Vec<u8>> {
        match self {
            Self::WireGuard(t) => t.recv_ip(timeout).await.ok(),
            Self::Masque(t) => t.recv_ip(timeout).await.ok(),
        }
    }
    async fn send_packet(&self, packet: &[u8]) {
        let _ = match self {
            Self::WireGuard(t) => t.send_packet(packet).await,
            Self::Masque(t) => t.send_packet(packet).await,
        };
    }
    async fn flush_queued(&self) {
        if let Self::WireGuard(t) = self {
            let _ = t.flush_queued().await;
        }
    }
    async fn keepalive(&self) {
        if let Self::WireGuard(t) = self {
            t.keepalive().await;
        }
    }
    async fn force_rehandshake(&self) {
        if let Self::WireGuard(t) = self {
            t.force_rehandshake().await;
        }
    }
    /// false once a session-backed transport died and needs rebuilding.
    pub fn alive(&self) -> bool {
        match self {
            Self::WireGuard(_) => true,
            Self::Masque(t) => t.alive(),
        }
    }
}

struct TunnelDevice {
    received: Option<Vec<u8>>,
    transmitted: Vec<Vec<u8>>,
    mtu: usize,
}

impl Device for TunnelDevice {
    type RxToken<'a> = TunnelRx;
    type TxToken<'a> = TunnelTx<'a>;

    fn receive(&mut self, _timestamp: SInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let packet = self.received.take()?;
        Some((
            TunnelRx(packet),
            TunnelTx {
                out: &mut self.transmitted,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: SInstant) -> Option<Self::TxToken<'_>> {
        Some(TunnelTx {
            out: &mut self.transmitted,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps
    }
}

struct TunnelRx(Vec<u8>);

impl RxToken for TunnelRx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct TunnelTx<'a> {
    out: &'a mut Vec<Vec<u8>>,
}

impl TxToken for TunnelTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buffer = vec![0u8; len];
        let result = f(&mut buffer);
        self.out.push(buffer);
        result
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("tunnel: {0}")]
    Tunnel(String),
    #[error("tcp: {0}")]
    Tcp(String),
    #[error("timed out")]
    Timeout,
}

pub struct TunnelStack {
    tunnel: IpTransport,
    iface: Mutex<TunnelIface>,
    driver: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    has_ipv6: bool,
}

struct TunnelIface {
    iface: Interface,
    device: TunnelDevice,
    sockets: SocketSet<'static>,
}

impl TunnelStack {
    /// build stack with default route via warp peer.
    pub fn new(tunnel: IpTransport) -> Self {
        let mut device = TunnelDevice {
            received: None,
            transmitted: Vec::new(),
            mtu: tunnel.mtu(),
        };
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = rand_seed();
        let mut iface = Interface::new(config, &mut device, SInstant::now());
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(
                IpAddress::Ipv4(Ipv4Address::from(tunnel.source_ip().octets())),
                32,
            ));
        });
        // warp endpoint is default gateway; ipv6 route gives distinct per-device egress ipv6.
        let gateway = Ipv4Address::from(peer_octets(tunnel.peer()));
        let _ = iface.routes_mut().add_default_ipv4_route(gateway);
        let has_ipv6 =
            if let (Some(source6), Some(gateway6)) = (tunnel.source_ip6(), tunnel.gateway6()) {
                iface.update_ip_addrs(|addrs| {
                    let _ = addrs.push(IpCidr::new(IpAddress::Ipv6(source6), 128));
                });
                let _ = iface.routes_mut().add_default_ipv6_route(gateway6);
                true
            } else {
                false
            };
        let sockets = SocketSet::new(Vec::new());
        Self {
            tunnel,
            iface: Mutex::new(TunnelIface {
                iface,
                device,
                sockets,
            }),
            driver: std::sync::Mutex::new(None),
            has_ipv6,
        }
    }

    /// driver is only task touching wire side; others use socket buffers under lock.
    pub fn spawn_driver(self: &Arc<Self>) {
        if self.driver.lock().unwrap().is_some() {
            return;
        }
        let me = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let mut last_keepalive = tokio::time::Instant::now();
            let mut last_rekey = tokio::time::Instant::now();
            loop {
                let packet = me.tunnel.recv_ip(Duration::from_millis(5)).await;
                let outgoing = {
                    let mut guard = me.iface.lock().await;
                    let TunnelIface {
                        iface,
                        device,
                        sockets,
                    } = &mut *guard;
                    device.received = packet;
                    iface.poll(SInstant::now(), device, sockets);
                    std::mem::take(&mut device.transmitted)
                };
                for packet in outgoing {
                    let _ = me.tunnel.send_packet(&packet).await;
                }
                // drain queued data after rehandshake so held `syn` sends on new session.
                let _ = me.tunnel.flush_queued().await;
                // keepalive ~15s, rekey ~60s; `noise::Tunn` runs no timers, session rejected ~2min.
                if last_keepalive.elapsed() >= Duration::from_secs(15) {
                    me.tunnel.keepalive().await;
                    last_keepalive = tokio::time::Instant::now();
                }
                if last_rekey.elapsed() >= Duration::from_secs(60) {
                    me.tunnel.force_rehandshake().await;
                    last_rekey = tokio::time::Instant::now();
                }
            }
        });
        *self.driver.lock().unwrap() = Some(handle);
    }

    pub fn stop(&self) {
        if let Some(handle) = self.driver.lock().unwrap().take() {
            handle.abort();
        }
    }

    pub async fn tcp_connect(&self, dst: IpAddress, port: u16) -> Result<SocketHandle, NetError> {
        let mut guard = self.iface.lock().await;
        let rx = tcp::SocketBuffer::new(vec![0u8; 64 * 1024]);
        let tx = tcp::SocketBuffer::new(vec![0u8; 64 * 1024]);
        let mut socket = tcp::Socket::new(rx, tx);
        let local_port = 40000 + (rand_seed() % 1024) as u16;
        let cx = guard.iface.context();
        socket
            .connect(cx, IpEndpoint::new(dst, port), local_port)
            .map_err(|e| NetError::Tcp(e.to_string()))?;
        let handle = guard.sockets.add(socket);
        drop(guard);
        Ok(handle)
    }

    /// try candidates in order (ipv6 first).
    pub async fn connect_any(
        &self,
        candidates: &[IpAddress],
        port: u16,
    ) -> Result<SocketHandle, NetError> {
        let mut last = NetError::Tcp("no candidate address".to_string());
        for ip in candidates {
            let handle = match self.tcp_connect(*ip, port).await {
                Ok(handle) => handle,
                Err(error) => {
                    tracing::warn!(?ip, port, %error, "connect_any: tcp_connect failed");
                    last = error;
                    continue;
                }
            };
            match self
                .tcp_wait_established_timeout(handle, Duration::from_secs(6))
                .await
            {
                Ok(()) => {
                    tracing::warn!(?ip, port, "connect_any: established");
                    return Ok(handle);
                }
                Err(error) => {
                    tracing::warn!(?ip, port, %error, "connect_any: wait failed");
                    self.close(handle).await;
                    last = error;
                }
            }
        }
        Err(last)
    }

    pub async fn tcp_wait_established(&self, handle: SocketHandle) -> Result<(), NetError> {
        self.tcp_wait_established_timeout(handle, Duration::from_secs(15))
            .await
    }

    pub async fn tcp_wait_established_timeout(
        &self,
        handle: SocketHandle,
        timeout: Duration,
    ) -> Result<(), NetError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let established = {
                let mut guard = self.iface.lock().await;
                let socket = guard.sockets.get_mut::<tcp::Socket>(handle);
                if socket.may_send() {
                    true
                } else if !socket.is_open() {
                    return Err(NetError::Tcp("connection closed".to_string()));
                } else {
                    false
                }
            };
            if established {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(NetError::Timeout);
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    pub async fn tcp_send(&self, handle: SocketHandle, data: &[u8]) -> Result<(), NetError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let mut written = 0;
        while written < data.len() {
            {
                let mut guard = self.iface.lock().await;
                let socket = guard.sockets.get_mut::<tcp::Socket>(handle);
                if socket.can_send() {
                    written += socket
                        .send_slice(&data[written..])
                        .map_err(|e| NetError::Tcp(e.to_string()))?;
                } else if !socket.is_open() {
                    return Err(NetError::Tcp("connection closed".to_string()));
                }
            }
            if written >= data.len() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(NetError::Timeout);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Ok(())
    }

    pub async fn tcp_recv(
        &self,
        handle: SocketHandle,
        timeout: Duration,
    ) -> Result<Vec<u8>, NetError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut out = Vec::new();
        loop {
            let (data, done) = {
                let mut guard = self.iface.lock().await;
                let socket = guard.sockets.get_mut::<tcp::Socket>(handle);
                if socket.can_recv() {
                    let mut chunk = Vec::new();
                    socket
                        .recv(|d| {
                            chunk.extend_from_slice(d);
                            (d.len(), ())
                        })
                        .map_err(|e| NetError::Tcp(e.to_string()))?;
                    (chunk, false)
                } else {
                    (Vec::new(), !socket.may_recv())
                }
            };
            if !data.is_empty() {
                out.extend_from_slice(&data);
                return Ok(out);
            }
            if done {
                if out.is_empty() {
                    return Err(NetError::Tcp("connection finished".to_string()));
                }
                return Ok(out);
            }
            if tokio::time::Instant::now() >= deadline {
                if out.is_empty() {
                    return Err(NetError::Timeout);
                }
                return Ok(out);
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// `Ok(None)` = nothing yet, `Err` = closed.
    pub async fn tcp_recv_soft(
        &self,
        handle: SocketHandle,
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>, NetError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let (data, done) = {
                let mut guard = self.iface.lock().await;
                let socket = guard.sockets.get_mut::<tcp::Socket>(handle);
                if socket.can_recv() {
                    let mut chunk = Vec::new();
                    socket
                        .recv(|d| {
                            chunk.extend_from_slice(d);
                            (d.len(), ())
                        })
                        .map_err(|e| NetError::Tcp(e.to_string()))?;
                    (Some(chunk), false)
                } else {
                    (None, !socket.may_recv())
                }
            };
            if let Some(chunk) = data {
                return Ok(Some(chunk));
            }
            if done {
                return Err(NetError::Tcp("connection closed".to_string()));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// drop socket to avoid handle leak.
    pub async fn close(&self, handle: SocketHandle) {
        let mut guard = self.iface.lock().await;
        let _ = guard.sockets.remove(handle);
    }

    /// resolve aaaa inside the tunnel; the host resolver may return only a records.
    pub async fn resolve_aaaa(&self, host: &str, timeout: Duration) -> Option<Ipv6Address> {
        if !self.has_ipv6 {
            return None;
        }
        let src = {
            let guard = self.iface.lock().await;
            guard.iface.ipv6_addr()?
        };
        let resolver: Ipv6Address = "2606:4700:4700::1111".parse().ok()?;
        let id = (rand_seed() & 0xffff) as u16;
        let query = dns_aaaa_query(id, host);
        let local_port = 40000 + (rand_seed() % 1024) as u16;

        let handle = {
            let mut guard = self.iface.lock().await;
            let mut socket = udp::Socket::new(
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 8], vec![0u8; 2048]),
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 8], vec![0u8; 2048]),
            );
            socket.bind((IpAddress::Ipv6(src), local_port)).ok()?;
            let handle = guard.sockets.add(socket);
            {
                let s = guard.sockets.get_mut::<udp::Socket>(handle);
                s.send_slice(&query, IpEndpoint::new(IpAddress::Ipv6(resolver), 53))
                    .ok()?;
            }
            handle
        };

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let mut guard = self.iface.lock().await;
                let socket = guard.sockets.get_mut::<udp::Socket>(handle);
                if socket.can_recv() {
                    let mut buf = [0u8; 2048];
                    if let Ok((n, _meta)) = socket.recv_slice(&mut buf) {
                        let _ = guard.sockets.remove(handle);
                        return parse_dns_aaaa(&buf[..n]);
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                let mut guard = self.iface.lock().await;
                let _ = guard.sockets.remove(handle);
                return None;
            }
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    }

    pub async fn http_get(
        &self,
        host: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<String, NetError> {
        let tunnel_aaaa = self
            .resolve_aaaa(host, Duration::from_secs(3))
            .await
            .map(IpAddress::Ipv6);
        let candidates = resolve_candidates(host, self.has_ipv6, tunnel_aaaa).await?;
        let handle = self.connect_any(&candidates, 80).await?;
        let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        self.tcp_send(handle, request.as_bytes()).await?;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut body = Vec::new();
        loop {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() {
                break;
            }
            match self.tcp_recv(handle, remain).await {
                Ok(chunk) => {
                    body.extend_from_slice(&chunk);
                    if body.len() > 4 && body.windows(4).any(|w| w == b"\r\n\r\n") {
                        // headers seen; one more read, then close.
                        if let Ok(more) = self.tcp_recv(handle, Duration::from_secs(2)).await {
                            body.extend_from_slice(&more);
                        }
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        Ok(String::from_utf8_lossy(&body).to_string())
    }
}

/// prefer tunnel-resolved aaaa over host resolver; ensures unique ipv6 egress.
async fn resolve_candidates(
    host: &str,
    has_ipv6: bool,
    tunnel_dns: Option<IpAddress>,
) -> Result<Vec<IpAddress>, NetError> {
    use std::net::ToSocketAddrs;
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![match ip {
            std::net::IpAddr::V4(v4) => IpAddress::Ipv4(Ipv4Address::from(v4.octets())),
            std::net::IpAddr::V6(v6) => IpAddress::Ipv6(Ipv6Address::from(v6.octets())),
        }]);
    }
    let addrs = format!("{host}:443")
        .to_socket_addrs()
        .map_err(|e| NetError::Tcp(e.to_string()))?
        .collect::<Vec<_>>();
    let mut out = Vec::new();
    if has_ipv6 {
        // `aaaa` first, then os resolver v6.
        if let Some(IpAddress::Ipv6(aaaa)) = tunnel_dns {
            out.push(IpAddress::Ipv6(aaaa));
        }
        for addr in &addrs {
            if let std::net::IpAddr::V6(v6) = addr.ip() {
                let candidate = IpAddress::Ipv6(Ipv6Address::from(v6.octets()));
                if !out.contains(&candidate) {
                    out.push(candidate);
                }
            }
        }
    }
    for addr in &addrs {
        if let std::net::IpAddr::V4(v4) = addr.ip() {
            out.push(IpAddress::Ipv4(Ipv4Address::from(v4.octets())));
        }
    }
    if out.is_empty() {
        Err(NetError::Tcp("no usable address for host".to_string()))
    } else {
        Ok(out)
    }
}

fn dns_aaaa_query(id: u16, name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes()); // standard query, recursion desired
    out.extend_from_slice(&1u16.to_be_bytes()); // qdcount
    out.extend_from_slice(&0u16.to_be_bytes()); // ancount
    out.extend_from_slice(&0u16.to_be_bytes()); // nscount
    out.extend_from_slice(&0u16.to_be_bytes()); // arcount
    for label in name.split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&28u16.to_be_bytes()); // type aaaa
    out.extend_from_slice(&1u16.to_be_bytes()); // class in
    out
}

fn parse_dns_aaaa(response: &[u8]) -> Option<Ipv6Address> {
    if response.len() < 12 {
        return None;
    }
    let qd = u16::from_be_bytes([response[4], response[5]]) as usize;
    let an = u16::from_be_bytes([response[6], response[7]]) as usize;
    if an == 0 {
        return None;
    }
    let mut pos = 12;
    for _ in 0..qd {
        loop {
            let len = *response.get(pos)? as usize;
            pos += 1;
            if len == 0 {
                break;
            }
            if len & 0xc0 == 0xc0 {
                pos += 1;
                break;
            }
            pos += len;
        }
        pos += 4; // qtype + qclass
    }
    for _ in 0..an {
        // name (possibly a compression pointer)
        loop {
            let len = *response.get(pos)? as usize;
            pos += 1;
            if len == 0 {
                break;
            }
            if len & 0xc0 == 0xc0 {
                pos += 1;
                break;
            }
            pos += len;
        }
        let rtype = u16::from_be_bytes([*response.get(pos)?, *response.get(pos + 1)?]);
        let rdlen = u16::from_be_bytes([*response.get(pos + 8)?, *response.get(pos + 9)?]) as usize;
        pos += 10;
        if rtype == 28 && rdlen == 16 {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(response.get(pos..pos + 16)?);
            return Some(Ipv6Address::from(octets));
        }
        pos += rdlen;
    }
    None
}

fn peer_octets(peer: std::net::SocketAddr) -> [u8; 4] {
    match peer.ip() {
        std::net::IpAddr::V4(v4) => v4.octets(),
        std::net::IpAddr::V6(v6) => {
            let octets = v6.octets();
            [octets[12], octets[13], octets[14], octets[15]]
        }
    }
}

fn rand_seed() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x5eed)
}

/// `IoBackend` over tunnel instead of host.
pub struct TunnelIoBackend {
    stack: Arc<TunnelStack>,
}

impl TunnelIoBackend {
    pub fn new(stack: Arc<TunnelStack>) -> Self {
        Self { stack }
    }

    /// duplex over tunnel; try aaaa first, then a records.
    pub async fn tcp(&self, host: &str, port: u16) -> Result<tokio::io::DuplexStream, NetError> {
        let tunnel_aaaa = self
            .stack
            .resolve_aaaa(host, Duration::from_secs(3))
            .await
            .map(IpAddress::Ipv6);
        let candidates = resolve_candidates(host, self.stack.has_ipv6, tunnel_aaaa).await?;
        let handle = self.stack.connect_any(&candidates, port).await?;
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let stack = Arc::clone(&self.stack);
        tokio::spawn(async move {
            pump(stack, handle, &mut server).await;
        });
        Ok(client)
    }
}

async fn pump(stack: Arc<TunnelStack>, handle: SocketHandle, server: &mut tokio::io::DuplexStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = vec![0u8; 8192];
    loop {
        tokio::select! {
            read = server.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stack.tcp_send(handle, &buf[..n]).await.is_err() {
                        break;
                    }
                }
            },
            recv = stack.tcp_recv_soft(handle, Duration::from_millis(5)) => match recv {
                Ok(Some(data)) => {
                    if server.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(_) => break,
            },
        }
    }
    stack.close(handle).await;
}

impl crate::frontend::IoBackend for TunnelIoBackend {
    fn tcp_connect<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> crate::frontend::IoFuture<'a, crate::frontend::BoxStream> {
        Box::pin(async move {
            let stream = self.tcp(host, port).await.map_err(std::io::Error::other)?;
            Ok(Box::new(stream) as crate::frontend::BoxStream)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_octets_extracts_ipv4() {
        let addr: std::net::SocketAddr = "162.159.192.9:2408".parse().unwrap();
        assert_eq!(peer_octets(addr), [162, 159, 192, 9]);
    }

    #[test]
    fn parse_dns_aaaa_reads_first_record() {
        // header (id, flags, qd=1, an=1), question for x, then aaaa answer.
        let mut msg = vec![
            0x12, 0x34, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0, // header
            1, b'x', 0, 0, 28, 0, 1, // question: x aaaa in
        ];
        // answer: name pointer, type aaaa, class in, ttl, rdlen 16, address
        msg.extend_from_slice(&[0xc0, 0x0c, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
        msg.extend_from_slice(&[
            0x26, 0x06, 0x47, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0x68, 0x12, 0xb4, 0x2a,
        ]);
        let aaaa = parse_dns_aaaa(&msg).expect("aaaa");
        assert_eq!(aaaa, "2606:4700::6812:b42a".parse::<Ipv6Address>().unwrap());
        // a response with no answers returns none.
        assert!(parse_dns_aaaa(&msg[..12]).is_none());
    }

    #[test]
    fn dns_aaaa_query_has_type_28() {
        let q = dns_aaaa_query(7, "cloudflare.com");
        assert_eq!(&q[..2], &7u16.to_be_bytes());
        // qtype sits after name + zero byte.
        let name_end = q.iter().skip(12).position(|b| *b == 0).unwrap() + 12;
        assert_eq!(&q[name_end + 1..name_end + 3], &28u16.to_be_bytes());
    }
}
