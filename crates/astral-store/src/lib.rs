use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use arc_swap::ArcSwap;
use astral_core::util::{backup_stamp, now_ms};
use astral_core::{ConfigError, HubConfig};
use serde_json::{json, Map, Value};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("config I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("config JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Config(#[from] ConfigError),
    #[error("unsupported config version: {0}")]
    UnsupportedVersion(u64),
    #[error("config writer stopped")]
    WriterStopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationOutcome {
    pub from_version: u64,
    pub to_version: u64,
    pub changed: bool,
    pub backup: Option<PathBuf>,
}

/// read a json config without rewriting it; v1 documents are migrated in memory.
pub fn load_config(path: &Path) -> Result<(HubConfig, u64, bool), StoreError> {
    if !path.exists() {
        return Ok((HubConfig::default(), 2, false));
    }
    let value = read_json(path)?;
    let version = value.get("version").and_then(Value::as_u64).unwrap_or(1);
    match version {
        1 => {
            let migrated = migrate_v1(value);
            let config: HubConfig = serde_json::from_value(migrated)?;
            config.validate()?;
            Ok((config, 1, true))
        }
        2 => {
            let mut value = value;
            prune_retired(&mut value);
            let config: HubConfig = serde_json::from_value(value)?;
            config.validate()?;
            Ok((config, 2, false))
        }
        other => Err(StoreError::UnsupportedVersion(other)),
    }
}

/// drop retired providers before parsing; a removed enum variant breaks old files.
fn prune_retired(value: &mut Value) {
    if let Some(providers) = value.get_mut("providers").and_then(Value::as_object_mut) {
        providers.retain(|name, _| name.parse::<astral_core::ProviderId>().is_ok());
    }
    if let Some(accounts) = value.get_mut("accounts").and_then(Value::as_array_mut) {
        accounts.retain(|account| {
            account
                .get("provider")
                .and_then(Value::as_str)
                .is_none_or(|provider| provider.parse::<astral_core::ProviderId>().is_ok())
        });
    }
}

/// migrate an existing file in place, with an optional backup.
pub fn migrate_file(path: &Path, make_backup: bool) -> Result<MigrationOutcome, StoreError> {
    if !path.exists() {
        let config = HubConfig::default();
        write_atomic(path, &config)?;
        return Ok(MigrationOutcome {
            from_version: 2,
            to_version: 2,
            changed: true,
            backup: None,
        });
    }
    let value = read_json(path)?;
    let version = value.get("version").and_then(Value::as_u64).unwrap_or(1);
    if version == 2 {
        let mut value = value;
        prune_retired(&mut value);
        let config: HubConfig = serde_json::from_value(value)?;
        config.validate()?;
        return Ok(MigrationOutcome {
            from_version: 2,
            to_version: 2,
            changed: false,
            backup: None,
        });
    }
    if version != 1 {
        return Err(StoreError::UnsupportedVersion(version));
    }
    let backup = if make_backup {
        Some(backup_file(path)?)
    } else {
        None
    };
    let config: HubConfig = serde_json::from_value(migrate_v1(value))?;
    config.validate()?;
    write_atomic(path, &config)?;
    Ok(MigrationOutcome {
        from_version: 1,
        to_version: 2,
        changed: true,
        backup,
    })
}

/// convert a v1 json document to the v2 shape. pure and idempotent.
pub fn migrate_v1(value: Value) -> Value {
    let mut root = value.as_object().cloned().unwrap_or_default();
    root.insert("version".to_string(), json!(2));

    let mut providers = root
        .get("providers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    providers.retain(|name, _| name.parse::<astral_core::ProviderId>().is_ok());
    providers
        .entry(astral_core::ProviderId::OpenCode.as_str().to_string())
        .or_insert_with(|| json!({ "baseUrl": "", "apiKey": "", "accountMode": "fallback" }));
    root.insert("providers".to_string(), Value::Object(providers));

    let gateway = root
        .get("gateway")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let gateway = {
        let mut next = gateway;
        next.entry("defaultWarpId".to_string())
            .or_insert_with(|| json!("warp-1"));
        next
    };
    root.insert("gateway".to_string(), Value::Object(gateway));

    let old_warp = root
        .get("warp")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let warp = migrate_warp(&old_warp);
    root.insert("warp".to_string(), warp);

    let accounts = root
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            let mut account = item.as_object().cloned()?;
            let known = account
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or(astral_core::ProviderId::OpenCode.as_str())
                .parse::<astral_core::ProviderId>()
                .is_ok();
            if !known {
                return None;
            }
            let route = account
                .get("route")
                .and_then(Value::as_str)
                .unwrap_or("auto");
            if route == "warp" && account.get("warpId").is_none() {
                account.insert("warpId".to_string(), json!("warp-1"));
            }
            Some(Value::Object(account))
        })
        .collect::<Vec<_>>();
    root.insert("accounts".to_string(), Value::Array(accounts));

    let aliases = root
        .get("aliases")
        .and_then(Value::as_object)
        .map(|aliases| {
            aliases
                .iter()
                .filter(|(_, target)| {
                    target
                        .as_str()
                        .and_then(|value| value.split_once('/'))
                        .map(|(prefix, _)| prefix.parse::<astral_core::ProviderId>().is_ok())
                        .unwrap_or(false)
                })
                .map(|(alias, target)| (alias.clone(), target.clone()))
                .collect::<Map<String, Value>>()
        })
        .unwrap_or_default();
    root.insert("aliases".to_string(), Value::Object(aliases));
    Value::Object(root)
}

fn migrate_warp(old: &Map<String, Value>) -> Value {
    let host = old
        .get("socksHost")
        .and_then(Value::as_str)
        .unwrap_or("127.0.0.1");
    let port = old
        .get("socksPort")
        .and_then(Value::as_u64)
        .unwrap_or(40000);
    let enabled = old.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let manage = old.get("manage").and_then(Value::as_bool).unwrap_or(true);
    let health_url = old
        .get("healthUrl")
        .and_then(Value::as_str)
        .unwrap_or("https://www.cloudflare.com/cdn-cgi/trace");
    let ttl_ms = old.get("ttlMs").and_then(Value::as_u64).unwrap_or(15_000);
    let fallback_direct = old
        .get("fallbackDirect")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let auto_start = old
        .get("sandboxAutoStart")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let instances = old
        .get("instances")
        .and_then(Value::as_array)
        .filter(|instances| !instances.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            vec![
                json!({
                    "id": "warp-1",
                    "label": "WARP 1",
                    "enabled": enabled,
                    "host": host,
                    "port": port,
                    "manage": manage,
                    "autoStart": auto_start
                }),
                json!({
                    "id": "warp-2",
                    "label": "WARP 2",
                    "enabled": enabled,
                    "host": "127.0.0.1",
                    "port": 40001,
                    "manage": manage,
                    "autoStart": auto_start
                }),
            ]
        });
    json!({
        "enabled": enabled,
        "manage": manage,
        "healthUrl": health_url,
        "ttlMs": ttl_ms,
        "fallbackDirect": fallback_direct,
        "instances": instances
    })
}

