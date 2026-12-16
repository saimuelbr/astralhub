//! warp device registration: keys, payload, response parsing.

use p256::ecdsa::{signature::Signer, Signature, SigningKey, VerifyingKey};
use p256::pkcs8::EncodePublicKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret};

/// `pkix_config`: `ca_bundle` pem + `sni` host (masque edge ca).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PkixConfig {
    pub ca_bundle: Option<String>,
    pub sni: Option<String>,
}

pub const DEFAULT_API_BASE: &str = "https://api.cloudflareclient.com";

pub const REGISTER_PATH: &str = "/v0/reg";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyType {
    Curve25519,
    Secp256r1,
}

impl KeyType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Curve25519 => "curve25519",
            Self::Secp256r1 => "secp256r1",
        }
    }
}

/// device key; api sees hex spki public bytes.
pub struct ApiKey {
    signing: SigningKey,
}

impl ApiKey {
    pub fn generate() -> Self {
        loop {
            let bytes: [u8; 32] = rand::random();
            if let Ok(signing) = SigningKey::from_slice(&bytes) {
                return Self { signing };
            }
        }
    }

    pub fn from_secret_bytes(bytes: &[u8]) -> Option<Self> {
        let signing = SigningKey::from_slice(bytes).ok()?;
        Some(Self { signing })
    }

    pub fn secret_bytes(&self) -> Vec<u8> {
        self.signing.to_bytes().to_vec()
    }

    pub fn public_spki(&self) -> String {
        let verifying: &VerifyingKey = self.signing.verifying_key();
        verifying
            .to_public_key_der()
            .map(|der| der.as_bytes().to_vec())
            .unwrap_or_default()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// raw uncompressed sec1 point (04 || x || y), 65 bytes.
    pub fn public_sec1(&self) -> Vec<u8> {
        self.signing
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec()
    }

    pub fn sign(&self, message: &[u8]) -> Signature {
        self.signing.sign(message)
    }
}

/// the tunnel key (curve25519 for wireguard). private stays local.
pub struct TunnelKey {
    secret: StaticSecret,
    public: X25519Public,
}

impl TunnelKey {
    pub fn generate() -> Self {
        let secret = StaticSecret::from(rand::random::<[u8; 32]>());
        let public = X25519Public::from(&secret);
        Self { secret, public }
    }

    pub fn from_secret_bytes(bytes: &[u8]) -> Option<Self> {
        let array: [u8; 32] = bytes.try_into().ok()?;
        let secret = StaticSecret::from(array);
        let public = X25519Public::from(&secret);
        Some(Self { secret, public })
    }

    pub fn secret_bytes(&self) -> [u8; 32] {
        self.secret.to_bytes()
    }

