//! pure helpers for the donation flow: monetary validation, qr decoding,
//! public config/history/stats parsing and the idempotency intent store.
//! kept free of slint/network so they are unit-testable in isolation.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MIN_CENTS: i64 = 200;
pub const MAX_CENTS: i64 = 200_000;

/// how long an unresolved payment intent stays valid before it is discarded.
pub const INTENT_TTL_MS: i64 = 30 * 60 * 1000;

// ---------------------------------------------------------------------------
// monetary validation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmountError {
    Empty,
    NotNumeric,
    TooPrecise,
    BelowMin,
    AboveMax,
}

impl AmountError {
    pub fn message(&self) -> &'static str {
        match self {
            AmountError::Empty => "informe um valor",
            AmountError::NotNumeric => "valor inválido",
            AmountError::TooPrecise => "no máximo duas casas decimais",
            AmountError::BelowMin => "valor mínimo é R$ 2,00",
            AmountError::AboveMax => "valor máximo é R$ 2.000,00",
        }
    }
}

/// parse a user-typed brl amount into integer cents without floating point.
/// accepts `,` or `.` as the decimal separator and surrounding whitespace.
pub fn parse_amount_cents(input: &str) -> Result<i64, AmountError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(AmountError::Empty);
    }
    let normalized = trimmed.replace(',', ".");
    // reject signs, exponents and any non-digit/non-dot eagerly (blocks nan/inf).
    if !normalized.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err(AmountError::NotNumeric);
    }
    let mut parts = normalized.split('.');
    let whole = parts.next().unwrap_or("");
    let frac = parts.next().unwrap_or("");
    if parts.next().is_some() {
        return Err(AmountError::NotNumeric);
    }
    if whole.is_empty() && frac.is_empty() {
        return Err(AmountError::NotNumeric);
    }
    if frac.len() > 2 {
        return Err(AmountError::TooPrecise);
    }
    let whole_value: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| AmountError::NotNumeric)?
    };
    let frac_value: i64 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<2}")
            .parse()
            .map_err(|_| AmountError::NotNumeric)?
    };
    let cents = whole_value * 100 + frac_value;
    if cents < MIN_CENTS {
        return Err(AmountError::BelowMin);
    }
    if cents > MAX_CENTS {
        return Err(AmountError::AboveMax);
    }
    Ok(cents)
}

/// convert integer cents to the brl float the worker expects as `amount`.
pub fn cents_to_brl(cents: i64) -> f64 {
    cents as f64 / 100.0
}

// ---------------------------------------------------------------------------
// qr code decoding
// ---------------------------------------------------------------------------

/// hard cap on the raw input string we agree to decode (8 MiB of base64).
pub const MAX_QR_INPUT: usize = 8 * 1024 * 1024;
/// hard cap on the decoded image size.
pub const MAX_QR_BYTES: usize = 6 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrError {
    Empty,
    TooLarge,
    UnsupportedMime,
    BadDataUri,
    BadBase64,
    EmptyPayload,
    NotAnImage,
}

impl QrError {
    #[allow(dead_code)]
    pub fn message(&self) -> &'static str {
        match self {
            QrError::Empty => "qr vazio",
            QrError::TooLarge => "qr muito grande",
            QrError::UnsupportedMime => "formato de imagem não suportado",
            QrError::BadDataUri => "data uri inválida",
            QrError::BadBase64 => "base64 inválido",
            QrError::EmptyPayload => "imagem vazia",
            QrError::NotAnImage => "conteúdo não é uma imagem",
        }
    }
}

const PNG_MAGIC: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const JPEG_MAGIC: &[u8] = &[0xff, 0xd8, 0xff];

/// validate a base64/data-uri qr payload and return the decoded image bytes.
pub fn decode_qr(input: &str) -> Result<Vec<u8>, QrError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(QrError::Empty);
    }
    if trimmed.len() > MAX_QR_INPUT {
        return Err(QrError::TooLarge);
    }
    let (mime, payload) = split_data_uri(trimmed)?;
    if let Some(mime) = mime {
        if !matches!(mime, "image/png" | "image/jpeg" | "image/jpg") {
            return Err(QrError::UnsupportedMime);
        }
    }
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .map_err(|_| QrError::BadBase64)?;
    if bytes.is_empty() {
        return Err(QrError::EmptyPayload);
    }
    if bytes.len() > MAX_QR_BYTES {
        return Err(QrError::TooLarge);
    }
    // verify the real image signature rather than trusting the declared mime.
    let is_png = bytes.starts_with(PNG_MAGIC);
    let is_jpeg = bytes.starts_with(JPEG_MAGIC);
    match mime {
        Some("image/png") if !is_png => return Err(QrError::NotAnImage),
        Some("image/jpeg") | Some("image/jpg") if !is_jpeg => return Err(QrError::NotAnImage),
        None if !(is_png || is_jpeg) => return Err(QrError::NotAnImage),
        _ => {}
    }
    Ok(bytes)
}

