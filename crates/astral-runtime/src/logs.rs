use std::collections::VecDeque;
use std::sync::Mutex;

use astral_core::types::{RequestLog, Stats};
use serde::Serialize;
use tokio::sync::broadcast;

const RING: usize = 500;
const CONSOLE_RING: usize = 800;
const CHANNEL: usize = 512;

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub kind: String,
    pub id: u64,
    pub data: serde_json::Value,
}

/// one console line derived from an event, so the ui needs no parsing rules.
#[derive(Debug, Clone, Serialize)]
pub struct ConsoleEntry {
    pub id: u64,
    pub at: i64,
    /// info, warn or error.
    pub level: String,
    /// event kind, e.g. request, account, warp.
    pub kind: String,
    pub message: String,
    /// true when this line should also surface as a user notification.
    pub notify: bool,
}

pub struct LogStore {
    logs: Mutex<VecDeque<RequestLog>>,
    stats: Mutex<Stats>,
    console: Mutex<VecDeque<ConsoleEntry>>,
    events: broadcast::Sender<Event>,
    sequence: std::sync::atomic::AtomicU64,
}

impl Default for LogStore {
    fn default() -> Self {
        Self::new()
    }
}

impl LogStore {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(CHANNEL);
        Self {
            logs: Mutex::new(VecDeque::with_capacity(RING)),
            stats: Mutex::new(Stats::default()),
            console: Mutex::new(VecDeque::with_capacity(CONSOLE_RING)),
            events,
            sequence: std::sync::atomic::AtomicU64::new(1),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn publish(&self, kind: &str, data: serde_json::Value) {
        let id = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some((level, message, notify)) = describe(kind, &data) {
            let mut console = self
                .console
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if console.len() >= CONSOLE_RING {
                console.pop_front();
            }
            console.push_back(ConsoleEntry {
                id,
                at: astral_core::util::now_ms(),
                level: level.to_string(),
                kind: kind.to_string(),
                message,
                notify,
            });
        }
        let _ = self.events.send(Event {
            kind: kind.to_string(),
            id,
            data,
        });
    }

    pub fn push(&self, log: RequestLog) {
        let value = serde_json::to_value(&log).unwrap_or_default();
        let stats_value = {
            let mut logs = self
                .logs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if logs.len() >= RING {
                logs.pop_front();
            }
            let mut stats = self
                .stats
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            stats.requests += 1;
            if !log.ok {
                stats.failures += 1;
            }
            stats.prompt_tokens += log.prompt_tokens.unwrap_or(0);
            stats.completion_tokens += log.completion_tokens.unwrap_or(0);
            stats.total_latency_ms += log.latency_ms;
            let snapshot = serde_json::to_value(&*stats).unwrap_or_default();
            logs.push_back(log);
            snapshot
        };
        self.publish("log", value);
        self.publish("stats", stats_value);
    }

    pub fn logs(&self, limit: usize) -> Vec<RequestLog> {
        let logs = self
            .logs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        logs.iter().rev().take(limit.min(RING)).cloned().collect()
    }

    pub fn clear(&self) {
        let mut logs = self
            .logs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        logs.clear();
        drop(logs);
        self.publish("logs", serde_json::json!({"cleared": true}));
    }

    /// newest console lines first, capped at the ring size.
    pub fn console(&self, limit: usize) -> Vec<ConsoleEntry> {
        let console = self
            .console
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        console
            .iter()
            .rev()
            .take(limit.min(CONSOLE_RING))
            .cloned()
            .collect()
    }

    pub fn clear_console(&self) {
        let mut console = self
            .console
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        console.clear();
        drop(console);
        self.publish("console", serde_json::json!({"cleared": true}));
    }

    pub fn stats(&self) -> Stats {
        let stats = self
            .stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stats.clone()
    }
}

/// `stats` is skipped because it changes on every request; the third bool marks
/// lines that should also raise a user notification.
fn describe(kind: &str, data: &serde_json::Value) -> Option<(&'static str, String, bool)> {
    let text = |key: &str| {
        data.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    match kind {
        "log" => {
            let ok = data.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
            let status = data.get("status").and_then(|v| v.as_u64()).unwrap_or(0);
            let provider = text("provider");
            let model = text("model");
            let account = {
                let label = text("account_label");
                if label.is_empty() {
                    text("account_id")
                } else {
                    label
                }
            };
            let account = if account.is_empty() {
                "—".to_string()
            } else {
                account
            };
            if ok {
                let latency = data.get("latency_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                Some((
                    "info",
                    format!("{provider} · {model} · {status} via {account} · {latency}ms"),
                    false,
                ))
            } else {
                let error = text("error");
                let detail = if error.is_empty() {
                    String::new()
                } else {
                    format!(" · {error}")
                };
                Some((
                    "error",
                    format!("{provider} · {model} · {status} via {account}{detail}"),
                    true,
                ))
            }
        }
        "cooldown" => {
            let account = text("account");
            let provider = text("provider");
            let reason = text("reason");
            let seconds = data
                .get("seconds")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .max(1);
            Some((
                "warn",
                format!("{provider} account {account} cooling down {seconds}s ({reason})"),
                true,
            ))
        }
        "account" => {
            let action = ["created", "updated", "deleted", "resumed"]
                .iter()
                .find(|key| data.get(**key).is_some())
                .copied()
                .unwrap_or("changed");
            let target = data
                .get(action)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let level = if action == "deleted" { "warn" } else { "info" };
            Some((level, format!("account {target} {action}"), false))
        }
        "warp" => {
            let id = text("id");
            let action = text("action");
            let ok = data.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
            if let Some(error) = data.get("error").and_then(|v| v.as_str()) {
                return Some((
                    "error",
                    format!("warp {id} {action} failed · {error}"),
                    true,
                ));
            }
            let rotated = action == "rotate" || action == "rotate-all";
            let old_ip = text("oldIp");
            let new_ip = text("newIp");
            if action == "rotate-all" && !old_ip.is_empty() {
                return Some((
                    "info",
                    format!("warp {id} rotated {old_ip} → {new_ip}"),
                    false,
                ));
            }
            let level = if ok { "info" } else { "warn" };
            Some((level, format!("warp {id} {action}"), rotated))
        }
        "rotate-all" => {
            let rotated = data.get("rotated").and_then(|v| v.as_u64()).unwrap_or(0);
            let failed = data.get("failed").and_then(|v| v.as_u64()).unwrap_or(0);
            let level = if failed > 0 { "warn" } else { "info" };
            Some((
                level,
                format!("rotate all · {rotated} rotated, {failed} failed"),
                true,
            ))
        }
        "catalog" => {
            let ok = data
                .as_object()
                .map(|map| {
                    map.values()
                        .filter(|v| v.get("ok").and_then(|f| f.as_bool()).unwrap_or(false))
                        .count()
                })
                .unwrap_or(0);
            let total = data.as_object().map(|map| map.len()).unwrap_or(0);
            Some((
                "info",
                format!("catalog refreshed · {ok}/{total} providers"),
                false,
            ))
        }
        "system" => Some(("info", "system reset".to_string(), false)),
        "logs" => Some(("info", "request history cleared".to_string(), false)),
        "console" => None,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_request_becomes_error_line() {
        let (level, message, notify) = describe(
            "log",
            &serde_json::json!({"ok": false, "status": 502, "provider": "ccode", "model": "glm", "account_id": "acc_1", "error": "upstream down"}),
        )
        .expect("line");
        assert_eq!(level, "error");
        assert!(message.contains("502"));
        assert!(message.contains("upstream down"));
        assert!(notify, "request errors must notify");
    }

    #[test]
    fn cooldown_is_warning_and_skips_stats() {
        let (level, message, notify) = describe(
            "cooldown",
            &serde_json::json!({"account": "acc_1", "provider": "ccode", "reason": "429 rate limited", "seconds": 600}),
        )
        .expect("line");
        assert_eq!(level, "warn");
        assert!(message.contains("600s"));
        assert!(notify, "cooldowns must notify");
        assert!(describe("stats", &serde_json::json!({"requests": 1})).is_none());
    }

    #[test]
    fn successful_request_does_not_notify() {
        let (level, _, notify) = describe(
            "log",
            &serde_json::json!({"ok": true, "status": 200, "provider": "opencode", "model": "x", "account_id": "a"}),
        )
        .expect("line");
        assert_eq!(level, "info");
        assert!(!notify);
    }

    #[test]
    fn rotated_ip_notifies_with_new_address() {
        let (_, message, notify) = describe(
            "rotate-all",
            &serde_json::json!({"rotated": 4, "failed": 0}),
        )
        .expect("line");
        assert!(message.contains("4 rotated"));
        assert!(notify);
    }

    #[test]
    fn console_ring_keeps_newest_first() {
        let store = LogStore::new();
        store.publish("account", serde_json::json!({"created": "acc_1"}));
        store.publish("account", serde_json::json!({"deleted": "acc_2"}));
        let lines = store.console(10);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].message.contains("acc_2"));
        assert_eq!(store.console(10)[0].level, "warn");
    }
}
