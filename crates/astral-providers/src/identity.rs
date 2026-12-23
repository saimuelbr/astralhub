use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use http::HeaderMap;
use rand::RngCore;
use serde_json::Value;
use sha2::{Digest, Sha256};

const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const MESSAGE_TTL_MS: i64 = 6 * 60 * 60 * 1000;
const MESSAGE_LIMIT: usize = 8192;

static BOOT_NONCE: OnceLock<[u8; 16]> = OnceLock::new();
static CLOCK: OnceLock<Mutex<AscendingClock>> = OnceLock::new();
static MESSAGES: OnceLock<Mutex<MessageMaps>> = OnceLock::new();

#[derive(Debug, Clone, Default)]
pub struct RequestIds {
    pub session: String,
    pub child_session: String,
    pub request: String,
    pub message: String,
    pub project: String,
    pub parent_session: String,
}

struct AscendingClock {
    last: i64,
    counter: u64,
}

#[derive(Clone)]
struct MessageEntry {
    id: String,
    seen: i64,
}

#[derive(Default)]
struct MessageMaps {
    turns: HashMap<String, MessageEntry>,
    latest: HashMap<String, MessageEntry>,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn boot_nonce() -> &'static [u8; 16] {
    BOOT_NONCE.get_or_init(|| {
        let mut bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut bytes);
        bytes
    })
}

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn string_at<'a>(value: &'a Value, path: &[&str]) -> &'a str {
    let mut current = value;
    for key in path {
        current = match current.get(*key) {
            Some(next) => next,
            None => return "",
        };
    }
    current.as_str().unwrap_or("")
}

fn string_array(value: &Value, key: &str) -> Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn base62_fixed(mut value: u128, width: usize) -> String {
    let mut out = vec![b'0'; width];
    for slot in out.iter_mut().rev() {
        *slot = BASE62[(value % 62) as usize];
        value /= 62;
    }
    String::from_utf8(out).expect("base62 is utf8")
}

fn random_base62(length: usize) -> String {
    let mut bytes = vec![0u8; length];
    rand::rng().fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|byte| BASE62[(*byte as usize) % 62] as char)
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn is_official_session_id(signal: &str) -> bool {
    let bytes = signal.as_bytes();
    if bytes.len() != 4 + 12 + 14 || !signal.starts_with("ses_") {
        return false;
    }
    let time = &bytes[4..16];
    time.iter().all(|byte| byte.is_ascii_hexdigit())
        && time[9] == b'f'
        && matches!(time[10], b'c'..=b'f')
}

pub fn canonical_session_id(signal: &str) -> String {
    if is_official_session_id(signal) {
        return signal.to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(b"ses\0");
    hasher.update(boot_nonce());
    hasher.update([0u8]);
    hasher.update(signal.as_bytes());
    let digest = hasher.finalize();
    let window: i128 = 30 * 24 * 60 * 60 * 1000;
    let offset =
        (u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as i128) % window;
    let now = now_ms() as i128;
    let midnight = (now / 86_400_000) * 86_400_000;
    let base = midnight - offset;
    let current = ((base << 12) | 1) as u64;
    let inverted = (!current) & 0xFFFF_FFFF_FFFF;
    let tail = u128::from_be_bytes([
        0, 0, 0, 0, 0, 0, digest[6], digest[7], digest[8], digest[9], digest[10], digest[11],
        digest[12], digest[13], digest[14], digest[15],
    ]);
    format!("ses_{inverted:012x}{}", base62_fixed(tail, 14))
}

fn scoped_session_id(scope: &str, signal: &str) -> String {
    if is_official_session_id(signal) {
        return signal.to_string();
    }
    if scope.is_empty() {
        canonical_session_id(signal)
    } else {
        canonical_session_id(&format!("{scope}\0{signal}"))
    }
}

fn claude_code_session_id(user_id: &str) -> String {
    if user_id.is_empty() {
        return String::new();
    }
    if let Some(rest) = user_id.strip_prefix("_session_") {
        let candidate = rest.trim();
        if candidate.len() == 36
            && candidate
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        {
            return candidate.to_string();
        }
    }
    serde_json::from_str::<Value>(user_id)
        .ok()
        .and_then(|value| {
            value
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default()
}

fn carries_tool_result(content: &Value) -> bool {
    content.as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("tool_result"))
    })
}

