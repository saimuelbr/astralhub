//! shared egress core; no tun/netns/wintun/wfp knowledge.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use astral_core::config::EgressRoute;
use thiserror::Error;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn read<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("sandbox not found: {0}")]
    NotFound(String),
    #[error("sandbox unavailable: {0}")]
    Unavailable(String),
    #[error("two sandboxes share an exit ip: {a} and {b}")]
    SameIp { a: String, b: String },
    #[error("transport is closed")]
    TransportClosed,
}

pub type EngineResult<T> = Result<T, EngineError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TunnelProtocol {
    WireGuard,
    Masque,
}

impl TunnelProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WireGuard => "wireguard",
            Self::Masque => "masque",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolPreference {
    Auto,
    WireGuard,
    Masque,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frontend {
    HttpConnect,
    Socks5,
    UdpRelay,
}

/// object-safe tunnel; one per sandbox.
pub trait Transport: Send + Sync {
    fn send_ip<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, EngineResult<()>>;
    fn recv_ip<'a>(&'a self, buf: &'a mut [u8]) -> BoxFuture<'a, EngineResult<usize>>;
    fn mtu(&self) -> usize;
    fn protocol(&self) -> TunnelProtocol;
}

/// test transport; records sent, replays queued.
pub struct FakeTransport {
    pub sent: Mutex<Vec<Vec<u8>>>,
    inbox: Mutex<VecDeque<Vec<u8>>>,
    mtu: usize,
    protocol: TunnelProtocol,
}

impl FakeTransport {
    pub fn new(protocol: TunnelProtocol) -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            inbox: Mutex::new(VecDeque::new()),
            mtu: 1280,
            protocol,
        }
    }

    pub fn queue(&self, packet: impl Into<Vec<u8>>) {
        lock(&self.inbox).push_back(packet.into());
    }

    pub fn sent(&self) -> Vec<Vec<u8>> {
        lock(&self.sent).clone()
    }
}

impl Transport for FakeTransport {
    fn send_ip<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, EngineResult<()>> {
        lock(&self.sent).push(packet.to_vec());
        Box::pin(async move { Ok(()) })
    }

    fn recv_ip<'a>(&'a self, buf: &'a mut [u8]) -> BoxFuture<'a, EngineResult<usize>> {
        let next = lock(&self.inbox).pop_front();
        Box::pin(async move {
            match next {
                Some(packet) => {
                    let n = packet.len().min(buf.len());
                    buf[..n].copy_from_slice(&packet[..n]);
                    Ok(n)
                }
                None => Err(EngineError::TransportClosed),
            }
        })
    }

    fn mtu(&self) -> usize {
        self.mtu
    }

    fn protocol(&self) -> TunnelProtocol {
        self.protocol
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxState {
    Connecting,
    Healthy,
    Degraded,
    Failed,
}

#[derive(Debug, Clone)]
pub struct ExitIp {
    pub ip: String,
    pub colo: String,
    pub warp: bool,
    pub checked_at: Instant,
}

pub struct HealthTracker {
    state: SandboxState,
    failures: u32,
    fail_threshold: u32,
    retired_ttl: Duration,
    retired: Vec<(Instant, String)>,
    last: Option<ExitIp>,
}

impl HealthTracker {
    pub fn new(fail_threshold: u32, retired_ttl: Duration) -> Self {
        Self {
            state: SandboxState::Connecting,
            failures: 0,
            fail_threshold: fail_threshold.max(1),
            retired_ttl,
            retired: Vec::new(),
            last: None,
        }
    }

    pub fn state(&self) -> SandboxState {
        self.state
    }

    pub fn is_available(&self) -> bool {
        matches!(self.state, SandboxState::Healthy | SandboxState::Degraded)
    }

    pub fn last(&self) -> Option<&ExitIp> {
        self.last.as_ref()
    }

    pub fn record_success(&mut self, ip: String, colo: String, warp: bool) {
        self.state = SandboxState::Healthy;
        self.failures = 0;
        self.last = Some(ExitIp {
            ip,
            colo,
            warp,
            checked_at: Instant::now(),
        });
    }

    pub fn record_failure(&mut self) {
        self.failures = self.failures.saturating_add(1);
        self.state = if self.failures >= self.fail_threshold {
            SandboxState::Failed
        } else {
            SandboxState::Degraded
        };
    }

    pub fn reset(&mut self) {
        self.state = SandboxState::Connecting;
        self.failures = 0;
    }

    /// retire an exit ip so it is not reused within the ttl.
    pub fn retire(&mut self, ip: &str) {
        if ip.is_empty() {
            return;
        }
        self.purge();
        if !self.retired.iter().any(|(_, seen)| seen == ip) {
            self.retired.push((Instant::now(), ip.to_string()));
        }
    }

    pub fn is_retired(&mut self, ip: &str) -> bool {
        self.purge();
        self.retired.iter().any(|(_, seen)| seen == ip)
    }

    fn purge(&mut self) {
        let ttl = self.retired_ttl;
        self.retired.retain(|(at, _)| at.elapsed() < ttl);
    }
}

#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub id: String,
    pub protocol: ProtocolPreference,
    pub frontends: Vec<Frontend>,
    pub local_proxy: Option<String>,
}

impl SandboxSpec {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            protocol: ProtocolPreference::Auto,
            frontends: vec![Frontend::HttpConnect],
            local_proxy: None,
        }
    }
}

