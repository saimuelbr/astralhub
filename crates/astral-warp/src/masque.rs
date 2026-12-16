//! quic + mtls (self-signed cert from secp256r1 key) + connect-ip/http3.

use std::net::SocketAddr;
use std::time::Duration;

use base64::Engine;
use p256::ecdsa::{SigningKey, VerifyingKey};
use p256::pkcs8::EncodePrivateKey;

pub const MASQUE_HOST: &str = "consumer-masque.cloudflareclient.com";
pub const CONNECT_AUTHORITY: &str = "https://cloudflareaccess.com";

#[derive(Debug, thiserror::Error)]
pub enum MasqueError {
    #[error("key: {0}")]
    Key(String),
    #[error("cert: {0}")]
    Cert(String),
    #[error("io: {0}")]
    Io(String),
    #[error("quic: {0}")]
    Quic(String),
    #[error("http3: {0}")]
    Http3(String),
    #[error("tls handshake did not complete")]
    Handshake,
}

/// public bytes are uncompressed point (65 bytes), as edge expects.
pub struct MasqueKey {
    signing: SigningKey,
}

impl MasqueKey {
    pub fn generate() -> Self {
        loop {
            let bytes: [u8; 32] = rand::random();
            if let Ok(signing) = SigningKey::from_slice(&bytes) {
                return Self { signing };
            }
        }
    }

    pub fn from_secret_bytes(bytes: &[u8]) -> Option<Self> {
        SigningKey::from_slice(bytes)
            .ok()
            .map(|signing| Self { signing })
    }

    /// the raw secret bytes. never logged.
    pub fn secret_bytes(&self) -> Vec<u8> {
        self.signing.to_bytes().to_vec()
    }

    pub fn public_point(&self) -> Vec<u8> {
        let verifying: &VerifyingKey = self.signing.verifying_key();
        verifying.to_sec1_point(false).as_bytes().to_vec()
    }

    pub fn public_point_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.public_point())
    }

    /// spki der, base64; form edge maps to client cert.
    pub fn public_spki_base64(&self) -> Result<String, MasqueError> {
        use p256::pkcs8::EncodePublicKey;
        let verifying: &VerifyingKey = self.signing.verifying_key();
        verifying
            .to_public_key_der()
            .map(|der| base64::engine::general_purpose::STANDARD.encode(der.as_bytes()))
            .map_err(|e| MasqueError::Key(e.to_string()))
    }

    fn pkcs8_pem(&self) -> Result<String, MasqueError> {
        use p256::pkcs8::LineEnding;
        self.signing
            .to_pkcs8_pem(LineEnding::LF)
            .map(|pem| pem.to_string())
            .map_err(|e| MasqueError::Key(e.to_string()))
    }

    /// self-signed x509 v3 cert, 1-day validity, no subject (edge model).
    pub fn self_signed_cert(&self) -> Result<(String, String), MasqueError> {
        use rcgen::{CertificateParams, DistinguishedName, IsCa, KeyPair};
        let pem = self.pkcs8_pem()?;
        let key_pair = KeyPair::from_pem(&pem).map_err(|e| MasqueError::Cert(e.to_string()))?;
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.is_ca = IsCa::NoCa;
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now;
        params.not_after = now + time::Duration::days(1);
        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| MasqueError::Cert(e.to_string()))?;
        let cert_pem = cert.pem();
        let key_pem = key_pair.serialize_pem();
        Ok((cert_pem, key_pem))
    }
}

