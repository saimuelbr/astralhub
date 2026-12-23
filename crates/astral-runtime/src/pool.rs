use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use astral_core::config::{Account, HubConfig, ProviderId};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::time::{timeout_at, Instant};

use crate::rate_limit::now;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRuntime {
    pub state: String,
    pub checked_at: i64,
    pub latency_ms: Option<u64>,
    pub last_error: Option<String>,
    pub cooldown_until: i64,
    pub requests: u64,
    pub failures: u64,
    pub inflight: u32,
    pub last_used_at: i64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_latency_ms: u64,
    pub last_status: Option<u16>,
}

impl Default for AccountRuntime {
    fn default() -> Self {
        Self {
            state: "unknown".to_string(),
            checked_at: 0,
            latency_ms: None,
            last_error: None,
            cooldown_until: 0,
            requests: 0,
            failures: 0,
            inflight: 0,
            last_used_at: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            total_latency_ms: 0,
            last_status: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error("no account available for {0:?}")]
    NoAccount(ProviderId),
    #[error("account wait timed out")]
    Timeout,
}

#[derive(Default)]
struct Inner {
    runtimes: HashMap<String, AccountRuntime>,
    cursors: HashMap<ProviderId, usize>,
}

impl Inner {
    fn ensure(&mut self, id: &str) -> &mut AccountRuntime {
        self.runtimes.entry(id.to_string()).or_default()
    }
}

#[allow(clippy::large_enum_variant)]
enum Decision {
    Lease(Account),
    NoAccount,
    Wait(i64),
}

pub struct Runtime {
    inner: Mutex<Inner>,
    notify: Notify,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("accounts", &self.snapshot().len())
            .finish()
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Runtime {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            notify: Notify::new(),
        }
    }