pub struct SandboxRuntime {
    pub spec: SandboxSpec,
    transport: RwLock<Arc<dyn Transport>>,
    health: Mutex<HealthTracker>,
}

impl SandboxRuntime {
    pub fn new(spec: SandboxSpec, transport: Arc<dyn Transport>) -> Self {
        Self {
            spec,
            transport: RwLock::new(transport),
            health: Mutex::new(HealthTracker::new(3, Duration::from_secs(6 * 60 * 60))),
        }
    }

    pub fn id(&self) -> &str {
        &self.spec.id
    }

    pub fn transport(&self) -> Arc<dyn Transport> {
        Arc::clone(&read(&self.transport))
    }

    pub fn state(&self) -> SandboxState {
        lock(&self.health).state()
    }

    pub fn is_available(&self) -> bool {
        lock(&self.health).is_available()
    }

    pub fn last_ip(&self) -> Option<ExitIp> {
        lock(&self.health).last().cloned()
    }

    pub fn record_probe(&self, ip: impl Into<String>, colo: impl Into<String>) {
        lock(&self.health).record_success(ip.into(), colo.into(), true);
    }

    pub fn fail(&self) {
        lock(&self.health).record_failure();
    }

    fn retire(&self, ip: &str) {
        lock(&self.health).retire(ip);
    }

    fn is_retired(&self, ip: &str) -> bool {
        lock(&self.health).is_retired(ip)
    }
}

pub struct SandboxRegistry {
    sandboxes: RwLock<BTreeMap<String, Arc<SandboxRuntime>>>,
    default_id: String,
}

impl SandboxRegistry {
    pub fn new(default_id: impl Into<String>) -> Self {
        Self {
            sandboxes: RwLock::new(BTreeMap::new()),
            default_id: default_id.into(),
        }
    }

    pub fn default_id(&self) -> &str {
        &self.default_id
    }

    pub fn insert(&self, spec: SandboxSpec, transport: Arc<dyn Transport>) {
        let runtime = Arc::new(SandboxRuntime::new(spec, transport));
        write(&self.sandboxes).insert(runtime.id().to_string(), runtime);
    }

    pub fn get(&self, id: &str) -> Option<Arc<SandboxRuntime>> {
        read(&self.sandboxes).get(id).cloned()
    }

    pub fn ids(&self) -> Vec<String> {
        read(&self.sandboxes).keys().cloned().collect()
    }

    pub fn available(&self) -> Vec<String> {
        read(&self.sandboxes)
            .values()
            .filter(|s| s.is_available())
            .map(|s| s.id().to_string())
            .collect()
    }

    pub fn record_probe(
        &self,
        id: &str,
        ip: impl Into<String>,
        colo: impl Into<String>,
    ) -> EngineResult<()> {
        let runtime = self
            .get(id)
            .ok_or_else(|| EngineError::NotFound(id.into()))?;
        runtime.record_probe(ip, colo);
        Ok(())
    }

    pub fn fail(&self, id: &str) -> EngineResult<()> {
        let runtime = self
            .get(id)
            .ok_or_else(|| EngineError::NotFound(id.into()))?;
        runtime.fail();
        Ok(())
    }

    /// swap transport, retire old ip, reset health; returns old ip.
    pub fn rotate(&self, id: &str, transport: Arc<dyn Transport>) -> EngineResult<Option<String>> {
        let runtime = self
            .get(id)
            .ok_or_else(|| EngineError::NotFound(id.into()))?;
        let old = runtime.last_ip().map(|p| p.ip);
        if let Some(ip) = &old {
            runtime.retire(ip);
        }
        *write(&runtime.transport) = transport;
        lock(&runtime.health).reset();
        Ok(old)
    }