/// quic tls context; verify peer only if `pkix_config.ca_bundle` present, else accept as-is.
fn build_ssl_ctx(
    cert_pem: &str,
    key_pem: &str,
    ca_bundle: Option<&str>,
) -> Result<boring::ssl::SslContextBuilder, MasqueError> {
    use boring::pkey::PKey;
    use boring::ssl::{SslContextBuilder, SslMethod, SslVerifyMode, SslVersion};
    use boring::x509::X509;
    let mut builder =
        SslContextBuilder::new(SslMethod::tls()).map_err(|e| MasqueError::Cert(e.to_string()))?;
    builder
        .set_min_proto_version(Some(SslVersion::TLS1_2))
        .map_err(|e| MasqueError::Cert(e.to_string()))?;
    builder
        .set_max_proto_version(Some(SslVersion::TLS1_3))
        .map_err(|e| MasqueError::Cert(e.to_string()))?;
    builder
        .set_cipher_list(
            "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256:TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384:TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
        )
        .map_err(|e| MasqueError::Cert(e.to_string()))?;
    builder
        .set_sigalgs_list(
            "ecdsa_secp256r1_sha256:ecdsa_secp384r1_sha384:ecdsa_secp521r1_sha512:rsa_pss_rsae_sha256:rsa_pss_rsae_sha384:rsa_pkcs1_sha256:rsa_pkcs1_sha384",
        )
        .map_err(|e| MasqueError::Cert(e.to_string()))?;
    builder.set_curves_list("X25519:P-256:P-384").ok();
    let cert = X509::from_pem(cert_pem.as_bytes()).map_err(|e| MasqueError::Cert(e.to_string()))?;
    let pkey = PKey::private_key_from_pem(key_pem.as_bytes())
        .map_err(|e| MasqueError::Cert(e.to_string()))?;
    builder
        .set_certificate(&cert)
        .map_err(|e| MasqueError::Cert(e.to_string()))?;
    builder
        .set_private_key(&pkey)
        .map_err(|e| MasqueError::Cert(e.to_string()))?;
    match ca_bundle {
        Some(bundle) => {
            let roots = X509::stack_from_pem(bundle.as_bytes())
                .map_err(|e| MasqueError::Cert(format!("pkix ca_bundle: {e}")))?;
            if roots.is_empty() {
                return Err(MasqueError::Cert(
                    "pkix ca_bundle had no certificates".into(),
                ));
            }
            let store = builder.cert_store_mut();
            for root in roots {
                store
                    .add_cert(root)
                    .map_err(|e| MasqueError::Cert(format!("pkix ca add: {e}")))?;
            }
            builder.set_verify(SslVerifyMode::PEER);
        }
        None => {
            // no `pkix_config`; edge chains to private ca outside system roots, so verify none (as warp-cli).
            builder.set_verify(SslVerifyMode::NONE);
        }
    }
    Ok(builder)
}

fn edge_addr(peer_ip: std::net::IpAddr) -> Result<SocketAddr, MasqueError> {
    Ok(SocketAddr::new(peer_ip, 443))
}

/// quic varint encode (rfc 9000).
fn put_varint(out: &mut Vec<u8>, v: u64) {
    if v < 64 {
        out.push(v as u8);
    } else if v < 16_384 {
        out.extend_from_slice(&(0x4000u16 | v as u16).to_be_bytes());
    } else if v < 1_073_741_824 {
        out.extend_from_slice(&(0x8000_0000u32 | v as u32).to_be_bytes());
    } else {
        out.extend_from_slice(&(0xC000_0000_0000_0000u64 | v).to_be_bytes());
    }
}

fn get_varint(buf: &[u8]) -> Option<(u64, usize)> {
    let first = *buf.first()?;
    let len = 1 << (first >> 6);
    if buf.len() < len {
        return None;
    }
    let mut value = (first & 0x3f) as u64;
    for byte in &buf[1..len] {
        value = (value << 8) | *byte as u64;
    }
    Some((value, len))
}

pub struct MasqueSession {
    socket: std::net::UdpSocket,
    local: SocketAddr,
    peer: SocketAddr,
    conn: quiche::Connection,
    h3: quiche::h3::Connection,
    stream_id: u64,
    pub connect_status: u16,
}

impl MasqueSession {
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// sizes inner mtu so ip packets fit one datagram.
    pub fn max_writable_datagram(&self) -> Option<usize> {
        self.conn.dgram_max_writable_len()
    }

    pub fn connect_status(&self) -> u16 {
        self.connect_status
    }

    pub fn established(&self) -> bool {
        self.conn.is_established()
    }

    /// ack-eliciting ping refreshes idle/nat; with empty datagram keeps session + public ip alive.
    pub fn ping(&mut self) -> Result<(), MasqueError> {
        if self.conn.is_closed() || self.conn.is_draining() {
            return Err(MasqueError::Quic("closed".to_string()));
        }
        if self.conn.send_ack_eliciting().is_err() {
            return Err(MasqueError::Quic("send_ack_eliciting".to_string()));
        }
        let mut out = [0u8; 65535];
        self.flush(&mut out)
    }

    /// true once quiche idle timeout hits (dead path).
    pub fn idle_timeout_hit(&mut self) -> bool {
        self.conn.on_timeout();
        self.conn.is_timed_out()
    }