    pub fn snapshot(&self) -> HashMap<String, AccountRuntime> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.runtimes.clone()
    }

    pub fn get(&self, id: &str) -> AccountRuntime {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.runtimes.get(id).cloned().unwrap_or_default()
    }

    pub async fn acquire(
        self: &std::sync::Arc<Self>,
        config: &HubConfig,
        provider: ProviderId,
        wait: Duration,
    ) -> Result<AccountLease, PoolError> {
        self.acquire_excluding(config, provider, wait, &[]).await
    }

    /// like `acquire`, but never leases an account whose id is in `exclude`. the
    /// gateway uses this so a failed account is skipped for the rest of the request
    /// even when the failure sets no cooldown (a quota window with no reset time).
    pub async fn acquire_excluding(
        self: &std::sync::Arc<Self>,
        config: &HubConfig,
        provider: ProviderId,
        wait: Duration,
        exclude: &[String],
    ) -> Result<AccountLease, PoolError> {
        let deadline = Instant::now() + wait;
        loop {
            let notified = self.notify.notified();
            let now_ms = now();
            match self.decide_excluding(config, provider, now_ms, exclude) {
                Decision::Lease(account) => {
                    return Ok(AccountLease {
                        runtime: std::sync::Arc::clone(self),
                        account,
                        released: AtomicBool::new(false),
                    });
                }
                Decision::NoAccount => return Err(PoolError::NoAccount(provider)),
                Decision::Wait(next_wake) => {
                    let wake_at = if next_wake == i64::MAX {
                        deadline
                    } else {
                        deadline.min(
                            Instant::now()
                                + Duration::from_millis((next_wake - now_ms).max(1) as u64),
                        )
                    };
                    if timeout_at(wake_at, notified).await.is_err() && Instant::now() >= deadline {
                        return Err(PoolError::Timeout);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn decide(&self, config: &HubConfig, provider: ProviderId, now_ms: i64) -> Decision {
        self.decide_excluding(config, provider, now_ms, &[])
    }

    fn decide_excluding(
        &self,
        config: &HubConfig,
        provider: ProviderId,
        now_ms: i64,
        exclude: &[String],
    ) -> Decision {
        let provider_accounts: Vec<Account> = config.accounts_for(provider);
        if provider_accounts.is_empty() {
            return Decision::NoAccount;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut eligible = Vec::new();
        let mut next_wake = i64::MAX;
        for account in provider_accounts.iter().filter(|account| account.enabled) {
            if exclude.iter().any(|id| id == &account.id) {
                continue;
            }
            let runtime = inner.ensure(&account.id).clone();
            let cooldown = runtime
                .cooldown_until
                .max(account.rate_limited_until.unwrap_or(0));
            if cooldown > now_ms {
                next_wake = next_wake.min(cooldown);
                continue;
            }
            if runtime.inflight >= account.concurrency.max(1) {
                continue;
            }
            eligible.push(account.clone());
        }
        if eligible.is_empty() {
            let any_usable = provider_accounts
                .iter()
                .any(|account| account.enabled && !exclude.iter().any(|id| id == &account.id));
            if !any_usable {
                // every enabled account is excluded or disabled: fail fast instead
                // of waiting out the deadline for an account that can never lease.
                return Decision::NoAccount;
            }
            return Decision::Wait(next_wake);
        }
        // per-provider strategy: each provider has its own account mode, so a
        // round-robin setting on one never leaks into the others. for custom
        // endpoints the strategy lives on the custom provider entry itself.
        let round_robin = if provider == ProviderId::Custom {
            eligible
                .first()
                .and_then(|account| config.custom_provider(&account.id["custom:".len()..]))
                .is_some_and(|custom| {
                    custom.account_mode == astral_core::config::AccountMode::RoundRobin
                })
        } else {
            config.providers.get(provider).account_mode
                == astral_core::config::AccountMode::RoundRobin
        };
        let selected = if round_robin {
            eligible.sort_by_key(|account| (account.created_at, account.id.clone()));
            let cursor = inner.cursors.entry(provider).or_insert(0);
            let selected = eligible[*cursor % eligible.len()].clone();
            *cursor = cursor.wrapping_add(1);
            selected
        } else {
            eligible.sort_by(|a, b| {
                b.weight
                    .cmp(&a.weight)
                    .then(a.created_at.cmp(&b.created_at))
                    .then(a.id.cmp(&b.id))
            });
            eligible.remove(0)
        };
        let runtime = inner.ensure(&selected.id);
        runtime.inflight += 1;
        runtime.requests += 1;
        runtime.last_used_at = now_ms;
        runtime.state = "ok".to_string();
        Decision::Lease(selected)
    }

    /// `count_failure` is false for client/model errors (400/404/422); those are
    /// not the account's fault and must not count as a failure.
    pub fn mark_response(
        &self,
        id: &str,
        status: u16,
        latency_ms: u64,
        tokens: (Option<u64>, Option<u64>),
        count_failure: bool,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = inner.ensure(id);
        runtime.last_status = Some(status);
        runtime.checked_at = now();
        runtime.latency_ms = Some(latency_ms);
        runtime.total_latency_ms += latency_ms;
        if status < 400 {
            runtime.state = "ok".to_string();
            runtime.last_error = None;
        } else if count_failure {
            runtime.failures += 1;
            runtime.state = "error".to_string();
            runtime.last_error = Some(format!("HTTP {status}"));
        } else {
            // keep the account healthy; the model or request was rejected.
            runtime.state = "ok".to_string();
            runtime.last_error = Some(format!("HTTP {status} (client/model)"));
        }
        if let Some(value) = tokens.0 {
            runtime.prompt_tokens += value;
        }
        if let Some(value) = tokens.1 {
            runtime.completion_tokens += value;
        }
    }

    pub fn mark_failure(&self, id: &str, error: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = inner.ensure(id);
        runtime.failures += 1;
        runtime.state = "error".to_string();
        runtime.last_error = Some(error.chars().take(300).collect());
        runtime.checked_at = now();
    }

    pub fn cool_down(&self, id: &str, until: i64, reason: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = inner.ensure(id);
        runtime.cooldown_until = runtime.cooldown_until.max(until);
        runtime.state = "cooldown".to_string();
        runtime.last_error = Some(reason.chars().take(300).collect());
        drop(inner);
        self.notify.notify_waiters();
    }

    /// lift a cooldown immediately, e.g. when the user re-enables the account.
    pub fn clear_cooldown(&self, id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = inner.ensure(id);
        runtime.cooldown_until = 0;
        runtime.state = "ok".to_string();
        runtime.last_error = None;
        drop(inner);
        self.notify.notify_waiters();
    }

    pub fn mark_usage(&self, id: &str, input: Option<u64>, output: Option<u64>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = inner.ensure(id);
        if let Some(value) = input {
            runtime.prompt_tokens += value;
        }
        if let Some(value) = output {
            runtime.completion_tokens += value;
        }
    }

    pub fn reset(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for runtime in inner.runtimes.values_mut() {
            runtime.requests = 0;
            runtime.failures = 0;
            runtime.prompt_tokens = 0;
            runtime.completion_tokens = 0;
            runtime.total_latency_ms = 0;
            runtime.last_error = None;
            runtime.state = "unknown".to_string();
            runtime.cooldown_until = 0;
        }
    }

    fn release(&self, id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = inner.ensure(id);
        runtime.inflight = runtime.inflight.saturating_sub(1);
        drop(inner);
        self.notify.notify_waiters();
    }
}

pub struct AccountLease {
    runtime: std::sync::Arc<Runtime>,
    account: Account,
    released: AtomicBool,
}

impl std::fmt::Debug for AccountLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountLease")
            .field("account", &self.account.id)
            .finish()
    }
}

impl AccountLease {
    pub fn account(&self) -> &Account {
        &self.account
    }

    pub fn id(&self) -> &str {
        &self.account.id
    }

    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    pub fn release(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.runtime.release(&self.account.id);
        }
    }
}

impl Drop for AccountLease {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use astral_core::config::{EgressRoute, Secret};

    fn account(id: &str, provider: ProviderId, enabled: bool) -> Account {
        Account {
            id: id.to_string(),
            provider,
            label: id.to_string(),
            credential: Secret::new("token"),
            base_url: None,
            source: None,
            refresh_token: None,
            expires_at: None,
            org_id: None,
            route: EgressRoute::Direct,
            warp_id: None,
            enabled,
            auto_disabled: None,
            rate_limited_until: None,
            rate_limit_reason: None,
            weight: 1,
            concurrency: 2,
            max_request_bytes: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn config(accounts: Vec<Account>) -> HubConfig {
        HubConfig {
            accounts,
            ..HubConfig::default()
        }
    }

    fn strategy_config(
        accounts: Vec<Account>,
        mode: astral_core::config::AccountMode,
    ) -> HubConfig {
        let mut config = config(accounts);
        config.providers.opencode.account_mode = mode;
        config
    }

    fn decide(
        runtime: &std::sync::Arc<Runtime>,
        config: &HubConfig,
        provider: ProviderId,
    ) -> Decision {
        runtime.decide(config, provider, now())
    }

    #[test]
    fn disabled_or_cooling_accounts_do_not_lease() {
        // a disabled account means "no account", and a cooling one means "wait";
        // there is no implicit fallback path.
        let runtime = std::sync::Arc::new(Runtime::new());
        let disabled = config(vec![account("a", ProviderId::OpenCode, false)]);
        assert!(matches!(
            decide(&runtime, &disabled, ProviderId::OpenCode),
            Decision::NoAccount
        ));
        let cooling = config(vec![account("a", ProviderId::OpenCode, true)]);
        runtime.cool_down("a", now() + 60_000, "429 rate limited");
        assert!(matches!(
            decide(&runtime, &cooling, ProviderId::OpenCode),
            Decision::Wait(_)
        ));
    }

    #[test]
    fn opencode_leases_a_healthy_account_when_one_exists() {
        let runtime = std::sync::Arc::new(Runtime::new());
        let config = config(vec![
            account("a", ProviderId::OpenCode, true),
            account("b", ProviderId::OpenCode, true),
        ]);
        runtime.cool_down("a", now() + 60_000, "429 rate limited");
        assert!(matches!(
            decide(&runtime, &config, ProviderId::OpenCode),
            Decision::Lease(leased) if leased.id == "b"
        ));
    }

    #[test]
    fn open_code_without_accounts_has_no_lease() {
        let runtime = std::sync::Arc::new(Runtime::new());
        let config = config(Vec::new());
        assert!(matches!(
            decide(&runtime, &config, ProviderId::OpenCode),
            Decision::NoAccount
        ));
    }

    #[test]
    fn round_robin_spreads_requests_and_fallback_sticks() {
        use astral_core::config::AccountMode;

        let rr = std::sync::Arc::new(Runtime::new());
        let rr_config = strategy_config(
            vec![
                account("a", ProviderId::OpenCode, true),
                account("b", ProviderId::OpenCode, true),
            ],
            AccountMode::RoundRobin,
        );
        let first = decide(&rr, &rr_config, ProviderId::OpenCode);
        let second = decide(&rr, &rr_config, ProviderId::OpenCode);
        assert!(matches!(first, Decision::Lease(a) if a.id == "a"));
        assert!(
            matches!(second, Decision::Lease(b) if b.id == "b"),
            "round-robin must rotate to the next account"
        );

        let fb = std::sync::Arc::new(Runtime::new());
        let fb_config = strategy_config(
            vec![
                account("a", ProviderId::OpenCode, true),
                account("b", ProviderId::OpenCode, true),
            ],
            AccountMode::Fallback,
        );
        let first = decide(&fb, &fb_config, ProviderId::OpenCode);
        let second = decide(&fb, &fb_config, ProviderId::OpenCode);
        assert!(matches!(first, Decision::Lease(a) if a.id == "a"));
        assert!(
            matches!(second, Decision::Lease(b) if b.id == "a"),
            "fallback must keep using the same account while it is healthy"
        );
    }

    #[test]
    fn other_providers_no_accounts_returns_no_account() {
        let runtime = std::sync::Arc::new(Runtime::new());
        let config = config(Vec::new());
        for id in [ProviderId::TokenHarbor, ProviderId::Nvidia] {
            assert!(matches!(decide(&runtime, &config, id), Decision::NoAccount));
        }
    }

    #[test]
    fn excluded_account_is_skipped_for_the_next_in_order() {
        // the gateway excludes a failed account for the rest of the request, so
        // the pool leases the next account in order even with no cooldown set.
        let runtime = std::sync::Arc::new(Runtime::new());
        let config = config(vec![
            account("a", ProviderId::OpenCode, true),
            account("b", ProviderId::OpenCode, true),
        ]);
        let excluded = vec!["a".to_string()];
        let decision = runtime.decide_excluding(&config, ProviderId::OpenCode, now(), &excluded);
        assert!(matches!(decision, Decision::Lease(leased) if leased.id == "b"));
    }

    #[test]
    fn all_accounts_excluded_fails_fast() {
        let runtime = std::sync::Arc::new(Runtime::new());
        let config = config(vec![
            account("a", ProviderId::OpenCode, true),
            account("b", ProviderId::OpenCode, true),
        ]);
        let excluded = vec!["a".to_string(), "b".to_string()];
        assert!(matches!(
            runtime.decide_excluding(&config, ProviderId::OpenCode, now(), &excluded),
            Decision::NoAccount
        ));
    }

    #[test]
    fn per_provider_strategy_is_not_shared() {
        // round-robin configured on opencode must not change tokenharbor's mode.
        let runtime = std::sync::Arc::new(Runtime::new());
        let mut config = config(vec![
            account("t1", ProviderId::TokenHarbor, true),
            account("t2", ProviderId::TokenHarbor, true),
        ]);
        config.providers.opencode.account_mode = astral_core::config::AccountMode::RoundRobin;
        let first = runtime.decide_excluding(&config, ProviderId::TokenHarbor, now(), &[]);
        let second = runtime.decide_excluding(&config, ProviderId::TokenHarbor, now(), &[]);
        assert!(matches!(first, Decision::Lease(a) if a.id == "t1"));
        assert!(
            matches!(second, Decision::Lease(a) if a.id == "t1"),
            "tokenharbor stays on fallback; opencode's round-robin must not leak"
        );
    }
}