struct WriteCommand {
    next: HubConfig,
    reply: oneshot::Sender<Result<(), StoreError>>,
}

/// lock-free hot-path reads with a single serialized writer task.
#[derive(Clone)]
pub struct ConfigStore {
    path: Arc<PathBuf>,
    current: Arc<ArcSwap<HubConfig>>,
    tx: mpsc::Sender<WriteCommand>,
}

impl ConfigStore {
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
            set_mode(parent, 0o700)?;
        }
        let (config, version, changed) = load_config(&path)?;
        if version == 1 || changed || !path.exists() {
            if path.exists() {
                let _ = backup_file(&path)?;
            }
            write_atomic(&path, &config)?;
        }
        let current = Arc::new(ArcSwap::from(Arc::new(config)));
        let (tx, mut rx) = mpsc::channel::<WriteCommand>(32);
        let writer_path = path.clone();
        let writer_current = current.clone();
        tokio::spawn(async move {
            while let Some(command) = rx.recv().await {
                let writer_path = writer_path.clone();
                let next = command.next.clone();
                let result = tokio::task::spawn_blocking(move || write_atomic(&writer_path, &next))
                    .await
                    .map_err(|error| {
                        StoreError::Io(std::io::Error::other(format!(
                            "config writer task failed: {error}"
                        )))
                    })
                    .and_then(|result| result);
                if result.is_ok() {
                    writer_current.store(Arc::new(command.next));
                }
                let _ = command.reply.send(result);
            }
        });
        Ok(Self {
            path: Arc::new(path),
            current,
            tx,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn current(&self) -> Arc<HubConfig> {
        self.current.load_full()
    }

    pub async fn replace(&self, next: HubConfig) -> Result<Arc<HubConfig>, StoreError> {
        next.validate()?;
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(WriteCommand { next, reply })
            .await
            .map_err(|_| StoreError::WriterStopped)?;
        wait.await.map_err(|_| StoreError::WriterStopped)??;
        Ok(self.current())
    }

    pub async fn mutate<F>(&self, change: F) -> Result<Arc<HubConfig>, StoreError>
    where
        F: FnOnce(&mut HubConfig) -> Result<(), ConfigError>,
    {
        let mut next = (*self.current.load_full()).clone();
        change(&mut next)?;
        self.replace(next).await
    }

    pub async fn suspend_account(
        &self,
        id: &str,
        until: i64,
        reason: String,
    ) -> Result<Arc<HubConfig>, StoreError> {
        self.mutate(|config| {
            let account = config
                .accounts
                .iter_mut()
                .find(|account| account.id == id)
                .ok_or_else(|| ConfigError::from(format!("unknown account: {id}")))?;
            account.enabled = false;
            account.auto_disabled = Some(true);
            account.rate_limited_until = Some(account.rate_limited_until.unwrap_or(0).max(until));
            account.rate_limit_reason = Some(reason.chars().take(300).collect());
            account.updated_at = now_ms();
            Ok(())
        })
        .await
    }

    pub async fn resume_account(&self, id: &str, at: i64) -> Result<Arc<HubConfig>, StoreError> {
        self.mutate(|config| {
            let account = config
                .accounts
                .iter_mut()
                .find(|account| account.id == id)
                .ok_or_else(|| ConfigError::from(format!("unknown account: {id}")))?;
            if account.auto_disabled == Some(true)
                && account.rate_limited_until.is_some_and(|until| until <= at)
            {
                account.enabled = true;
                account.auto_disabled = None;
                account.rate_limited_until = None;
                account.rate_limit_reason = None;
                account.updated_at = at;
            }
            Ok(())
        })
        .await
    }

    /// re-enable every auto-disabled account whose cooldown elapsed. runs at
    /// startup and on a timer, so remaining wait is the same across restarts.
    pub async fn resume_expired(&self, at: i64) -> Result<usize, StoreError> {
        let has_expired = self.current().accounts.iter().any(|account| {
            account.auto_disabled == Some(true)
                && account.rate_limited_until.is_some_and(|until| until <= at)
        });
        if !has_expired {
            return Ok(0);
        }
        let mut resumed = 0usize;
        self.mutate(|config| {
            for account in &mut config.accounts {
                if account.auto_disabled == Some(true)
                    && account.rate_limited_until.is_some_and(|until| until <= at)
                {
                    account.enabled = true;
                    account.auto_disabled = None;
                    account.rate_limited_until = None;
                    account.rate_limit_reason = None;
                    account.updated_at = at;
                    resumed += 1;
                }
            }
            Ok(())
        })
        .await?;
        Ok(resumed)
    }

    /// clear a persisted rate-limit or quota suspension without waiting for expiry.
    /// a transient upstream 429 must never lock an account out for the whole day.
    /// a free-allowance window with a named reset time is never lifted here: only
    /// `resume_expired` at the exact reset instant may re-enable that account.
    pub async fn resume_rate_limited(&self, at: i64) -> Result<usize, StoreError> {
        let has_liftable = self.current().accounts.iter().any(|account| {
            account.auto_disabled == Some(true)
                && !account
                    .rate_limit_reason
                    .as_deref()
                    .is_some_and(is_free_limit_reason)
                && account
                    .rate_limit_reason
                    .as_deref()
                    .is_some_and(is_rate_limit_reason)
        });
        if !has_liftable {
            return Ok(0);
        }
        let mut resumed = 0usize;
        self.mutate(|config| {
            for account in &mut config.accounts {
                let liftable = account.auto_disabled == Some(true)
                    && !account
                        .rate_limit_reason
                        .as_deref()
                        .is_some_and(is_free_limit_reason)
                    && account
                        .rate_limit_reason
                        .as_deref()
                        .is_some_and(is_rate_limit_reason);
                if liftable {
                    account.enabled = true;
                    account.auto_disabled = None;
                    account.rate_limited_until = None;
                    account.rate_limit_reason = None;
                    account.updated_at = at;
                    resumed += 1;
                }
            }
            Ok(())
        })
        .await?;
        Ok(resumed)
    }
}

/// a persisted cooldown reason that only reflects rate limiting or quota, never an
/// invalid credential, so it is safe to lift without user action.
fn is_rate_limit_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate limited")
        || lower.contains("quota")
        || lower.contains("usage limit")
}