fn first_user_turn(body: &Value, prelude: &mut Vec<Value>) -> Option<Value> {
    if let Some(input) = body.get("input").and_then(Value::as_str) {
        if !input.is_empty() {
            return Some(Value::String(input.to_string()));
        }
    }
    for field in ["messages", "input"] {
        for item in string_array(body, field) {
            let role = string_at(&item, &["role"]);
            if role == "system" || role == "developer" {
                if let Some(content) = item.get("content") {
                    prelude.push(content.clone());
                }
            } else if role == "user" {
                if let Some(content) = item.get("content") {
                    if !content.is_null() {
                        return Some(content.clone());
                    }
                }
            }
        }
    }
    None
}

fn conversation_seed(body: &Value) -> String {
    let mut prelude = Vec::new();
    for field in ["system", "instructions"] {
        if let Some(value) = body.get(field) {
            prelude.push(value.clone());
        }
    }
    let Some(first) = first_user_turn(body, &mut prelude) else {
        return String::new();
    };
    prelude.push(first);
    serde_json::to_string(&prelude).unwrap_or_default()
}

fn fingerprint(count: usize, content: &Value) -> String {
    let digest = sha256_hex(
        serde_json::to_string(content)
            .unwrap_or_else(|_| "null".to_string())
            .as_bytes(),
    );
    format!("{count}:{}", &digest[..16])
}

fn user_turn(body: &Value) -> String {
    if let Some(input) = body.get("input").and_then(Value::as_str) {
        if !input.is_empty() {
            return fingerprint(1, &Value::String(input.to_string()));
        }
    }
    let mut count = 0usize;
    let mut last = Value::Null;
    for field in ["messages", "input"] {
        for item in string_array(body, field) {
            if string_at(&item, &["role"]) != "user" {
                continue;
            }
            if item.get("content").is_some_and(carries_tool_result) {
                continue;
            }
            count += 1;
            last = item.get("content").cloned().unwrap_or(Value::Null);
        }
    }
    if count == 0 {
        String::new()
    } else {
        fingerprint(count, &last)
    }
}

pub fn ascending_id(prefix: &str, now: i64) -> String {
    let clock = CLOCK.get_or_init(|| {
        Mutex::new(AscendingClock {
            last: 0,
            counter: 0,
        })
    });
    let mut clock = clock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if now != clock.last {
        clock.last = now;
        clock.counter = 0;
    }
    clock.counter += 1;
    let value = ((now as u64) << 12) | (clock.counter & 0xFFF);
    format!(
        "{prefix}_{:012x}{}",
        value & 0xFFFF_FFFF_FFFF,
        random_base62(14)
    )
}

fn prune_messages(maps: &mut MessageMaps, now: i64) {
    for entries in [&mut maps.turns, &mut maps.latest] {
        entries.retain(|_, entry| now - entry.seen <= MESSAGE_TTL_MS);
        if entries.len() > MESSAGE_LIMIT {
            let remove = entries.len() - MESSAGE_LIMIT * 3 / 4;
            for key in entries.keys().take(remove).cloned().collect::<Vec<_>>() {
                entries.remove(&key);
            }
        }
    }
}

fn message_id_for(session: &str, turn: &str) -> String {
    let now = now_ms();
    let key = format!("{session}\0{turn}");
    let maps = MESSAGES.get_or_init(|| Mutex::new(MessageMaps::default()));
    let mut maps = maps.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let lookup = if turn.is_empty() {
        maps.latest.get(session).cloned()
    } else {
        maps.turns.get(&key).cloned()
    };
    let entry = match lookup {
        Some(mut entry) if now - entry.seen <= MESSAGE_TTL_MS => {
            entry.seen = now;
            entry
        }
        _ => MessageEntry {
            id: ascending_id("msg", now),
            seen: now,
        },
    };
    if !turn.is_empty() {
        maps.turns.insert(key, entry.clone());
    }
    maps.latest.insert(session.to_string(), entry.clone());
    if maps.turns.len() > MESSAGE_LIMIT || maps.latest.len() > MESSAGE_LIMIT {
        prune_messages(&mut maps, now);
    }
    entry.id
}

fn valid_message_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.starts_with("msg_")
        && bytes.len() == 4 + 12 + 14
        && bytes[4..16].iter().all(|byte| byte.is_ascii_hexdigit())
        && bytes[16..].iter().all(|byte| byte.is_ascii_alphanumeric())
}