    fn flush(&mut self, out: &mut [u8]) -> Result<(), MasqueError> {
        loop {
            match self.conn.send(out) {
                Ok((written, _)) => {
                    self.socket
                        .send(&out[..written])
                        .map_err(|e| MasqueError::Io(e.to_string()))?;
                }
                Err(quiche::Error::Done) => return Ok(()),
                Err(e) => return Err(MasqueError::Quic(e.to_string())),
            }
        }
    }

    fn pump(&mut self, buf: &mut [u8], out: &mut [u8]) -> Result<(), MasqueError> {
        self.flush(out)?;
        match self.socket.recv(buf) {
            Ok(len) => {
                let recv_info = quiche::RecvInfo {
                    to: self.local,
                    from: self.peer,
                };
                let _ = self.conn.recv(&mut buf[..len], recv_info);
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err(MasqueError::Io(e.to_string())),
        }
        self.conn.on_timeout();
        // drain http/3 events so the connect-ip stream stays healthy.
        while let Ok(_event) = self.h3.poll(&mut self.conn) {}
        if self.conn.is_closed() {
            let peer = self
                .conn
                .peer_error()
                .map(|e| format!("{e:?}"))
                .unwrap_or_default();
            return Err(MasqueError::Quic(format!("closed peer={peer}")));
        }
        Ok(())
    }

    pub fn send_ip(&mut self, packet: &[u8]) -> Result<(), MasqueError> {
        let mut payload = Vec::with_capacity(packet.len() + 8);
        put_varint(&mut payload, self.stream_id / 4);
        put_varint(&mut payload, 0);
        payload.extend_from_slice(packet);
        self.conn
            .dgram_send(&payload)
            .map_err(|e| MasqueError::Quic(e.to_string()))?;
        let mut out = [0u8; 65535];
        self.flush(&mut out)
    }

    pub fn recv_ip(&mut self, timeout: Duration) -> Result<Vec<u8>, MasqueError> {
        let deadline = std::time::Instant::now() + timeout;
        let mut buf = [0u8; 65535];
        let mut out = [0u8; 65535];
        loop {
            self.pump(&mut buf, &mut out)?;
            match self.conn.dgram_recv(&mut buf) {
                Ok(n) => {
                    if let Some((_qsid, qlen)) = get_varint(&buf[..n]) {
                        if let Some((_ctx, clen)) = get_varint(&buf[qlen..n]) {
                            return Ok(buf[qlen + clen..n].to_vec());
                        }
                    }
                }
                Err(quiche::Error::Done) => {}
                Err(e) => return Err(MasqueError::Quic(e.to_string())),
            }
            if std::time::Instant::now() >= deadline {
                return Err(MasqueError::Io("no datagram before timeout".to_string()));
            }
        }
    }
}

/// quic+mtls handshake, then connect-ip; session returned on 2xx.
pub fn connect(
    key: &MasqueKey,
    peer_ip: std::net::IpAddr,
    timeout: Duration,
    ca_bundle: Option<&str>,
) -> Result<MasqueSession, MasqueError> {
    let (cert_pem, key_pem) = key.self_signed_cert()?;
    let peer = edge_addr(peer_ip)?;
    let socket =
        std::net::UdpSocket::bind("0.0.0.0:0").map_err(|e| MasqueError::Io(e.to_string()))?;
    socket
        .connect(peer)
        .map_err(|e| MasqueError::Io(e.to_string()))?;
    socket
        .set_read_timeout(Some(Duration::from_millis(5)))
        .map_err(|e| MasqueError::Io(e.to_string()))?;
    let local = socket
        .local_addr()
        .map_err(|e| MasqueError::Io(e.to_string()))?;

    let ssl_ctx = build_ssl_ctx(&cert_pem, &key_pem, ca_bundle)?;
    let mut config = quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, ssl_ctx)
        .map_err(|e| MasqueError::Quic(e.to_string()))?;
    config
        .set_application_protos(&[b"h3"])
        .map_err(|e| MasqueError::Quic(e.to_string()))?;
    config.set_max_idle_timeout(120_000);
    config.set_initial_max_data(10_000_000);
    config.set_initial_max_stream_data_bidi_local(1_000_000);
    config.set_initial_max_stream_data_bidi_remote(1_000_000);
    config.set_initial_max_stream_data_uni(1_000_000);
    config.set_initial_max_streams_bidi(100);
    config.set_initial_max_streams_uni(100);
    config.set_disable_active_migration(true);
    config.enable_dgram(true, 1200, 1200);
    config.set_max_recv_udp_payload_size(1350);