/// a persisted free-allowance window with a named reset time. unlike a transient
/// rate limit this one must never be lifted early: the account stays off until the
/// exact reset instant, even across restarts and manual re-enable attempts.
pub fn is_free_limit_reason(reason: &str) -> bool {
    reason
        .to_ascii_lowercase()
        .contains("free allowance resets at")
}

#[cfg(test)]
mod free_limit_tests {
    use super::*;

    #[test]
    fn free_limit_reason_is_detected() {
        assert!(is_free_limit_reason(
            "free allowance resets at 15 Dec 2026 22:50 UTC"
        ));
        assert!(!is_free_limit_reason("quota exhausted"));
    }
}

impl std::fmt::Debug for ConfigStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn read_json(path: &Path) -> Result<Value, StoreError> {
    let mut body = String::new();
    File::open(path)?.read_to_string(&mut body)?;
    Ok(serde_json::from_str(&body)?)
}

/// write through a same-directory temp file, fsync file and directory, then rename.
pub fn write_atomic(path: &Path, config: &HubConfig) -> Result<(), StoreError> {
    config.validate()?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    set_mode(parent, 0o700)?;
    let body = serde_json::to_vec_pretty(config)?;
    let temporary = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("config"),
        std::process::id(),
        now_ms()
    ));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(&body)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        set_mode(path, 0o600).map_err(std::io::Error::other)?;
        // fsync a directory handle on unix; windows rejects opening a directory.
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok::<(), std::io::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    Ok(())
}

