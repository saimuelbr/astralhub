//! masque connect-ip over quic as async ip tunnel; edge gives device its own ipv6, distinct per sandbox.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use smoltcp::wire::Ipv6Address;
use tokio::sync::Mutex;

use crate::masque::{self, MasqueKey};
use crate::registration::{self, Registration};
use crate::wireguard::WireGuardError;

pub struct MasqueTunnel {
    outbound: std::sync::mpsc::Sender<Vec<u8>>,
    inbound: Mutex<tokio::sync::mpsc::Receiver<Vec<u8>>>,
    source_ip: Ipv4Addr,
    source_ip6: Option<Ipv6Address>,
    gateway6: Option<Ipv6Address>,
    peer: SocketAddr,
    mtu: usize,
    registration: Registration,
    key_secret: Vec<u8>,
    /// false once the session thread exits (session died); the runtime reaps it.
    alive: Arc<std::sync::atomic::AtomicBool>,
}

impl MasqueTunnel {
    /// register fresh device, persist under `state_dir`, open session; resume if saved.
    pub async fn open_or_resume(
        client: &astral_egress::client::EgressClient,
        api_base: &str,
        state_dir: Option<&std::path::Path>,
    ) -> Result<Self, WireGuardError> {
        if let Some(dir) = state_dir {
            if let Some(tunnel) = Self::resume(dir).await {
                return Ok(tunnel);
            }
        }
        let key = MasqueKey::generate();
        let payload = registration::registration_payload_secp256r1(
            &key.public_spki_base64()
                .map_err(|e| WireGuardError::Api(e.to_string()))?,
            &key.public_point_base64(),
            &registration::DeviceInfo::for_platform(),
            &registration::now_rfc3339(),
        );
        let registration = registration::register(client, api_base, &payload)
            .await
            .map_err(|e| WireGuardError::Api(e.to_string()))?;
        let key_secret = key.secret_bytes();
        if let Some(dir) = state_dir {
            let _ = registration.pkix_config.persist(dir);
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(dir.join("masque.key"), base64_encode(&key_secret));
            if let Ok(bytes) = serde_json::to_vec(&registration) {
                let _ = std::fs::write(dir.join("registration.json"), bytes);
            }
        }
        Self::connect(key, key_secret, registration).await
    }

    async fn resume(dir: &std::path::Path) -> Option<Self> {
        let secret = base64_decode(&std::fs::read_to_string(dir.join("masque.key")).ok()?)?;
        let registration: Registration =
            serde_json::from_slice(&std::fs::read(dir.join("registration.json")).ok()?).ok()?;
        let key = MasqueKey::from_secret_bytes(&secret)?;
        Self::connect(key, secret, registration).await.ok()
    }