    let mut scid = [0u8; 16];
    for byte in &mut scid {
        *byte = rand::random();
    }
    let scid = quiche::ConnectionId::from_ref(&scid);
    let mut conn = quiche::connect(Some(MASQUE_HOST), &scid, local, peer, &mut config)
        .map_err(|e| MasqueError::Quic(e.to_string()))?;

    let mut out = [0u8; 65535];
    let mut buf = [0u8; 65535];
    let deadline = std::time::Instant::now() + timeout;
    let mut h3: Option<quiche::h3::Connection> = None;
    let mut stream_id: Option<u64> = None;

    while std::time::Instant::now() < deadline {
        loop {
            match conn.send(&mut out) {
                Ok((written, _)) => {
                    socket
                        .send(&out[..written])
                        .map_err(|e| MasqueError::Io(e.to_string()))?;
                }
                Err(quiche::Error::Done) => break,
                Err(e) => return Err(MasqueError::Quic(e.to_string())),
            }
        }

        if h3.is_none() && conn.is_established() {
            let mut h3_config =
                quiche::h3::Config::new().map_err(|e| MasqueError::Http3(e.to_string()))?;
            h3_config.enable_extended_connect(true);
            let connection = quiche::h3::Connection::with_transport(&mut conn, &h3_config)
                .map_err(|e| MasqueError::Http3(format!("with_transport: {e}")))?;
            h3 = Some(connection);
        }

        if let (Some(h3), None) = (h3.as_mut(), stream_id) {
            let headers = vec![
                quiche::h3::Header::new(b":method", b"CONNECT"),
                quiche::h3::Header::new(b":scheme", b"http"),
                quiche::h3::Header::new(b":authority", b"cloudflareaccess.com"),
                quiche::h3::Header::new(b":path", b"/"),
                quiche::h3::Header::new(b":protocol", b"cf-connect-ip"),
                quiche::h3::Header::new(b"pq-enabled", b"true"),
            ];
            match h3.send_request(&mut conn, &headers, false) {
                Ok(id) => stream_id = Some(id),
                Err(e) => return Err(MasqueError::Http3(format!("send_request: {e}"))),
            }
        }

        let mut ready: Option<u16> = None;
        if let (Some(h3c), Some(_id)) = (h3.as_mut(), stream_id) {
            loop {
                match h3c.poll(&mut conn) {
                    Ok((_s, quiche::h3::Event::Headers { list, .. })) => {
                        use quiche::h3::NameValue;
                        let status = list
                            .iter()
                            .find(|h| h.name() == b":status")
                            .map(|h| h.value())
                            .and_then(|v| std::str::from_utf8(v).ok())
                            .and_then(|s| s.parse::<u16>().ok());
                        if let Some(status) = status {
                            ready = Some(status);
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(quiche::h3::Error::Done) => break,
                    Err(e) => return Err(MasqueError::Http3(e.to_string())),
                }
            }
        }
        if let Some(status) = ready {
            if !(200..300).contains(&status) {
                return Err(MasqueError::Http3(format!("connect-ip status {status}")));
            }
            return Ok(MasqueSession {
                socket,
                local,
                peer,
                conn,
                h3: h3.take().expect("h3"),
                stream_id: stream_id.expect("stream id"),
                connect_status: status,
            });
        }

        match socket.recv(&mut buf) {
            Ok(len) => {
                let recv_info = quiche::RecvInfo {
                    to: local,
                    from: peer,
                };
                let _ = conn.recv(&mut buf[..len], recv_info);
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err(MasqueError::Io(e.to_string())),
        }
        conn.on_timeout();
        if conn.is_closed() {
            let peer = conn
                .peer_error()
                .map(|e| format!("{e:?}"))
                .unwrap_or_default();
            return Err(MasqueError::Quic(format!("closed peer={peer}")));
        }
    }
    Err(MasqueError::Handshake)
}

pub fn handshake(
    key: &MasqueKey,
    peer_ip: std::net::IpAddr,
    timeout: Duration,
    ca_bundle: Option<&str>,
) -> Result<(bool, u16), MasqueError> {
    let session = connect(key, peer_ip, timeout, ca_bundle)?;
    Ok((session.established(), session.connect_status()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_public_point_is_65_bytes() {
        let key = MasqueKey::generate();
        assert_eq!(key.public_point().len(), 65);
        assert_eq!(key.public_point()[0], 0x04);
        let b64 = key.public_point_base64();
        assert!(base64::engine::general_purpose::STANDARD
            .decode(b64)
            .is_ok());
    }

    #[test]
    fn cert_is_self_signed_pem() {
        let key = MasqueKey::generate();
        let (cert, priv_pem) = key.self_signed_cert().unwrap();
        assert!(cert.contains("BEGIN CERTIFICATE"));
        assert!(priv_pem.contains("PRIVATE KEY"));
        assert_ne!(cert, priv_pem);
    }

    #[test]
    fn two_keys_differ() {
        assert_ne!(
            MasqueKey::generate().public_point(),
            MasqueKey::generate().public_point()
        );
    }

    #[test]
    fn pkix_ca_bundle_enables_peer_and_rejects_garbage() {
        use rcgen::{CertificateParams, KeyPair};
        let key = MasqueKey::generate();
        let (cert_pem, key_pem) = key.self_signed_cert().unwrap();
        let ca_key = KeyPair::generate().unwrap();
        let ca = CertificateParams::new(vec!["edge".to_string()])
            .unwrap()
            .self_signed(&ca_key)
            .unwrap();
        let ca_pem = ca.pem();
        // with an anchor the peer is verified; without one it is accepted.
        assert!(build_ssl_ctx(&cert_pem, &key_pem, Some(&ca_pem)).is_ok());
        assert!(build_ssl_ctx(&cert_pem, &key_pem, None).is_ok());
        // a bundle that parses to no certificates must fail loudly.
        assert!(build_ssl_ctx(&cert_pem, &key_pem, Some("not a certificate")).is_err());
        assert!(build_ssl_ctx(&cert_pem, &key_pem, Some("")).is_err());
    }

    fn live_register(key: &MasqueKey) -> crate::registration::Registration {
        let client = crate::wireguard::direct_client().expect("client");
        let payload = crate::registration::registration_payload_secp256r1(
            &key.public_spki_base64().unwrap_or_default(),
            &key.public_point_base64(),
            &crate::registration::DeviceInfo::for_platform(),
            &crate::registration::now_rfc3339(),
        );
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(crate::registration::register(
            &client,
            crate::registration::DEFAULT_API_BASE,
            &payload,
        ))
        .expect("register")
    }

    /// live: register + handshake (2xx); needs `ASTRAL_WARP_LIVE=1`.
    #[test]
    #[ignore = "registers a device and dials the masque edge; set ASTRAL_WARP_LIVE=1"]
    fn live_masque_handshake() {
        if !crate::registration::live_gate_blocking() {
            return;
        }
        let key = MasqueKey::generate();
        let reg = live_register(&key);
        let ip = reg
            .endpoint_v4
            .split(':')
            .next()
            .and_then(|s| s.parse().ok())
            .expect("endpoint ip");
        let session = connect(
            &key,
            ip,
            Duration::from_secs(20),
            reg.pkix_config.ca_bundle.as_deref(),
        )
        .expect("connect");
        assert!(session.established());
        let status = session.connect_status();
        assert!((200..300).contains(&status), "connect status {status}");
    }

    /// live: dns query inside connect-ip tunnel.
    #[test]
    #[ignore = "registers a device and dials the masque edge; set ASTRAL_WARP_LIVE=1"]
    fn live_masque_carries_dns() {
        if !crate::registration::live_gate_blocking() {
            return;
        }
        let key = MasqueKey::generate();
        let reg = live_register(&key);
        let ip = reg
            .endpoint_v4
            .split(':')
            .next()
            .and_then(|s| s.parse().ok())
            .expect("endpoint ip");
        let src: std::net::Ipv4Addr = reg
            .interface_v4
            .split('/')
            .next()
            .and_then(|s| s.parse().ok())
            .expect("interface ip");
        let mut session = connect(
            &key,
            ip,
            Duration::from_secs(20),
            reg.pkix_config.ca_bundle.as_deref(),
        )
        .expect("connect");
        let query = crate::packet::dns_query(0x1234, "cloudflare.com");
        let packet = crate::packet::build_udp(&crate::packet::UdpPacket {
            src_ip: src.octets(),
            dst_ip: [1, 1, 1, 1],
            src_port: 40000,
            dst_port: 53,
            payload: query,
        });
        session.send_ip(&packet).expect("send");
        let reply = session.recv_ip(Duration::from_secs(10)).expect("reply");
        let udp = crate::packet::parse_udp(&reply).expect("udp reply");
        let answers = crate::packet::dns_answer_count(&udp.payload).unwrap_or(0);
        assert!(answers >= 1, "expected a dns answer, got {answers}");
    }
}