    /// every sandbox must egress through a distinct public ip.
    pub fn verify_distinct(&self) -> EngineResult<Vec<(String, ExitIp)>> {
        let mut seen: HashMap<String, String> = HashMap::new();
        let mut out = Vec::new();
        for runtime in read(&self.sandboxes).values() {
            let Some(probe) = runtime.last_ip() else {
                continue;
            };
            if let Some(other) = seen.insert(probe.ip.clone(), runtime.id().to_string()) {
                return Err(EngineError::SameIp {
                    a: other,
                    b: runtime.id().to_string(),
                });
            }
            out.push((runtime.id().to_string(), probe));
        }
        Ok(out)
    }

    pub fn is_retired(&self, id: &str, ip: &str) -> bool {
        self.get(id).map(|r| r.is_retired(ip)).unwrap_or(false)
    }
}

#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub route: EgressRoute,
    pub warp_id: Option<String>,
    pub sticky: Option<String>,
}

impl RouteRequest {
    pub fn direct() -> Self {
        Self {
            route: EgressRoute::Direct,
            warp_id: None,
            sticky: None,
        }
    }

    pub fn warp(id: impl Into<String>) -> Self {
        Self {
            route: EgressRoute::Warp,
            warp_id: Some(id.into()),
            sticky: None,
        }
    }

    pub fn auto() -> Self {
        Self {
            route: EgressRoute::Auto,
            warp_id: None,
            sticky: None,
        }
    }