    pub fn public_base64(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(self.public.as_bytes())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub kind: String,
    pub model: String,
    pub name: String,
    pub os_version: String,
    pub serial_number: String,
    pub manufacturer: String,
}

impl DeviceInfo {
    pub fn for_platform() -> Self {
        let kind = match std::env::consts::OS {
            "windows" => "Windows",
            "linux" => "Linux",
            other => other,
        };
        Self {
            kind: kind.to_string(),
            model: "PC".to_string(),
            name: String::new(),
            os_version: std::env::consts::ARCH.to_string(),
            serial_number: String::new(),
            manufacturer: "astral".to_string(),
        }
    }
}

/// `POST /v0/reg` body; `tos` must be passed explicitly (no implicit consent).
/// `key` is x25519 tunnel public key.
pub fn registration_payload(tunnel: &TunnelKey, device: &DeviceInfo, tos_rfc3339: &str) -> Value {
    json!({
        "key": tunnel.public_base64(),
        "install_id": "",
        "fcm_token": "",
        "tos": tos_rfc3339,
        "model": device.model,
        "type": device.kind,
        "name": device.name,
        "locale": "en_US",
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Registration {
    pub id: String,
    pub token: String,
    pub account_id: String,
    pub account_type: String,
    pub license: Option<String>,
    pub interface_v4: String,
    pub interface_v6: String,
    pub peer_public_key: String,
    pub endpoint_host: String,
    pub endpoint_v4: String,
    pub endpoint_v6: String,
    pub ports: Vec<u16>,
    pub pkix_config: PkixConfig,
}

impl Registration {
    pub fn from_response(body: &Value) -> Option<Self> {
        // the api wraps the registration in a `result` envelope.
        if std::env::var("ASTRAL_WARP_DUMP_REG").as_deref() == Ok("1") {
            eprintln!(
                "[reg-dump] {}",
                serde_json::to_string_pretty(body).unwrap_or_default()
            );
        }
        let body = body.get("result").unwrap_or(body);
        let config = body.get("config")?;
        let peer = config.get("peers")?.as_array()?.first()?;
        let endpoint = peer.get("endpoint");
        let interface = config.get("interface");
        let addresses = interface.and_then(|i| i.get("addresses"));
        let account = body.get("account");
        Some(Self {
            id: body.get("id")?.as_str()?.to_string(),
            token: body.get("token")?.as_str()?.to_string(),
            account_id: account
                .and_then(|a| a.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            account_type: account
                .and_then(|a| a.get("account_type"))
                .and_then(Value::as_str)
                .unwrap_or("free")
                .to_string(),
            license: account
                .and_then(|a| a.get("license"))
                .and_then(Value::as_str)
                .map(str::to_string),
            interface_v4: addresses
                .and_then(|a| a.get("v4"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            interface_v6: addresses
                .and_then(|a| a.get("v6"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            peer_public_key: peer
                .get("public_key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            endpoint_host: endpoint
                .and_then(|e| e.get("host"))
                .and_then(Value::as_str)
                .unwrap_or("engage.cloudflareclient.com")
                .to_string(),
            endpoint_v4: endpoint
                .and_then(|e| e.get("v4"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            endpoint_v6: endpoint
                .and_then(|e| e.get("v6"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            ports: endpoint
                .and_then(|e| e.get("ports"))
                .and_then(Value::as_array)
                .map(|ports| {
                    ports
                        .iter()
                        .filter_map(|p| p.as_u64().map(|n| n as u16))
                        .collect()
                })
                .unwrap_or_default(),
            pkix_config: parse_pkix(body, config),
        })
    }
}

/// `pkix_config` nested at `result.config.pkix_config`; defaults if absent.
fn parse_pkix(body: &Value, config: &Value) -> PkixConfig {
    let candidate = config
        .get("pkix_config")
        .or_else(|| body.get("pkix_config"))
        .or_else(|| body.get("pkix"));
    let Some(object) = candidate.and_then(Value::as_object) else {
        return PkixConfig::default();
    };
    let pick = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_string);
    PkixConfig {
        ca_bundle: pick("ca_bundle"),
        sni: pick("sni"),
    }
}

impl PkixConfig {
    pub fn is_captured(&self) -> bool {
        self.ca_bundle
            .as_deref()
            .is_some_and(|pem| pem.contains("BEGIN CERTIFICATE"))
    }

    /// persist bundle under `dir` only if captured.
    pub fn persist(&self, dir: &std::path::Path) -> std::io::Result<()> {
        let Some(bundle) = self.ca_bundle.as_deref() else {
            return Ok(());
        };
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join("pkix.pem"), bundle)?;
        if let Some(sni) = self.sni.as_deref() {
            std::fs::write(dir.join("pkix.sni"), sni)?;
        }
        Ok(())
    }

    pub fn load(dir: &std::path::Path) -> PkixConfig {
        let ca_bundle = std::fs::read_to_string(dir.join("pkix.pem")).ok();
        let sni = std::fs::read_to_string(dir.join("pkix.sni")).ok();
        PkixConfig {
            ca_bundle,
            sni: sni.map(|s| s.trim().to_string()),
        }
    }
}

/// secrets; never log.
pub struct RegistrationSecrets {
    pub api_secret: Vec<u8>,
    pub tunnel_secret: [u8; 32],
}

/// pace live registrations (rate limit); false if live mode off.
static LIVE_GATE: tokio::sync::Mutex<Option<std::time::Instant>> =
    tokio::sync::Mutex::const_new(None);

pub async fn live_gate() -> bool {
    if std::env::var("ASTRAL_WARP_LIVE").as_deref() != Ok("1") {
        return false;
    }
    let mut guard = LIVE_GATE.lock().await;
    let min = std::time::Duration::from_secs(20);
    if let Some(last) = *guard {
        let elapsed = last.elapsed();
        if elapsed < min {
            tokio::time::sleep(min - elapsed).await;
        }
    }
    *guard = Some(std::time::Instant::now());
    true
}

/// masque reg body; key = base64 uncompressed p-256 point.
pub fn registration_payload_secp256r1(
    key_spki_base64: &str,
    tunnel_point_base64: &str,
    device: &DeviceInfo,
    tos_rfc3339: &str,
) -> Value {
    json!({
        "key": key_spki_base64,
        "key_type": "secp256r1",
        "tunnel_type": "masque",
        "tunnel_key_data": {
            "key_type": "secp256r1",
            "public_key": tunnel_point_base64,
        },
        "install_id": "",
        "fcm_token": "",
        "tos": tos_rfc3339,
        "model": device.model,
        "type": device.kind,
        "name": device.name,
        "locale": "en_US",
    })
}

/// blocking `live_gate`; once per process, false if live off.
pub fn live_gate_blocking() -> bool {
    if std::env::var("ASTRAL_WARP_LIVE").as_deref() != Ok("1") {
        return false;
    }
    use std::sync::atomic::{AtomicBool, Ordering};
    static CLAIMED: AtomicBool = AtomicBool::new(false);
    !CLAIMED.swap(true, Ordering::SeqCst)
}

/// utc now as rfc3339 with ms + `z`, matching client `tos` format.
pub fn now_rfc3339() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();
    // civil-from-days conversion (howard hinnant), no chrono dependency.
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[derive(Debug, thiserror::Error)]
pub enum RegistrationError {
    #[error("http: {0}")]
    Http(String),
    #[error("status {0}: {1}")]
    Status(u16, String),
    #[error("json: {0}")]
    Json(String),
    #[error("response missing required fields")]
    Missing,
}

pub async fn register(
    client: &astral_egress::client::EgressClient,
    api_base: &str,
    body: &Value,
) -> Result<Registration, RegistrationError> {
    use astral_egress::client::EgressRequest;
    use http::Method;
    use http_body_util::BodyExt;

    let url = format!("{}{}", api_base.trim_end_matches('/'), REGISTER_PATH);
    let request = EgressRequest::new(Method::POST, url)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .header("user-agent", "okhttp/3.12.1")
        .body(serde_json::to_vec(body).unwrap_or_default());
    let response = client
        .send(request)
        .await
        .map_err(|error| RegistrationError::Http(error.to_string()))?;
    let status = response.status;
    let bytes = response
        .body
        .collect()
        .await
        .map_err(|error| RegistrationError::Http(error.to_string()))?
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    if !status.is_success() {
        return Err(RegistrationError::Status(status.as_u16(), text.to_string()));
    }
    let value: Value =
        serde_json::from_str(&text).map_err(|error| RegistrationError::Json(error.to_string()))?;
    Registration::from_response(&value).ok_or(RegistrationError::Missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "result": {
        "id": "92340e04-adea-42ef-bea7-0368b1da5356",
        "type": "Linux",
        "token": "tok-abc123",
        "warp_enabled": true,
        "account": {
            "id": "78b03647f72d41ddb0d45678c835b7e4",
            "account_type": "free",
            "license": "128v0ZRc-A06Hc31V-5Q0x7hq1"
        },
        "config": {
            "client_id": "abc",
            "interface": { "addresses": { "v4": "172.16.0.2", "v6": "2606:4700:110::1" } },
            "peers": [{
                "public_key": "bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo=",
                "endpoint": { "v4": "162.159.192.1", "v6": "[2606:4700:d0::a29f:c001]", "host": "engage.cloudflareclient.com", "ports": [2408, 500, 1701, 4500] }
            }]
        }
      },
      "success": true,
      "errors": []
    }"#;

    #[test]
    fn response_parsing_extracts_egress_fields() {
        let body: Value = serde_json::from_str(SAMPLE).unwrap();
        let reg = Registration::from_response(&body).unwrap();
        assert_eq!(reg.id, "92340e04-adea-42ef-bea7-0368b1da5356");
        assert_eq!(reg.token, "tok-abc123");
        assert_eq!(reg.account_type, "free");
        assert_eq!(reg.interface_v4, "172.16.0.2");
        assert_eq!(reg.endpoint_host, "engage.cloudflareclient.com");
        assert_eq!(reg.ports, vec![2408, 500, 1701, 4500]);
        assert!(reg.peer_public_key.ends_with('='));
    }

    #[test]
    fn payload_matches_consumer_shape() {
        let tunnel = TunnelKey::generate();
        let device = DeviceInfo::for_platform();
        let payload = registration_payload(&tunnel, &device, "2026-01-01T00:00:00.000Z");
        assert_eq!(payload["tos"], "2026-01-01T00:00:00.000Z");
        assert_eq!(payload["locale"], "en_US");
        assert_eq!(payload["install_id"], "");
        assert_eq!(payload["fcm_token"], "");
        // the device identity key is the x25519 tunnel public key, base64.
        let key = payload["key"].as_str().unwrap();
        assert_eq!(key, tunnel.public_base64());
        assert!(!key.contains(':')); // base64, not the hex api spki
    }

    #[test]
    fn api_key_round_trips_through_secret_bytes() {
        let key = ApiKey::generate();
        let restored = ApiKey::from_secret_bytes(&key.secret_bytes()).unwrap();
        assert_eq!(key.public_sec1(), restored.public_sec1());
        assert_eq!(key.public_spki(), restored.public_spki());
    }

    #[test]
    fn tunnel_key_round_trips_through_secret_bytes() {
        let key = TunnelKey::generate();
        let bytes = key.secret_bytes();
        let restored = TunnelKey::from_secret_bytes(&bytes).unwrap();
        assert_eq!(key.public_base64(), restored.public_base64());
    }

    #[test]
    fn now_rfc3339_is_well_formed() {
        let stamp = now_rfc3339();
        assert_eq!(stamp.len(), 24);
        assert!(stamp.ends_with('Z'));
        assert_eq!(&stamp[4..5], "-");
        assert_eq!(&stamp[10..11], "T");
        assert_eq!(&stamp[19..20], ".");
    }

    #[test]
    fn two_generated_keys_differ() {
        assert_ne!(
            ApiKey::generate().public_sec1(),
            ApiKey::generate().public_sec1()
        );
        assert_ne!(
            TunnelKey::generate().public_base64(),
            TunnelKey::generate().public_base64()
        );
    }

    /// live: real registration; requires `ASTRAL_WARP_LIVE=1`.
    #[tokio::test]
    #[ignore = "registers a real device; set ASTRAL_WARP_LIVE=1 to run"]
    async fn live_registration_round_trip() {
        if !crate::registration::live_gate().await {
            return;
        }
        let hub = astral_core::config::HubConfig::default();
        let client = astral_egress::client::EgressClient::from_hub(&hub).expect("client");
        let tunnel = TunnelKey::generate();
        let payload = registration_payload(&tunnel, &DeviceInfo::for_platform(), &now_rfc3339());
        let reg = register(&client, DEFAULT_API_BASE, &payload)
            .await
            .expect("registration");
        assert!(!reg.id.is_empty());
        assert!(!reg.token.is_empty());
        assert!(!reg.peer_public_key.is_empty());
    }
}