/// split an optional `data:image/<mime>;base64,` prefix from the payload.
fn split_data_uri(input: &str) -> Result<(Option<&str>, &str), QrError> {
    let Some(rest) = input.strip_prefix("data:") else {
        return Ok((None, input));
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return Err(QrError::BadDataUri);
    };
    let Some(meta) = meta.strip_suffix(";base64") else {
        return Err(QrError::BadDataUri);
    };
    if !meta.starts_with("image/") {
        return Err(QrError::BadDataUri);
    }
    Ok((Some(meta), payload))
}

// ---------------------------------------------------------------------------
// public config, stats and history contracts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct DonateConfig {
    pub enabled: bool,
    pub currency: String,
    pub min_cents: i64,
    pub max_cents: i64,
    pub presets_cents: Vec<i64>,
}

impl DonateConfig {
    pub fn presets_brl(&self) -> Vec<f64> {
        self.presets_cents
            .iter()
            .map(|cents| cents_to_brl(*cents))
            .collect()
    }
}

pub fn parse_config(value: &Value) -> Option<DonateConfig> {
    let enabled = value.get("enabled").and_then(Value::as_bool)?;
    let min_cents = value.get("minCents").and_then(Value::as_i64)?;
    let max_cents = value.get("maxCents").and_then(Value::as_i64)?;
    if min_cents <= 0 || max_cents <= min_cents {
        return None;
    }
    let currency = value
        .get("currency")
        .and_then(Value::as_str)
        .unwrap_or("BRL")
        .to_string();
    let presets_cents = value
        .get("presetsCents")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_i64)
                .filter(|cents| *cents >= min_cents && *cents <= max_cents)
                .collect()
        })
        .unwrap_or_default();
    Some(DonateConfig {
        enabled,
        currency,
        min_cents,
        max_cents,
        presets_cents,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct DonateStats {
    pub total_paid: i64,
    pub total_brl: f64,
}

pub fn parse_stats(value: &Value) -> Option<DonateStats> {
    let total_paid = value.get("totalPaid").and_then(Value::as_i64)?;
    let total_brl = value.get("totalBrl").and_then(Value::as_f64)?;
    if total_paid < 0 || !total_brl.is_finite() || total_brl < 0.0 {
        return None;
    }
    Some(DonateStats {
        total_paid,
        total_brl,
    })
}

/// human brl formatting with two decimals.
pub fn format_brl(value: f64) -> String {
    format!("R$ {value:.2}")
}

// ---------------------------------------------------------------------------
// idempotency intent store
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Intent {
    /// uuid reused across retries of the same logical payment.
    pub key: String,
    pub amount_cents: i64,
    pub name: String,
    pub message: String,
    /// set once the worker returned a charge id for this intent.
    pub charge_id: Option<String>,
    pub created_at_ms: i64,
}

impl Intent {
    /// true when the given inputs would start a different logical payment.
    pub fn differs_from(&self, amount_cents: i64, name: &str, message: &str) -> bool {
        self.amount_cents != amount_cents || self.name != name || self.message != message
    }
}

/// small json file beside the app config. one intent at most.
#[derive(Debug, Clone)]
pub struct IntentStore {
    path: PathBuf,
}

/// outcome of reading the persisted intent. a corrupt file must never be
/// mistaken for "no previous charge".
#[derive(Debug, Clone, PartialEq)]
pub enum IntentLoad {
    /// no file, or an expired one that was removed.
    Missing,
    Loaded(Intent),
    /// the file exists but could not be read or parsed.
    Corrupt,
}

impl IntentStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn load(&self, now_ms: i64) -> IntentLoad {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return IntentLoad::Missing
            }
            Err(_) => return IntentLoad::Corrupt,
        };
        let intent: Intent = match serde_json::from_slice(&bytes) {
            Ok(intent) => intent,
            Err(_) => return IntentLoad::Corrupt,
        };
        if now_ms - intent.created_at_ms > INTENT_TTL_MS {
            let _ = std::fs::remove_file(&self.path);
            return IntentLoad::Missing;
        }
        IntentLoad::Loaded(intent)
    }

    pub fn save(&self, intent: &Intent) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec(intent).map_err(std::io::Error::other)?;
        std::fs::write(&self.path, bytes)
    }

    pub fn clear(&self) {
        let _ = std::fs::remove_file(&self.path);
    }

    /// move a corrupt file aside for an explicit recovery; never deletes it.
    pub fn quarantine(&self, stamp: i64) -> std::io::Result<Option<PathBuf>> {
        if !self.path.exists() {
            return Ok(None);
        }
        let mut backup = self.path.clone();
        backup.set_file_name(format!("donate-intent.corrupt-{stamp}.json"));
        std::fs::rename(&self.path, &backup)?;
        Ok(Some(backup))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amount_accepts_valid_values() {
        assert_eq!(parse_amount_cents("2"), Ok(200));
        assert_eq!(parse_amount_cents("2.50"), Ok(250));
        assert_eq!(parse_amount_cents("2,50"), Ok(250));
        assert_eq!(parse_amount_cents(" 10 "), Ok(1000));
        assert_eq!(parse_amount_cents("2000"), Ok(200_000));
        assert_eq!(parse_amount_cents("19.9"), Ok(1990));
    }

    #[test]
    fn amount_rejects_invalid_values() {
        assert_eq!(parse_amount_cents(""), Err(AmountError::Empty));
        assert_eq!(parse_amount_cents("   "), Err(AmountError::Empty));
        assert_eq!(parse_amount_cents("abc"), Err(AmountError::NotNumeric));
        assert_eq!(parse_amount_cents("0"), Err(AmountError::BelowMin));
        assert_eq!(parse_amount_cents("-1"), Err(AmountError::NotNumeric));
        assert_eq!(parse_amount_cents("1.99"), Err(AmountError::BelowMin));
        assert_eq!(parse_amount_cents("2000.01"), Err(AmountError::AboveMax));
        assert_eq!(parse_amount_cents("1.234"), Err(AmountError::TooPrecise));
        assert_eq!(parse_amount_cents("NaN"), Err(AmountError::NotNumeric));
        assert_eq!(parse_amount_cents("inf"), Err(AmountError::NotNumeric));
        assert_eq!(parse_amount_cents("Infinity"), Err(AmountError::NotNumeric));
        assert_eq!(parse_amount_cents("1e3"), Err(AmountError::NotNumeric));
        assert_eq!(parse_amount_cents("2."), Ok(200));
    }

    #[test]
    fn cents_roundtrip() {
        assert_eq!(cents_to_brl(250), 2.5);
        assert_eq!(cents_to_brl(2000), 20.0);
    }

    #[test]
    fn qr_accepts_raw_and_data_uri() {
        let png = [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);
        assert_eq!(decode_qr(&b64), Ok(png.to_vec()));
        let uri = format!("data:image/png;base64,{b64}");
        assert_eq!(decode_qr(&uri), Ok(png.to_vec()));
    }

    #[test]
    fn qr_rejects_bad_inputs() {
        assert_eq!(decode_qr(""), Err(QrError::Empty));
        assert_eq!(decode_qr("!!!not-base64!!!"), Err(QrError::BadBase64));
        assert_eq!(
            decode_qr("data:image/png;base64,"),
            Err(QrError::EmptyPayload)
        );
        assert_eq!(decode_qr("data:image/png,"), Err(QrError::BadDataUri));
        assert_eq!(
            decode_qr("data:text/plain;base64,AAAA"),
            Err(QrError::BadDataUri)
        );
        assert_eq!(
            decode_qr("data:image/svg+xml;base64,AAAA"),
            Err(QrError::UnsupportedMime)
        );
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"not an image");
        assert_eq!(decode_qr(&b64), Err(QrError::NotAnImage));
    }

    #[test]
    fn qr_rejects_png_mime_with_jpeg_bytes() {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode([0xff, 0xd8, 0xff, 0, 0]);
        assert_eq!(
            decode_qr(&format!("data:image/png;base64,{b64}")),
            Err(QrError::NotAnImage)
        );
    }

    #[test]
    fn config_parsing() {
        let value = serde_json::json!({
            "enabled": true, "currency": "BRL",
            "minCents": 200, "maxCents": 200000,
            "presetsCents": [500, 1000, 2500, 5000, 10000]
        });
        let cfg = parse_config(&value).expect("config");
        assert!(cfg.enabled);
        assert_eq!(cfg.min_cents, 200);
        assert_eq!(cfg.presets_brl(), vec![5.0, 10.0, 25.0, 50.0, 100.0]);
        assert!(parse_config(&serde_json::json!({})).is_none());
        assert!(parse_config(
            &serde_json::json!({"enabled": true, "minCents": 500, "maxCents": 100})
        )
        .is_none());
    }

    #[test]
    fn stats_parsing() {
        let stats = parse_stats(&serde_json::json!({"totalPaid": 3, "totalBrl": 12.5})).unwrap();
        assert_eq!(stats.total_paid, 3);
        assert_eq!(stats.total_brl, 12.5);
        assert!(parse_stats(&serde_json::json!({"totalPaid": -1})).is_none());
    }

    #[test]
    fn intent_store_roundtrip_and_expiry() {
        let dir = std::env::temp_dir().join(format!("astral-donate-test-{}", uuid::Uuid::new_v4()));
        let store = IntentStore::new(dir.join("intent.json"));
        let intent = Intent {
            key: "k1".into(),
            amount_cents: 200,
            name: "n".into(),
            message: "m".into(),
            charge_id: None,
            created_at_ms: 1_000,
        };
        store.save(&intent).unwrap();
        assert_eq!(store.load(2_000), IntentLoad::Loaded(intent.clone()));
        assert_eq!(store.load(1_000 + INTENT_TTL_MS + 1), IntentLoad::Missing);
        store.clear();
        assert_eq!(store.load(2_000), IntentLoad::Missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn intent_store_reports_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("astral-donate-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("intent.json");
        std::fs::write(&path, b"not json").unwrap();
        let store = IntentStore::new(&path);
        assert_eq!(store.load(2_000), IntentLoad::Corrupt);
        // quarantine preserves the original bytes in a backup file.
        let backup = store.quarantine(2_000).unwrap().expect("backup path");
        assert!(backup.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"not json");
        assert_eq!(store.load(2_000), IntentLoad::Missing);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