    pub fn sticky(mut self, key: impl Into<String>) -> Self {
        self.sticky = Some(key.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteTarget {
    Direct,
    Sandbox(String),
}

/// selects a sandbox for a request. never touches the caller's default socket.
pub struct RequestRouter {
    registry: Arc<SandboxRegistry>,
    fallback_direct: bool,
    sticky: Mutex<HashMap<String, String>>,
}

impl RequestRouter {
    pub fn new(registry: Arc<SandboxRegistry>, fallback_direct: bool) -> Self {
        Self {
            registry,
            fallback_direct,
            sticky: Mutex::new(HashMap::new()),
        }
    }

    pub fn select(&self, req: &RouteRequest) -> EngineResult<RouteTarget> {
        match req.route {
            EgressRoute::Direct => Ok(RouteTarget::Direct),
            EgressRoute::Warp => {
                let id = req
                    .warp_id
                    .clone()
                    .unwrap_or_else(|| self.registry.default_id().to_string());
                match self.registry.get(&id) {
                    Some(runtime) if runtime.is_available() => Ok(RouteTarget::Sandbox(id)),
                    _ => Err(EngineError::Unavailable(id)),
                }
            }
            EgressRoute::Auto => {
                if let Some(key) = &req.sticky {
                    if let Some(id) = lock(&self.sticky).get(key).cloned() {
                        if self
                            .registry
                            .get(&id)
                            .map(|r| r.is_available())
                            .unwrap_or(false)
                        {
                            return Ok(RouteTarget::Sandbox(id));
                        }
                    }
                }
                let picked = self.registry.available().into_iter().next();
                match picked {
                    Some(id) => {
                        if let Some(key) = &req.sticky {
                            lock(&self.sticky).insert(key.clone(), id.clone());
                        }
                        Ok(RouteTarget::Sandbox(id))
                    }
                    None if self.fallback_direct => Ok(RouteTarget::Direct),
                    None => Err(EngineError::Unavailable("no sandbox available".to_string())),
                }
            }
        }
    }

    pub fn forget_sticky(&self, key: &str) {
        lock(&self.sticky).remove(key);
    }
}

pub struct TunnelManager {
    preference: ProtocolPreference,
}

impl TunnelManager {
    pub fn new(preference: ProtocolPreference) -> Self {
        Self { preference }
    }

    pub fn candidates(&self) -> Vec<TunnelProtocol> {
        match self.preference {
            ProtocolPreference::WireGuard => vec![TunnelProtocol::WireGuard],
            ProtocolPreference::Masque => vec![TunnelProtocol::Masque],
            ProtocolPreference::Auto => vec![TunnelProtocol::Masque, TunnelProtocol::WireGuard],
        }
    }
}

pub struct ConnectionPool<T> {
    max_idle: usize,
    idle: Mutex<HashMap<String, Vec<T>>>,
}

impl<T> ConnectionPool<T> {
    pub fn new(max_idle: usize) -> Self {
        Self {
            max_idle: max_idle.max(1),
            idle: Mutex::new(HashMap::new()),
        }
    }

    pub fn put(&self, key: impl Into<String>, conn: T) {
        let mut idle = lock(&self.idle);
        let entry = idle.entry(key.into()).or_default();
        entry.push(conn);
        if entry.len() > self.max_idle {
            let excess = entry.len() - self.max_idle;
            entry.drain(0..excess);
        }
    }

    pub fn take(&self, key: &str) -> Option<T> {
        lock(&self.idle).get_mut(key).and_then(|v| v.pop())
    }

    pub fn drain(&self) -> Vec<T> {
        let mut idle = lock(&self.idle);
        let mut out = Vec::new();
        for (_, mut conns) in idle.drain() {
            out.append(&mut conns);
        }
        out
    }

    pub fn idle_count(&self) -> usize {
        lock(&self.idle).values().map(Vec::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_with(id: &str, ip: &str) -> Arc<SandboxRegistry> {
        let registry = Arc::new(SandboxRegistry::new(id));
        let transport = Arc::new(FakeTransport::new(TunnelProtocol::WireGuard));
        registry.insert(SandboxSpec::new(id), transport);
        registry.record_probe(id, ip, "FOR").unwrap();
        registry
    }

    #[tokio::test]
    async fn fake_transport_round_trips_packets() {
        let transport = FakeTransport::new(TunnelProtocol::Masque);
        transport.queue(b"hello".to_vec());
        transport.send_ip(b"out").await.unwrap();
        let mut buf = [0u8; 8];
        let n = transport.recv_ip(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(transport.sent(), vec![b"out".to_vec()]);
        assert_eq!(transport.protocol(), TunnelProtocol::Masque);
        assert_eq!(transport.mtu(), 1280);
    }

    #[test]
    fn direct_route_skips_sandboxes() {
        let registry = registry_with("warp-01", "203.0.113.7");
        let router = RequestRouter::new(registry, true);
        assert_eq!(
            router.select(&RouteRequest::direct()).unwrap(),
            RouteTarget::Direct
        );
    }

    #[test]
    fn warp_route_uses_the_requested_sandbox() {
        let registry = registry_with("warp-01", "203.0.113.7");
        registry.insert(
            SandboxSpec::new("warp-02"),
            Arc::new(FakeTransport::new(TunnelProtocol::WireGuard)),
        );
        registry
            .record_probe("warp-02", "203.0.113.8", "FOR")
            .unwrap();
        let router = RequestRouter::new(registry, true);
        assert_eq!(
            router.select(&RouteRequest::warp("warp-02")).unwrap(),
            RouteTarget::Sandbox("warp-02".to_string())
        );
    }

    #[test]
    fn warp_route_errors_when_selected_sandbox_is_down() {
        let registry = registry_with("warp-01", "203.0.113.7");
        let router = RequestRouter::new(registry, true);
        assert!(matches!(
            router.select(&RouteRequest::warp("warp-99")),
            Err(EngineError::Unavailable(_))
        ));
    }

    #[test]
    fn auto_route_falls_back_to_direct_when_nothing_is_healthy() {
        let registry = Arc::new(SandboxRegistry::new("warp-01"));
        registry.insert(
            SandboxSpec::new("warp-01"),
            Arc::new(FakeTransport::new(TunnelProtocol::WireGuard)),
        );
        let router = RequestRouter::new(registry, true);
        assert_eq!(
            router.select(&RouteRequest::auto()).unwrap(),
            RouteTarget::Direct
        );
    }

    #[test]
    fn auto_route_picks_a_healthy_sandbox() {
        let registry = registry_with("warp-01", "203.0.113.7");
        let router = RequestRouter::new(registry, true);
        assert_eq!(
            router.select(&RouteRequest::auto()).unwrap(),
            RouteTarget::Sandbox("warp-01".to_string())
        );
    }

    #[test]
    fn sticky_keeps_the_same_sandbox_across_requests() {
        let registry = registry_with("warp-01", "203.0.113.7");
        registry.insert(
            SandboxSpec::new("warp-02"),
            Arc::new(FakeTransport::new(TunnelProtocol::WireGuard)),
        );
        registry
            .record_probe("warp-02", "203.0.113.8", "FOR")
            .unwrap();
        let router = RequestRouter::new(registry, true);
        let first = router
            .select(&RouteRequest::auto().sticky("conv-1"))
            .unwrap();
        let second = router
            .select(&RouteRequest::auto().sticky("conv-1"))
            .unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn verify_distinct_detects_a_shared_exit_ip() {
        let registry = Arc::new(SandboxRegistry::new("warp-01"));
        for id in ["warp-01", "warp-02"] {
            registry.insert(
                SandboxSpec::new(id),
                Arc::new(FakeTransport::new(TunnelProtocol::WireGuard)),
            );
            registry.record_probe(id, "203.0.113.7", "FOR").unwrap();
        }
        assert!(matches!(
            registry.verify_distinct(),
            Err(EngineError::SameIp { .. })
        ));
    }

    #[test]
    fn verify_distinct_accepts_separate_ips() {
        let registry = Arc::new(SandboxRegistry::new("warp-01"));
        for (id, ip) in [("warp-01", "203.0.113.7"), ("warp-02", "203.0.113.8")] {
            registry.insert(
                SandboxSpec::new(id),
                Arc::new(FakeTransport::new(TunnelProtocol::WireGuard)),
            );
            registry.record_probe(id, ip, "FOR").unwrap();
        }
        assert_eq!(registry.verify_distinct().unwrap().len(), 2);
    }

    #[test]
    fn rotation_retires_the_old_ip_and_accepts_the_new_one() {
        let registry = registry_with("warp-01", "203.0.113.7");
        let old = registry
            .rotate(
                "warp-01",
                Arc::new(FakeTransport::new(TunnelProtocol::Masque)),
            )
            .unwrap();
        assert_eq!(old.as_deref(), Some("203.0.113.7"));
        assert!(registry.is_retired("warp-01", "203.0.113.7"));
        assert!(!registry.get("warp-01").unwrap().is_available());
        registry
            .record_probe("warp-01", "203.0.113.9", "FOR")
            .unwrap();
        let probe = registry.get("warp-01").unwrap().last_ip().unwrap();
        assert_eq!(probe.ip, "203.0.113.9");
        assert!(registry.get("warp-01").unwrap().is_available());
    }

    #[test]
    fn failure_of_one_sandbox_does_not_affect_the_others() {
        let registry = Arc::new(SandboxRegistry::new("warp-01"));
        for (id, ip) in [("warp-01", "203.0.113.7"), ("warp-02", "203.0.113.8")] {
            registry.insert(
                SandboxSpec::new(id),
                Arc::new(FakeTransport::new(TunnelProtocol::WireGuard)),
            );
            registry.record_probe(id, ip, "FOR").unwrap();
        }
        for _ in 0..3 {
            registry.fail("warp-01").unwrap();
        }
        assert!(!registry.get("warp-01").unwrap().is_available());
        assert!(registry.get("warp-02").unwrap().is_available());
        assert_eq!(registry.available(), vec!["warp-02".to_string()]);
    }

    #[test]
    fn transient_failures_degrade_but_keep_the_sandbox_available() {
        let registry = registry_with("warp-01", "203.0.113.7");
        registry.fail("warp-01").unwrap();
        assert_eq!(
            registry.get("warp-01").unwrap().state(),
            SandboxState::Degraded
        );
        assert!(registry.get("warp-01").unwrap().is_available());
    }

    #[test]
    fn auto_route_skips_a_failed_sandbox() {
        let registry = Arc::new(SandboxRegistry::new("warp-01"));
        for (id, ip) in [("warp-01", "203.0.113.7"), ("warp-02", "203.0.113.8")] {
            registry.insert(
                SandboxSpec::new(id),
                Arc::new(FakeTransport::new(TunnelProtocol::WireGuard)),
            );
            registry.record_probe(id, ip, "FOR").unwrap();
        }
        for _ in 0..3 {
            registry.fail("warp-01").unwrap();
        }
        let router = RequestRouter::new(registry, true);
        assert_eq!(
            router.select(&RouteRequest::auto()).unwrap(),
            RouteTarget::Sandbox("warp-02".to_string())
        );
    }

    #[test]
    fn tunnel_manager_orders_candidates_by_preference() {
        assert_eq!(
            TunnelManager::new(ProtocolPreference::Auto).candidates(),
            vec![TunnelProtocol::Masque, TunnelProtocol::WireGuard]
        );
        assert_eq!(
            TunnelManager::new(ProtocolPreference::WireGuard).candidates(),
            vec![TunnelProtocol::WireGuard]
        );
    }

    #[test]
    fn pool_reuses_and_evicts_idle_connections() {
        let pool = ConnectionPool::new(2);
        pool.put("example.com:443", 1);
        pool.put("example.com:443", 2);
        pool.put("example.com:443", 3);
        assert_eq!(pool.idle_count(), 2);
        assert_eq!(pool.take("example.com:443"), Some(3));
        assert_eq!(pool.take("example.com:443"), Some(2));
        assert_eq!(pool.take("example.com:443"), None);
        assert!(pool.drain().is_empty());
    }
}
