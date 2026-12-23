//! behavioral core of the donation flow: intent lifecycle, idempotency,
//! polling guards and config/history/stats, generic over the backend so the
//! whole flow can be driven by a deterministic mock in tests.
//!
//! the desktop worker owns one `DonateFlow` and applies the returned
//! [`Outcomes`] to the ui and the poll task. this module performs no io of its
//! own beyond the injected [`DonateApi`] and the on-disk [`IntentStore`].

use serde_json::{json, Value};

use crate::donate::{self, DonateConfig, DonateStats, Intent, IntentLoad, IntentStore};

/// shown when the user closes the Pay-with-Pix window: the charge is untouched.
pub const CLOSE_MESSAGE: &str = "Payment window closed. Your Pix payment is still pending and may still be completed. Closing this window does not cancel the payment.";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Charge {
    pub id: String,
    pub amount: String,
    pub status: String,
    pub donor_name: String,
    pub message: String,
    pub copy_paste: String,
    pub qr_base64: String,
    pub paid: bool,
}

impl Charge {
    pub fn from_value(value: &Value) -> Self {
        Self {
            id: value
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            amount: value
                .get("amount")
                .and_then(Value::as_f64)
                .map(|a| format!("{a:.2}"))
                .unwrap_or_default(),
            status: value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            donor_name: value
                .get("donorName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            copy_paste: value
                .get("pix")
                .and_then(|p| p.get("copyPaste"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            qr_base64: value
                .get("pix")
                .and_then(|p| p.get("qrCodeBase64"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            paid: value.get("status").and_then(Value::as_str) == Some("paid"),
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self.status.as_str(), "paid" | "expired" | "failed")
    }
}

/// the backend the flow talks to. implemented by the real gateway client in
/// production and by a deterministic mock in tests.
pub trait DonateApi {
    async fn create(&self, body: Value) -> Result<Value, String>;
    async fn get(&self, id: &str) -> Result<Value, String>;
    async fn fetch_config(&self) -> Option<Value>;
    async fn fetch_stats(&self) -> Option<Value>;
}

/// everything the worker must do after a flow step.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcomes {
    pub notices: Vec<String>,
    pub changed: bool,
    pub start_poll: bool,
    pub stop_poll: bool,
    /// a charge just transitioned to paid (schedule the delayed success card).
    pub paid_now: bool,
}

impl Outcomes {
    fn touched(&mut self) {
        self.changed = true;
    }
}

pub struct DonateFlow<A: DonateApi> {
    api: A,
    store: IntentStore,
    intent: Option<Intent>,
    charge: Option<Charge>,
    inflight: bool,
    generation: u64,
    config: Option<DonateConfig>,
    stats: Option<DonateStats>,
    /// the pay window is closed locally but the charge may still be live.
    closed: bool,
    /// the persisted intent could not be read; block new charges until repaired.
    corrupt: bool,
}

impl<A: DonateApi> DonateFlow<A> {
    pub fn new(api: A, store: IntentStore) -> Self {
        Self {
            api,
            store,
            intent: None,
            charge: None,
            inflight: false,
            generation: 0,
            config: None,
            stats: None,
            closed: false,
            corrupt: false,
        }
    }

    pub fn charge(&self) -> Option<&Charge> {
        self.charge.as_ref()
    }

    pub fn stats(&self) -> Option<&DonateStats> {
        self.stats.as_ref()
    }

    pub fn config(&self) -> Option<&DonateConfig> {
        self.config.as_ref()
    }

    pub fn is_corrupt(&self) -> bool {
        self.corrupt
    }

    pub fn paid(&self) -> bool {
        self.charge.as_ref().is_some_and(|charge| charge.paid)
    }

    /// show the Pay with Pix card only for a live, unresolved charge that is open.
    pub fn show_pay_card(&self) -> bool {
        !self.closed
            && self
                .charge
                .as_ref()
                .is_some_and(|charge| !charge.id.is_empty() && !charge.is_terminal())
    }

    /// a live charge whose payment outcome is still unknown.
    fn pending_charge(&self) -> bool {
        self.charge
            .as_ref()
            .is_some_and(|charge| !charge.id.is_empty() && !charge.is_terminal())
    }

    pub fn is_polling(&self) -> bool {
        !self.closed && self.pending_charge()
    }

    /// a poll tick acts only when it belongs to the current generation.
    pub fn should_act(&self, generation: u64) -> bool {
        generation == self.generation && self.is_polling()
    }

    /// start a new generation and return the token a poll loop must carry.
    pub fn begin_poll(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// invalidate any running poll loop.
    pub fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// validate, then create or resume the intent and (if needed) the charge.
    pub async fn create(
        &mut self,
        amount_text: &str,
        name: &str,
        message: &str,
        now_ms: i64,
        new_key: impl FnOnce() -> String,
    ) -> Outcomes {
        let mut out = Outcomes::default();
        let amount_cents = match donate::parse_amount_cents(amount_text) {
            Ok(cents) => cents,
            Err(error) => {
                out.notices.push(format!("Donation: {}", error.message()));
                return out;
            }
        };
        if let Some(config) = self.config.as_ref() {
            if !config.enabled {
                out.notices
                    .push("Donations are disabled on this server".to_string());
                return out;
            }
            if amount_cents < config.min_cents || amount_cents > config.max_cents {
                out.notices.push(format!(
                    "Donation: amount out of range ({}–{})",
                    donate::format_brl(donate::cents_to_brl(config.min_cents)),
                    donate::format_brl(donate::cents_to_brl(config.max_cents)),
                ));
                return out;
            }
        }
        if self.inflight {
            out.notices
                .push("Donation: please wait for the current charge".to_string());
            return out;
        }
        if self.pending_charge() {
            // a repeated click for the same charge is an idempotent replay: show
            // the existing card and keep polling, without a second charge.
            if self
                .intent
                .as_ref()
                .is_some_and(|intent| !intent.differs_from(amount_cents, name, message))
            {
                self.closed = false;
                out.touched();
                out.start_poll = true;
                return out;
            }
            // a different intent cannot start while the previous charge may still be paid.
            out.notices.push(
                "Donation: the previous charge is still pending. Refresh it or wait for it to expire."
                    .to_string(),
            );
            return out;
        }
        if self.corrupt {
            out.notices.push(
                "Donation: the saved payment record is unreadable. Resolve it before starting a new donation."
                    .to_string(),
            );
            return out;
        }

        let existing = match self.intent.clone() {
            Some(intent) => Some(intent),
            None => match self.store.load(now_ms) {
                IntentLoad::Loaded(intent) => Some(intent),
                IntentLoad::Missing => None,
                IntentLoad::Corrupt => {
                    self.corrupt = true;
                    out.touched();
                    out.notices.push(
                        "Donation: the saved payment record is unreadable. Resolve it before starting a new donation."
                            .to_string(),
                    );
                    return out;
                }
            },
        };
        let intent = match existing {
            Some(intent) if !intent.differs_from(amount_cents, name, message) => intent,
            Some(intent) if intent.charge_id.is_none() => {
                out.notices.push(
                    "Donation: there is an unconfirmed previous attempt. Retry with the same details or resolve it."
                        .to_string(),
                );
                return out;
            }
            _ => {
                let intent = Intent {
                    key: new_key(),
                    amount_cents,
                    name: name.to_string(),
                    message: message.to_string(),
                    charge_id: None,
                    created_at_ms: now_ms,
                };
                if let Err(error) = self.store.save(&intent) {
                    out.notices.push(format!(
                        "Donation: could not save the payment intent: {error}"
                    ));
                    return out;
                }
                intent
            }
        };
        self.intent = Some(intent.clone());

        let body = json!({
            "amount": donate::cents_to_brl(amount_cents),
            "donorName": name,
            "message": message,
            "idempotencyKey": intent.key,
        });
        self.inflight = true;
        let outcome = self.api.create(body).await;
        self.inflight = false;

        match outcome {
            Ok(value) => {
                let charge = Charge::from_value(&value);
                if !charge.id.is_empty() {
                    let mut intent = intent;
                    intent.charge_id = Some(charge.id.clone());
                    let _ = self.store.save(&intent);
                    self.intent = Some(intent);
                }
                self.closed = false;
                if charge.is_terminal() {
                    self.finish_intent();
                } else if !charge.id.is_empty() {
                    out.start_poll = true;
                }
                if charge.paid {
                    out.paid_now = true;
                }
                self.charge = Some(charge);
                out.touched();
            }
            Err(error) => {
                // unknown outcome: keep the intent so a retry reuses the same key.
                out.notices.push(format!(
                    "Donation: {error}. Retry to reuse the same charge."
                ));
            }
        }
        out
    }

    /// poll the current charge once. returns early when there is nothing to do.
    pub async fn refresh(&mut self, _now_ms: i64) -> Outcomes {
        let mut out = Outcomes::default();
        let Some(current) = self.charge.clone() else {
            return out;
        };
        if current.id.is_empty() || current.is_terminal() {
            return out;
        }
        match self.api.get(&current.id).await {
            Ok(value) => {
                let next = Charge::from_value(&value);
                let was_paid = current.paid;
                let paid = next.paid;
                let terminal = next.is_terminal();
                self.charge = Some(next);
                out.touched();
                if paid && !was_paid {
                    out.notices
                        .push("Donation confirmed. Thank you!".to_string());
                    out.paid_now = true;
                    self.finish_intent();
                    out.stop_poll = true;
                } else if terminal {
                    self.finish_intent();
                    out.stop_poll = true;
                }
            }
            Err(error) => out.notices.push(format!("Donation: {error}")),
        }
        out
    }

    /// close the Pay-with-Pix card and stop polling locally. the intent, charge
    /// id and idempotency key are preserved: the provider payment stays pending.
    pub fn close_window(&mut self) -> Outcomes {
        self.closed = true;
        self.bump_generation();
        let mut out = Outcomes {
            changed: true,
            stop_poll: true,
            ..Default::default()
        };
        out.notices.push(CLOSE_MESSAGE.to_string());
        out
    }

    /// re-open the previous charge when the donation screen is revisited.
    pub fn reopen(&mut self) -> Outcomes {
        if self.pending_charge() && self.closed {
            self.closed = false;
            let mut out = Outcomes {
                changed: true,
                ..Default::default()
            };
            out.start_poll = true;
            return out;
        }
        Outcomes::default()
    }

    /// reload a persisted intent after a restart. a known charge id is re-read;
    /// an unknown outcome stays blocked until the user retries the same inputs.
    pub async fn recover(&mut self, now_ms: i64) -> Outcomes {
        let mut out = Outcomes::default();
        let intent = match self.store.load(now_ms) {
            IntentLoad::Missing => return out,
            IntentLoad::Corrupt => {
                self.corrupt = true;
                out.touched();
                out.notices.push(
                    "Donation: the saved payment record is unreadable. Resolve it before starting a new donation."
                        .to_string(),
                );
                return out;
            }
            IntentLoad::Loaded(intent) => intent,
        };
        self.corrupt = false;
        self.intent = Some(intent.clone());
        match intent.charge_id.clone() {
            Some(charge_id) => match self.api.get(&charge_id).await {
                Ok(value) => {
                    let charge = Charge::from_value(&value);
                    let terminal = charge.is_terminal();
                    self.charge = Some(charge);
                    out.touched();
                    if terminal {
                        self.finish_intent();
                        out.stop_poll = true;
                    } else {
                        out.start_poll = true;
                    }
                }
                Err(error) => out.notices.push(format!(
                    "Donation: could not resume the previous charge: {error}"
                )),
            },
            None => {
                out.notices.push(
                    "Donation: a previous attempt was not confirmed. Retry with the same details or resolve it."
                        .to_string(),
                );
            }
        }
        out
    }

    /// explicit recovery for a corrupt store: move the bad file aside (kept as
    /// a backup) and allow new charges again. never silently deletes data.
    pub fn resolve_corrupt(&mut self, now_ms: i64) -> Outcomes {
        let mut out = Outcomes::default();
        if !self.corrupt {
            return out;
        }
        match self.store.quarantine(now_ms) {
            Ok(Some(backup)) => {
                self.corrupt = false;
                out.touched();
                out.notices.push(format!(
                    "Saved payment record moved to {}",
                    backup.display()
                ));
            }
            Ok(None) => {
                self.corrupt = false;
                out.touched();
            }
            Err(error) => {
                out.notices.push(format!(
                    "Donation: could not move the unreadable record aside: {error}"
                ));
            }
        }
        out
    }

    /// refresh both config and stats; kept for tests that expect a single call.
    #[allow(dead_code)]
    pub async fn refresh_meta(&mut self) -> Outcomes {
        let mut out = self.refresh_config().await;
        let stats = self.refresh_stats().await;
        out.changed |= stats.changed;
        out
    }

    /// fetch only the community stats (donation count and total). the startup path uses
    /// this so the client makes a single request instead of one per endpoint.
    pub async fn refresh_stats(&mut self) -> Outcomes {
        let mut out = Outcomes::default();
        if let Some(value) = self.api.fetch_stats().await {
            self.stats = donate::parse_stats(&value);
            out.touched();
        }
        out
    }

    /// fetch the public config (limits, presets, pix key). loaded lazily so startup only
    /// touches the stats endpoint.
    pub async fn refresh_config(&mut self) -> Outcomes {
        let mut out = Outcomes::default();
        if let Some(value) = self.api.fetch_config().await {
            if let Some(config) = donate::parse_config(&value) {
                self.config = Some(config);
                out.touched();
            }
        }
        out
    }

    fn finish_intent(&mut self) {
        self.store.clear();
        self.intent = None;
        self.bump_generation();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockState {
        create_keys: Vec<String>,
        create_ids: Vec<String>,
        created: usize,
        get_status: Vec<String>,
        get_calls: usize,
        fail_create: bool,
        config: Option<Value>,
        stats: Option<Value>,
        config_fetches: usize,
        stats_fetches: usize,
    }

    #[derive(Clone, Default)]
    struct MockApi {
        state: Arc<Mutex<MockState>>,
    }

    impl MockApi {
        fn with(fail_create: bool) -> Self {
            let api = Self::default();
            api.state.lock().unwrap().fail_create = fail_create;
            api
        }
        fn create_count(&self) -> usize {
            self.state.lock().unwrap().created
        }
        fn keys(&self) -> Vec<String> {
            self.state.lock().unwrap().create_keys.clone()
        }
    }

    impl DonateApi for MockApi {
        async fn create(&self, body: Value) -> Result<Value, String> {
            let mut state = self.state.lock().unwrap();
            state.created += 1;
            state.create_keys.push(
                body.get("idempotencyKey")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            );
            if state.fail_create {
                return Err("network timeout".to_string());
            }
            let id = format!("donation_{}", state.created);
            state.create_ids.push(id.clone());
            Ok(json!({
                "id": id,
                "amount": body.get("amount").cloned().unwrap_or(json!(0.0)),
                "status": "pending",
                "pix": { "copyPaste": "PIX", "qrCodeBase64": "data:image/png;base64,AAAA" }
            }))
        }
        async fn get(&self, _id: &str) -> Result<Value, String> {
            let mut state = self.state.lock().unwrap();
            state.get_calls += 1;
            let status = if state.get_status.is_empty() {
                "pending".to_string()
            } else {
                state.get_status.remove(0)
            };
            Ok(json!({ "id": _id, "status": status, "amount": 2.0 }))
        }
        async fn fetch_config(&self) -> Option<Value> {
            let mut state = self.state.lock().unwrap();
            state.config_fetches += 1;
            state.config.clone()
        }
        async fn fetch_stats(&self) -> Option<Value> {
            let mut state = self.state.lock().unwrap();
            state.stats_fetches += 1;
            state.stats.clone()
        }
    }

    fn store() -> IntentStore {
        let dir = std::env::temp_dir().join(format!("astral-flow-{}", uuid::Uuid::new_v4()));
        IntentStore::new(dir.join("intent.json"))
    }

    fn keyer(counter: Arc<AtomicUsize>) -> impl FnOnce() -> String {
        move || {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            format!("key-{n}")
        }
    }

    #[tokio::test]
    async fn double_create_reuses_one_intent_and_key() {
        let api = MockApi::with(false);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        let now = 1_000;

        flow.create("2", "n", "m", now, keyer(counter.clone()))
            .await;
        // a second create with the same inputs is an idempotent replay: no new request.
        flow.create("2", "n", "m", now, keyer(counter.clone()))
            .await;

        assert_eq!(api.create_count(), 1);
        assert_eq!(counter.load(Ordering::SeqCst), 1, "only one key generated");
    }

    #[tokio::test]
    async fn different_inputs_after_terminal_generate_a_new_intent() {
        let api = MockApi::with(false);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        let now = 1_000;

        flow.create("2", "n", "m", now, keyer(counter.clone()))
            .await;
        // a second, different charge while the first is pending is blocked.
        let blocked = flow
            .create("5", "n", "m", now, keyer(counter.clone()))
            .await;
        assert_eq!(api.create_count(), 1);
        assert!(blocked.notices.iter().any(|n| n.contains("still pending")));
        // once the first charge is terminal a new intent is allowed.
        api.state.lock().unwrap().get_status = vec!["expired".to_string()];
        flow.refresh(now).await;
        flow.create("5", "n", "m", now, keyer(counter.clone()))
            .await;
        assert_eq!(api.create_count(), 2);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn unknown_outcome_keeps_intent_and_blocks_a_different_one() {
        let api = MockApi::with(true); // every create fails with unknown outcome
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        let now = 1_000;

        flow.create("2", "n", "m", now, keyer(counter.clone()))
            .await;
        // a different amount while the first intent is unresolved must be blocked.
        let out = flow
            .create("5", "n", "m", now, keyer(counter.clone()))
            .await;

        assert_eq!(
            api.create_count(),
            1,
            "blocked call must not hit the backend"
        );
        assert!(out.notices.iter().any(|n| n.contains("unconfirmed")));
    }

    #[tokio::test]
    async fn unknown_outcome_retry_reuses_same_key() {
        let api = MockApi::with(true);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        let now = 1_000;

        flow.create("2", "n", "m", now, keyer(counter.clone()))
            .await;
        flow.create("2", "n", "m", now, keyer(counter.clone()))
            .await;

        let keys = api.keys();
        assert_eq!(api.create_count(), 2);
        assert_eq!(keys[0], keys[1]);
    }

    #[tokio::test]
    async fn recovery_fetches_existing_charge_instead_of_creating() {
        let api = MockApi::with(false);
        let store = store();
        let now = 1_000;
        store
            .save(&Intent {
                key: "k".into(),
                amount_cents: 200,
                name: "n".into(),
                message: "m".into(),
                charge_id: Some("donation_1".into()),
                created_at_ms: now,
            })
            .unwrap();

        let mut flow = DonateFlow::new(api.clone(), store);
        let out = flow.recover(now).await;

        assert_eq!(api.create_count(), 0, "recovery must not create a charge");
        assert_eq!(flow.charge().map(|c| c.id.as_str()), Some("donation_1"));
        assert!(out.start_poll);
    }

    #[tokio::test]
    async fn recovery_without_charge_id_stays_blocked() {
        let api = MockApi::with(false);
        let store = store();
        let now = 1_000;
        store
            .save(&Intent {
                key: "k".into(),
                amount_cents: 200,
                name: "n".into(),
                message: "m".into(),
                charge_id: None,
                created_at_ms: now,
            })
            .unwrap();

        let mut flow = DonateFlow::new(api.clone(), store);
        let out = flow.recover(now).await;
        assert_eq!(api.create_count(), 0);
        assert!(flow.charge().is_none());
        assert!(out.notices.iter().any(|n| n.contains("not confirmed")));
    }

    #[tokio::test]
    async fn corrupted_store_blocks_new_charge() {
        let api = MockApi::with(false);
        let dir = std::env::temp_dir().join(format!("astral-flow-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("intent.json");
        std::fs::write(&path, b"not json").unwrap();
        let mut flow = DonateFlow::new(api.clone(), IntentStore::new(path));
        let counter = Arc::new(AtomicUsize::new(0));
        let out = flow
            .create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        // a corrupt store must not be treated as "no previous charge".
        assert_eq!(api.create_count(), 0, "corrupt store must block creation");
        assert!(flow.is_corrupt());
        assert!(out.notices.iter().any(|n| n.contains("unreadable")));
    }

    #[tokio::test]
    async fn corrupt_store_resolves_only_explicitly() {
        let api = MockApi::with(false);
        let dir = std::env::temp_dir().join(format!("astral-flow-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("intent.json");
        std::fs::write(&path, b"not json").unwrap();
        let mut flow = DonateFlow::new(api.clone(), IntentStore::new(path));
        let counter = Arc::new(AtomicUsize::new(0));
        flow.create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        assert_eq!(api.create_count(), 0);
        // explicit recovery moves the bad file aside and unblocks.
        flow.resolve_corrupt(2_000);
        assert!(!flow.is_corrupt());
        flow.create("2", "n", "m", 3_000, keyer(counter.clone()))
            .await;
        assert_eq!(api.create_count(), 1);
    }

    #[tokio::test]
    async fn polling_stops_on_terminal_states() {
        for status in ["paid", "expired", "failed"] {
            let api = MockApi::with(false);
            let mut flow = DonateFlow::new(api.clone(), store());
            let counter = Arc::new(AtomicUsize::new(0));
            flow.create("2", "n", "m", 1_000, keyer(counter.clone()))
                .await;
            api.state.lock().unwrap().get_status = vec![status.to_string()];
            let out = flow.refresh(1_000).await;
            assert!(out.stop_poll, "terminal {status} must stop polling");
            assert!(!flow.is_polling());
        }
    }

    #[tokio::test]
    async fn pending_to_paid_updates_and_signals_success() {
        let api = MockApi::with(false);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        flow.create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        api.state.lock().unwrap().get_status = vec!["paid".to_string()];
        let out = flow.refresh(1_000).await;
        assert!(out.paid_now, "paid transition must signal the success card");
        assert!(out.stop_poll);
        assert!(!flow.is_polling());
        assert!(flow.paid());
        // once terminal, the pay card is gone and the intent resolved.
        assert!(!flow.show_pay_card());
    }

    #[tokio::test]
    async fn temporary_network_error_keeps_polling_without_new_charge() {
        struct FlakyApi {
            state: Arc<Mutex<MockState>>,
            fail_get: Arc<AtomicBool>,
            paid_on_get: Arc<AtomicBool>,
        }
        impl DonateApi for FlakyApi {
            async fn create(&self, body: Value) -> Result<Value, String> {
                let mut state = self.state.lock().unwrap();
                state.created += 1;
                let id = format!("donation_{}", state.created);
                Ok(
                    json!({ "id": id, "status": "pending", "amount": body.get("amount").cloned().unwrap_or(json!(0.0)) }),
                )
            }
            async fn get(&self, _id: &str) -> Result<Value, String> {
                if self.fail_get.load(Ordering::SeqCst) {
                    return Err("network timeout".to_string());
                }
                let status = if self.paid_on_get.load(Ordering::SeqCst) {
                    "paid"
                } else {
                    "pending"
                };
                Ok(json!({ "id": _id, "status": status, "amount": 2.0 }))
            }
            async fn fetch_config(&self) -> Option<Value> {
                None
            }
            async fn fetch_stats(&self) -> Option<Value> {
                None
            }
        }
        let state = Arc::new(Mutex::new(MockState::default()));
        let fail_get = Arc::new(AtomicBool::new(true));
        let paid_on_get = Arc::new(AtomicBool::new(false));
        let api = FlakyApi {
            state: state.clone(),
            fail_get: fail_get.clone(),
            paid_on_get: paid_on_get.clone(),
        };
        let mut flow = DonateFlow::new(api, store());
        let counter = Arc::new(AtomicUsize::new(0));
        flow.create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        // a temporary error: still polling, no new charge created.
        let out = flow.refresh(1_000).await;
        assert!(!out.stop_poll);
        assert!(flow.is_polling());
        assert!(!out.paid_now);
        assert_eq!(state.lock().unwrap().created, 1, "no duplicate charge");
        // recovery: the next poll succeeds and confirms.
        fail_get.store(false, Ordering::SeqCst);
        paid_on_get.store(true, Ordering::SeqCst);
        let out = flow.refresh(1_000).await;
        assert!(out.paid_now);
        assert_eq!(state.lock().unwrap().created, 1);
    }

    #[tokio::test]
    async fn stale_generation_cannot_act() {
        let api = MockApi::with(false);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        flow.create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        let old = flow.begin_poll();
        let _new = flow.begin_poll(); // a newer loop supersedes the old one
        assert!(!flow.should_act(old));
        assert!(flow.should_act(_new));
    }

    #[tokio::test]
    async fn close_keeps_charge_and_blocks_new_until_terminal() {
        let api = MockApi::with(false);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        flow.create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        // charge exists and is pending
        assert!(flow.show_pay_card());
        assert!(flow.pending_charge());
        // close the window: charge kept, polling stopped, intent preserved.
        flow.close_window();
        assert!(!flow.show_pay_card());
        assert!(!flow.is_polling());
        // a different amount while a charge is still pending must be blocked.
        let out = flow
            .create("5", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        assert!(!out.changed);
        assert!(out.notices.iter().any(|n| n.contains("still pending")));
        assert_eq!(api.create_count(), 1);
        // expire the charge via refresh -> finish_intent clears intent.
        api.state.lock().unwrap().get_status = vec!["expired".to_string()];
        let out = flow.refresh(1_000).await;
        assert!(out.stop_poll);
        // now that the old charge is terminal and intent cleared, a new one works.
        flow.create("5", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        assert_eq!(api.create_count(), 2);
    }

    #[tokio::test]
    async fn disabled_config_blocks_creation() {
        let api = MockApi::with(false);
        api.state.lock().unwrap().config = Some(json!({
            "enabled": false, "currency": "BRL", "minCents": 200, "maxCents": 200000,
            "presetsCents": [500]
        }));
        let mut flow = DonateFlow::new(api.clone(), store());
        flow.refresh_meta().await;
        let counter = Arc::new(AtomicUsize::new(0));
        let out = flow
            .create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        assert_eq!(api.create_count(), 0, "disabled config must not create");
        assert!(out.notices.iter().any(|n| n.contains("disabled")));
    }

    #[tokio::test]
    async fn invalid_amount_never_reaches_backend() {
        let api = MockApi::with(false);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        for bad in ["", "abc", "0", "-1", "1.99", "2000.01"] {
            flow.create(bad, "n", "m", 1_000, keyer(counter.clone()))
                .await;
        }
        assert_eq!(api.create_count(), 0);
    }

    #[tokio::test]
    async fn meta_refresh_parses_config_stats() {
        let api = MockApi::with(false);
        api.state.lock().unwrap().config = Some(json!({
            "enabled": true, "minCents": 200, "maxCents": 200000, "presetsCents": [500, 1000]
        }));
        api.state.lock().unwrap().stats = Some(json!({ "totalPaid": 1, "totalBrl": 2.0 }));
        let mut flow = DonateFlow::new(api, store());
        flow.refresh_meta().await;
        assert_eq!(flow.config().unwrap().presets_cents, vec![500, 1000]);
        assert_eq!(flow.stats().unwrap().total_paid, 1);
    }

    #[tokio::test]
    async fn startup_stats_refresh_hits_only_stats() {
        // the community card must cost one backend request, not one per endpoint.
        let api = MockApi::with(false);
        api.state.lock().unwrap().stats = Some(json!({ "totalPaid": 4, "totalBrl": 40.0 }));
        let mut flow = DonateFlow::new(api.clone(), store());
        flow.refresh_stats().await;
        assert_eq!(flow.stats().unwrap().total_paid, 4);
        let state = api.state.lock().unwrap();
        assert_eq!(state.stats_fetches, 1, "stats fetch once");
        assert_eq!(state.config_fetches, 0, "config must not load at startup");
    }

    // the worker loop is single-threaded, so "concurrent" clicks are serialized;
    // the in-flight guard additionally blocks any re-entrant create.
    #[tokio::test]
    async fn inflight_guard_blocks_a_reentrant_create() {
        let api = MockApi::with(false);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        // simulate a create already in flight.
        flow.inflight = true;
        let out = flow.create("2", "n", "m", 1_000, keyer(counter)).await;
        assert!(out.notices.iter().any(|n| n.contains("please wait")));
        assert_eq!(
            api.create_count(),
            0,
            "blocked call must not hit the backend"
        );
    }

    #[tokio::test]
    async fn stale_generation_cannot_touch_a_new_charge() {
        let api = MockApi::with(false);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        flow.create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        let old_gen = flow.begin_poll();
        // expire the charge so the intent clears.
        api.state.lock().unwrap().get_status = vec!["expired".to_string()];
        flow.refresh(1_000).await;
        // a new charge starts a new generation.
        flow.create("5", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        let new_gen = flow.begin_poll();
        assert_ne!(old_gen, new_gen);
        assert!(!flow.should_act(old_gen), "stale loop cannot act");
        assert!(flow.should_act(new_gen));
    }

    #[tokio::test]
    async fn refresh_then_close_keeps_charge_hidden() {
        let api = MockApi::with(false);
        let mut flow = DonateFlow::new(api.clone(), store());
        let counter = Arc::new(AtomicUsize::new(0));
        flow.create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        api.state.lock().unwrap().get_status = vec!["pending".to_string()];
        flow.refresh(1_000).await;
        let out = flow.close_window();
        assert!(out.stop_poll);
        // charge is retained for recovery, but the pay card is hidden.
        assert!(flow.charge().is_some());
        assert!(!flow.show_pay_card());
        assert!(!flow.is_polling());
    }

    #[tokio::test]
    async fn invalid_response_shape_is_handled_without_panic() {
        struct BadApi;
        impl DonateApi for BadApi {
            async fn create(&self, _body: Value) -> Result<Value, String> {
                Ok(json!("not-an-object"))
            }
            async fn get(&self, _id: &str) -> Result<Value, String> {
                Ok(json!(42))
            }
            async fn fetch_config(&self) -> Option<Value> {
                Some(json!({"garbage": true}))
            }
            async fn fetch_stats(&self) -> Option<Value> {
                Some(json!({"totalPaid": "x"}))
            }
        }
        let mut flow = DonateFlow::new(BadApi, store());
        let counter = Arc::new(AtomicUsize::new(0));
        let out = flow
            .create("2", "n", "m", 1_000, keyer(counter.clone()))
            .await;
        // an unusable body yields a charge with no id: polling must not start.
        assert!(flow.charge().is_none() || flow.charge().unwrap().id.is_empty());
        assert!(!flow.is_polling());
        let _ = out;
        // meta with malformed fields is ignored, not stored.
        flow.refresh_meta().await;
        assert!(flow.config().is_none());
        assert!(flow.stats().is_none());
    }
}