    async fn connect(
        key: MasqueKey,
        key_secret: Vec<u8>,
        registration: Registration,
    ) -> Result<Self, WireGuardError> {
        let peer_ip = parse_v4(&registration.endpoint_v4)
            .ok_or_else(|| WireGuardError::Api("no endpoint v4".to_string()))?;
        let peer = SocketAddr::new(std::net::IpAddr::V4(peer_ip), 443);
        let source_ip = registration
            .interface_v4
            .split('/')
            .next()
            .and_then(|ip| ip.parse().ok())
            .unwrap_or(Ipv4Addr::new(172, 16, 0, 2));
        let source_ip6 = registration
            .interface_v6
            .split('/')
            .next()
            .filter(|ip| !ip.is_empty())
            .and_then(|ip| ip.parse::<std::net::Ipv6Addr>().ok())
            .map(|ip| Ipv6Address::from(ip.octets()));
        let ca = registration.pkix_config.ca_bundle.clone();

        let (out_tx, out_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let (in_tx, in_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(2048);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<usize, String>>();
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let alive_flag = Arc::clone(&alive);
        std::thread::spawn(move || {
            // on exit alive=false so runtime reaps/rebuilds.
            run_session(key, peer_ip, ca, out_rx, in_tx, ready_tx);
            alive_flag.store(false, std::sync::atomic::Ordering::SeqCst);
        });
        let mtu = match tokio::time::timeout(Duration::from_secs(25), ready_rx).await {
            Ok(Ok(Ok(mtu))) => mtu,
            Ok(Ok(Err(error))) => return Err(WireGuardError::Api(error)),
            _ => return Err(WireGuardError::Handshake),
        };
        Ok(Self {
            outbound: out_tx,
            inbound: Mutex::new(in_rx),
            source_ip,
            source_ip6,
            gateway6: source_ip6,
            peer,
            mtu,
            registration,
            key_secret,
            alive,
        })
    }

    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    pub fn source_ip(&self) -> Ipv4Addr {
        self.source_ip
    }

    pub fn source_ip6(&self) -> Option<Ipv6Address> {
        self.source_ip6
    }

    pub fn gateway6(&self) -> Option<Ipv6Address> {
        self.gateway6
    }

    pub fn mtu(&self) -> usize {
        self.mtu
    }

    pub fn alive(&self) -> bool {
        self.alive.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub async fn send_packet(&self, packet: &[u8]) -> Result<(), WireGuardError> {
        tracing::debug!(len = packet.len(), "masque send ip");
        self.outbound
            .send(packet.to_vec())
            .map_err(|_| WireGuardError::Io("masque session closed".to_string()))
    }

    pub async fn recv_ip(&self, timeout: Duration) -> Result<Vec<u8>, WireGuardError> {
        let mut inbound = self.inbound.lock().await;
        match tokio::time::timeout(timeout, inbound.recv()).await {
            Ok(Some(packet)) => Ok(packet),
            Ok(None) => Err(WireGuardError::Io("masque session closed".to_string())),
            Err(_) => Err(WireGuardError::NoReply),
        }
    }

    /// masque has no wireguard handshake state; these are no-ops.
    pub async fn flush_queued(&self) {}
    pub async fn keepalive(&self) {}
    pub async fn force_rehandshake(&self) {}
}

fn parse_v4(value: &str) -> Option<Ipv4Addr> {
    let value = value.trim();
    let host = value.rsplit_once(':').map(|(h, _)| h).unwrap_or(value);
    host.trim_matches(['[', ']']).parse().ok()
}

/// own session thread: forward packets, keepalive, return when dead for rebuild.
fn run_session(
    key: MasqueKey,
    peer_ip: Ipv4Addr,
    ca: Option<String>,
    out_rx: std::sync::mpsc::Receiver<Vec<u8>>,
    in_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    ready_tx: tokio::sync::oneshot::Sender<Result<usize, String>>,
) {
    let peer = std::net::IpAddr::V4(peer_ip);
    let mut session = match masque::connect(&key, peer, Duration::from_secs(20), ca.as_deref()) {
        Ok(session) => {
            let mtu = session
                .max_writable_datagram()
                .map(|writable| writable.saturating_sub(60))
                .unwrap_or(1100)
                .clamp(576, 1400);
            let _ = ready_tx.send(Ok(mtu));
            session
        }
        Err(error) => {
            let _ = ready_tx.send(Err(error.to_string()));
            return;
        }
    };
    let mut last_activity = std::time::Instant::now();
    loop {
        let mut did_work = false;
        while let Ok(packet) = out_rx.try_recv() {
            if session.send_ip(&packet).is_err() {
                return;
            }
            did_work = true;
        }
        match session.recv_ip(Duration::from_millis(5)) {
            Ok(packet) => {
                did_work = true;
                if in_tx.blocking_send(packet).is_err() {
                    return;
                }
            }
            Err(error) => {
                // quic closed: return for rebuild.
                if format!("{error}").contains("closed") {
                    return;
                }
            }
        }
        if did_work {
            last_activity = std::time::Instant::now();
        }
        // every 4s if idle: empty datagram + ping refresh http/quic/nat (120s timeout).
        if last_activity.elapsed() >= Duration::from_secs(4) {
            last_activity = std::time::Instant::now();
            if session.send_ip(&[]).is_err() {
                return;
            }
            if session.ping().is_err() {
                return;
            }
        }
        // quiche idle timeout = dead session; rebuild instead of black hole.
        if session.idle_timeout_hit() {
            return;
        }
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn base64_decode(value: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .ok()
}

impl MasqueTunnel {
    pub fn registration(&self) -> &Registration {
        &self.registration
    }

    pub fn key_secret(&self) -> &[u8] {
        &self.key_secret
    }
}

pub type SharedMasque = Arc<MasqueTunnel>;