pub fn backup_file(path: &Path) -> Result<PathBuf, StoreError> {
    let stamp = backup_stamp(SystemTime::now());
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.json");
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    for suffix in 0..100 {
        let candidate = if suffix == 0 {
            parent.join(format!("{name}.bak-{stamp}"))
        } else {
            parent.join(format!("{name}.bak-{stamp}-{suffix}"))
        };
        if candidate.exists() {
            continue;
        }
        fs::copy(path, &candidate)?;
        set_mode(&candidate, 0o600)?;
        return Ok(candidate);
    }
    Err(StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a backup name",
    )))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), StoreError> {
    let current = fs::metadata(path)?.permissions().mode() & 0o777;
    if current != mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// windows has no posix mode bits; the per-user dir is already private.
#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use astral_core::{EgressRoute, Secret};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn v1_fixture(include_unknown: bool) -> Value {
        let mut value = json!({
            "version": 1,
            "gateway": {
                "apiKeys": ["sk-inbound"],
                "maxAttempts": 3,
                "requestTimeoutMs": 300000,
                "maxBodyBytes": 33554432,
                "defaultRoute": "direct"
            },
            "warp": {
                "enabled": true,
                "socksHost": "127.0.0.1",
                "socksPort": 40000,
                "healthUrl": "https://www.cloudflare.com/cdn-cgi/trace",
                "ttlMs": 15000,
                "fallbackDirect": true,
                "manage": true,
                "sandbox": true,
                "sandboxAutoStart": true,
                "cli": "warp-cli"
            },
            "providers": {
                "opencode": { "baseUrl": "", "apiKey": "sk-open", "accountMode": "fallback" },
                "unknown": { "baseUrl": "", "apiKey": "sk-unknown", "accountMode": "fallback" }
            },
            "accounts": [{
                "id": "acc_a",
                "provider": "opencode",
                "label": "A",
                "credential": "",
                "route": "warp",
                "enabled": true,
                "weight": 1,
                "concurrency": 2,
                "createdAt": 10,
                "updatedAt": 20,
                "rateLimitedUntil": 99,
                "rateLimitReason": "429"
            }],
            "aliases": {}
        });
        if include_unknown {
            value["unknown"] = json!({ "managed": true, "apiKey": "unknown-secret" });
            value["aliases"] = json!({
                "unknown-fast": "unknown/model",
                "fast": "opencode/big-pickle"
            });
            value["providers"]["unknown"] =
                json!({ "baseUrl": "", "apiKey": "unknown-key", "accountMode": "round-robin" });
            value["accounts"].as_array_mut().unwrap().push(json!({
                "id": "acc_unknown", "provider": "unknown", "label": "Unknown", "credential": "unknown-credential",
                "route": "direct", "enabled": true, "weight": 1, "concurrency": 2,
                "createdAt": 1, "updatedAt": 1
            }));
        }
        value
    }

    #[test]
    fn v1_migrates_and_removes_unknown() {
        let migrated = migrate_v1(v1_fixture(true));
        let config: HubConfig = serde_json::from_value(migrated).unwrap();
        config.validate().unwrap();
        assert_eq!(config.version, 2);
        assert!(config
            .accounts
            .iter()
            .all(|account| account.id != "acc_unknown"));
        assert_eq!(config.accounts[0].warp_id.as_deref(), Some("warp-1"));
        assert_eq!(config.accounts[0].rate_limited_until, Some(99));
        assert_eq!(config.accounts[0].created_at, 10);
        assert_eq!(config.warp.instances.len(), 2);
        assert_eq!(config.warp.instances[0].id, "warp-1");
        assert_eq!(config.warp.instances[1].id, "warp-2");
        assert_eq!(config.warp.instances[1].port, 40001);
        assert!(config.warp.instances[1].manage);
        assert_eq!(config.providers.opencode.api_key.expose(), "sk-open");
        assert_eq!(
            config.aliases.get("fast").map(String::as_str),
            Some("opencode/big-pickle")
        );
        assert!(!config.aliases.contains_key("unknown-fast"));
    }

    #[test]
    fn migration_is_idempotent() {
        let once = migrate_v1(v1_fixture(false));
        let twice = migrate_v1(once.clone());
        assert_eq!(once, twice);
    }

    #[cfg(unix)]
    #[test]
    fn file_migration_backs_up_and_restricts_modes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, serde_json::to_vec_pretty(&v1_fixture(true)).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let outcome = migrate_file(&path, true).unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.to_version, 2);
        assert!(outcome.backup.as_ref().unwrap().exists());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let again = migrate_file(&path, true).unwrap();
        assert!(!again.changed);
        assert!(again.backup.is_none());
    }

    #[test]
    fn invalid_json_is_rejected() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "{ nope").unwrap();
        assert!(matches!(
            migrate_file(&path, false),
            Err(StoreError::Json(_))
        ));
    }

    #[tokio::test]
    async fn store_reads_without_lock_and_serializes_writes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::open(&path).await.unwrap();
        assert!(path.exists());
        store
            .mutate(|config| {
                config.accounts.push(astral_core::Account {
                    id: "acc_test".to_string(),
                    provider: astral_core::ProviderId::OpenCode,
                    label: "Test".to_string(),
                    credential: Secret::default(),
                    base_url: None,
                    source: None,
                    refresh_token: None,
                    expires_at: None,
                    org_id: None,
                    route: EgressRoute::Direct,
                    warp_id: None,
                    enabled: true,
                    auto_disabled: None,
                    rate_limited_until: None,
                    rate_limit_reason: None,
                    weight: 1,
                    concurrency: 2,
                    max_request_bytes: None,
                    created_at: 0,
                    updated_at: 0,
                });
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(store.current().accounts.len(), 1);
        let reloaded = ConfigStore::open(&path).await.unwrap();
        assert_eq!(reloaded.current().accounts[0].id, "acc_test");
    }

    #[tokio::test]
    async fn suspension_survives_restart_and_resumes_after_deadline() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::open(&path).await.unwrap();
        store
            .mutate(|config| {
                config.accounts.push(astral_core::Account {
                    id: "acc_rl".to_string(),
                    provider: astral_core::ProviderId::OpenCode,
                    label: "Rate limited".to_string(),
                    credential: Secret::default(),
                    base_url: None,
                    source: None,
                    refresh_token: None,
                    expires_at: None,
                    org_id: None,
                    route: EgressRoute::Direct,
                    warp_id: None,
                    enabled: true,
                    auto_disabled: None,
                    rate_limited_until: None,
                    rate_limit_reason: None,
                    weight: 1,
                    concurrency: 2,
                    max_request_bytes: None,
                    created_at: 0,
                    updated_at: 0,
                });
                Ok(())
            })
            .await
            .unwrap();

        let deadline = 10_000_000i64;
        store
            .suspend_account("acc_rl", deadline, "429 rate limited".to_string())
            .await
            .unwrap();
        let suspended = store.current();
        let account = &suspended.accounts[0];
        assert!(!account.enabled);
        assert_eq!(account.auto_disabled, Some(true));
        assert_eq!(account.rate_limited_until, Some(deadline));

        // simulate a restart: a brand new store reads the same file.
        let restarted = ConfigStore::open(&path).await.unwrap();
        let reloaded = restarted.current();
        assert!(!reloaded.accounts[0].enabled);
        assert_eq!(reloaded.accounts[0].rate_limited_until, Some(deadline));

        // still before the deadline: nothing is resumed.
        assert_eq!(restarted.resume_expired(deadline - 1).await.unwrap(), 0);
        assert!(!restarted.current().accounts[0].enabled);

        // after the deadline the account comes back automatically.
        assert_eq!(restarted.resume_expired(deadline).await.unwrap(), 1);
        let resumed = restarted.current();
        assert!(resumed.accounts[0].enabled);
        assert_eq!(resumed.accounts[0].auto_disabled, None);
        assert_eq!(resumed.accounts[0].rate_limited_until, None);
    }

    #[tokio::test]
    async fn rate_limit_suspension_is_lifted_without_waiting_for_expiry() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::open(&path).await.unwrap();
        store
            .mutate(|config| {
                for (id, reason) in [("acc_rl", "quota exhausted"), ("acc_auth", "auth rejected")] {
                    config.accounts.push(astral_core::Account {
                        id: id.to_string(),
                        provider: astral_core::ProviderId::OpenCode,
                        label: id.to_string(),
                        credential: Secret::default(),
                        base_url: None,
                        source: None,
                        refresh_token: None,
                        expires_at: None,
                        org_id: None,
                        route: EgressRoute::Direct,
                        warp_id: None,
                        enabled: true,
                        auto_disabled: None,
                        rate_limited_until: None,
                        rate_limit_reason: Some(reason.to_string()),
                        weight: 1,
                        concurrency: 2,
                        max_request_bytes: None,
                        created_at: 0,
                        updated_at: 0,
                    });
                }
                Ok(())
            })
            .await
            .unwrap();
        let far = 9_999_999_999i64;
        store
            .suspend_account("acc_rl", far, "quota exhausted".to_string())
            .await
            .unwrap();
        store
            .suspend_account("acc_auth", far, "auth rejected".to_string())
            .await
            .unwrap();

        // a rate-limit or quota suspension is lifted immediately; auth is left alone.
        assert_eq!(store.resume_rate_limited(0).await.unwrap(), 1);
        let accounts = store.current();
        let rl = accounts
            .accounts
            .iter()
            .find(|account| account.id == "acc_rl")
            .unwrap();
        assert!(rl.enabled, "rate-limit suspension must lift");
        assert_eq!(rl.auto_disabled, None);
        assert_eq!(rl.rate_limited_until, None);
        let auth = accounts
            .accounts
            .iter()
            .find(|account| account.id == "acc_auth")
            .unwrap();
        assert!(!auth.enabled, "auth suspension must persist");
        assert_eq!(auth.auto_disabled, Some(true));
    }

    #[tokio::test]
    async fn free_limit_suspension_survives_restart_and_clears_only_at_reset() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::open(&path).await.unwrap();
        store
            .mutate(|config| {
                config.accounts.push(astral_core::Account {
                    id: "acc_free".to_string(),
                    provider: astral_core::ProviderId::TokenHarbor,
                    label: "free".to_string(),
                    credential: Secret::default(),
                    base_url: None,
                    source: None,
                    refresh_token: None,
                    expires_at: None,
                    org_id: None,
                    route: EgressRoute::Direct,
                    warp_id: None,
                    enabled: true,
                    auto_disabled: None,
                    rate_limited_until: None,
                    rate_limit_reason: None,
                    weight: 1,
                    concurrency: 2,
                    max_request_bytes: None,
                    created_at: 0,
                    updated_at: 0,
                });
                Ok(())
            })
            .await
            .unwrap();
        let deadline = 9_999_999_999i64;
        store
            .suspend_account(
                "acc_free",
                deadline,
                "free allowance resets at 15 Dec 2026 22:50 UTC".to_string(),
            )
            .await
            .unwrap();

        // a restart must keep the account off, not lift it like a transient 429.
        let restarted = ConfigStore::open(&path).await.unwrap();
        assert_eq!(
            restarted.resume_rate_limited(0).await.unwrap(),
            0,
            "free-limit suspension must never be lifted early"
        );
        assert!(!restarted.current().accounts[0].enabled);

        // still before the reset: nothing resumes.
        assert_eq!(restarted.resume_expired(deadline - 1).await.unwrap(), 0);
        assert!(!restarted.current().accounts[0].enabled);

        // at the exact reset instant the account comes back automatically.
        assert_eq!(restarted.resume_expired(deadline).await.unwrap(), 1);
        assert!(restarted.current().accounts[0].enabled);
        assert_eq!(restarted.current().accounts[0].auto_disabled, None);
    }

    #[test]
    fn redacted_config_never_exposes_secrets() {
        let value = migrate_v1(v1_fixture(true));
        let config: HubConfig = serde_json::from_value(value).unwrap();
        let text = serde_json::to_string(&config.redacted()).unwrap();
        assert!(!text.contains("sk-open"));
        assert!(!text.contains("sk-unknown"));
        assert!(!text.contains("unknown-credential"));
        assert!(text.contains("***"));
    }
}