pub fn user_message_id(headers: &HeaderMap, body: &Value, session: &str) -> String {
    let provided = header(headers, "x-opencode-request");
    if valid_message_id(&provided) {
        return provided;
    }
    message_id_for(session, &user_turn(body))
}

pub fn random_id(prefix: &str, size: usize) -> String {
    let mut bytes = vec![0u8; size];
    rand::rng().fill_bytes(&mut bytes);
    format!("{prefix}_{}", hex::encode(bytes))
}

pub fn random_project_id() -> String {
    let mut bytes = [0u8; 20];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn project_id(project: &str) -> String {
    if project == "global"
        || (project.len() == 40 && project.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return project.to_string();
    }
    let digest = sha256_hex(format!("opencode-project\0{project}").as_bytes());
    digest[..40].to_string()
}

pub fn derive_request_ids(headers: &HeaderMap, body: &Value, scope: &str) -> RequestIds {
    let mut signal = [
        "x-opencode-session",
        "x-opencode-session-id",
        "x-session-affinity",
        "x-session-id",
        "session_id",
        "conversation-id",
        "conversation_id",
    ]
    .iter()
    .map(|name| header(headers, name))
    .find(|value| !value.is_empty())
    .or_else(|| {
        let value = string_at(body, &["conversation_id"]);
        (!value.is_empty()).then(|| value.to_string())
    })
    .or_else(|| {
        let value = string_at(body, &["metadata", "session_id"]);
        (!value.is_empty()).then(|| value.to_string())
    })
    .or_else(|| {
        let value = claude_code_session_id(string_at(body, &["metadata", "user_id"]));
        (!value.is_empty()).then_some(value)
    })
    .unwrap_or_default();
    if signal.is_empty() {
        signal = conversation_seed(body);
    }
    if signal.is_empty() {
        signal = string_at(body, &["previous_response_id"]).to_string();
    }
    if signal.is_empty() || signal == "{}" {
        signal = random_id("fallback", 16);
    }

    let session = scoped_session_id(scope, &signal);
    let child_signal = header(headers, "x-opencode-session-id");
    let child_session = if child_signal.is_empty() {
        String::new()
    } else {
        scoped_session_id(scope, &child_signal)
    };
    let mut project = header(headers, "x-opencode-project");
    if project.is_empty() {
        project = string_at(body, &["metadata", "project_id"]).to_string();
    }
    if project.is_empty() {
        project = random_project_id();
    }
    let mut parent = header(headers, "x-parent-session-id");
    if parent.is_empty() {
        parent = string_at(body, &["metadata", "parent_session_id"]).to_string();
    }
    if !parent.is_empty() {
        parent = scoped_session_id(scope, &parent);
    }

    let message = user_message_id(headers, body, &session);
    RequestIds {
        session,
        child_session,
        request: random_id("req", 16),
        message,
        project,
        parent_session: parent,
    }
}

pub fn credential_scope(credential: &str) -> String {
    let scope = if credential.is_empty() {
        "public"
    } else {
        credential
    };
    sha256_hex(scope.as_bytes())[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_session_shape_and_project_hash() {
        let session = canonical_session_id("conversation");
        assert!(is_official_session_id(&session), "{session}");
        assert_eq!(project_id("global"), "global");
        assert_eq!(project_id(&"a".repeat(40)), "a".repeat(40));
        assert_eq!(project_id("project").len(), 40);
    }

    #[test]
    fn ids_are_stable_for_the_same_header_signal() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-opencode-session",
            "ses_000000000fffAAAAAAAAAAAAAA".parse().unwrap(),
        );
        headers.insert(
            "x-opencode-session-id",
            "ses_000000000fffBBBBBBBBBBBBBB".parse().unwrap(),
        );
        headers.insert(
            "x-opencode-project",
            "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
        );
        let body = json!({"messages":[{"role":"user","content":"hi"}]});
        let first = derive_request_ids(&headers, &body, "scope");
        let second = derive_request_ids(&headers, &body, "scope");
        assert_eq!(first.session, second.session);
        assert_eq!(first.child_session, second.child_session);
        assert_eq!(first.project, second.project);
        assert_eq!(first.message, second.message);
        assert_ne!(first.request, second.request);
    }
}
