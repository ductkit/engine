//! The truth log: every mutation, in order (spec section 2).

pub(crate) mod events;
pub(crate) mod store;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::delivery::{
    AbandonReason, AttemptOutcome, Deliveries, DeliveryRecord, Destinations, PreparedAttempt,
};
use crate::model::account::{self, AccountContent, AccountMeta};
use crate::rng::{RngStreams, SimRng};
use crate::stream::{self, SubscribeFilter, SubscribeOptions, Subscriber, Subscription};
use crate::stripe;
use crate::versions::{self, ApiVersion, Lookup};
use crate::{AccountApi, AccountKind, Config, Configuration, MockError, ObjectType, SimTime};

pub(crate) use events::{EventStore, Projector};

pub(crate) use store::ObjectStore;

/// Which account an object belongs to: `None` is the platform, `Some(acct_...)` a
/// connected account.
pub type Scope = Option<String>;

/// What kind of change a [`StateUpdate`] records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// Part of a subscription's initial snapshot (live object).
    Snapshot,
    Created,
    Updated,
    /// A product or price became `active: false`.
    Archived,
    /// A `status` change.
    StateChanged,
    Deleted,
}

/// The business action that caused a mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Cause {
    pub action: String,
    pub action_id: String,
}

/// Stripe events a mutation produced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EventRefs {
    pub snapshot: Vec<String>,
    pub thin: Vec<String>,
}

/// One truth-log entry: an object's full state after a mutation (spec section 10.3).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StateUpdate {
    /// Global, gap-free, starting at 1.
    pub seq: u64,
    pub at: SimTime,
    /// The scope the object lives in; `None` for the platform account. An Account
    /// object's own entries are platform scope (`None`), although its v1 events carry
    /// the account as their `EventInfo::account` label (spec 10.3).
    pub account: Option<String>,
    pub object_type: ObjectType,
    pub object_id: String,
    /// Per object, starting at 1.
    pub version: u64,
    pub kind: ChangeKind,
    pub state: Value,
    pub events: EventRefs,
    pub cause: Option<Cause>,
}

/// Authoritative state: current time, truth log and object store.
#[derive(Debug)]
pub(crate) struct Engine {
    now: SimTime,
    next_seq: u64,
    next_action: u64,
    log: Vec<StateUpdate>,
    /// One object store per account scope; the platform's is keyed `None`.
    stores: BTreeMap<Scope, ObjectStore>,
    /// The scope mutations and reads currently apply to.
    scope: Scope,
    subscribers: Vec<Subscriber>,
    projector: Projector,
    events: EventStore,
    destinations: Destinations,
    deliveries: Deliveries,
    /// Every account ever connected, in connection order.
    accounts: Vec<AccountMeta>,
    /// Draws account IDs.
    account_ids: SimRng,
    /// Per scope, the balance transactions each payout swept, in creation order (phase 8
    /// ruling P5). Derived truth: replay rebuilds it, so it is not exported.
    payouts: BTreeMap<Scope, BTreeMap<String, Vec<String>>>,
    /// Per scope, every balance transaction some payout swept.
    swept: BTreeMap<Scope, BTreeSet<String>>,
    /// Per scope, each credit note's line items, in creation order (phase 9 ruling Q8): a
    /// line item has no parent field. Derived truth, like `payouts`.
    credit_note_lines: BTreeMap<Scope, BTreeMap<String, Vec<String>>>,
    /// Whether the mutations being recorded are time-driven (a renewal, a settlement), not
    /// caused by an API request: their events name no request (calibration D.5).
    automatic: bool,
    /// Per scope and currency, the sums of `net` over its `available` and its `pending`
    /// balance transactions: the scope's balance (`GET /v1/balance`). Derived truth.
    balances: BTreeMap<Scope, BTreeMap<String, (i64, i64)>>,
    /// Per scope, the instant and snapshot event of its last `balance.available`.
    last_balance_event: BTreeMap<Scope, (SimTime, String)>,
    /// Per scope and payment intent, the invoice it pays and the `seq` of the invoice payment
    /// that says so. Derived truth; older API versions name the invoice on the intent and
    /// on its charges (spec section 7.5).
    intent_invoices: BTreeMap<Scope, HashMap<String, String>>,
    /// The account's default API version (`api_version`): what events are rendered at.
    default_version: ApiVersion,
}

impl Engine {
    pub(crate) fn new(start: SimTime, config: &Config, streams: &RngStreams) -> Self {
        // The platform application, present when `accounts.connect` is on.
        let application = config.accounts.connect.then(|| {
            account::platform_application(streams.stream("platform.application").id("ca"))
        });
        let mut projector = Projector::new(config, streams);
        projector.application = application;
        Engine {
            now: start,
            next_seq: 1,
            next_action: 1,
            log: Vec::new(),
            stores: BTreeMap::new(),
            scope: None,
            subscribers: Vec::new(),
            projector,
            events: EventStore::default(),
            destinations: Destinations::new(streams),
            deliveries: Deliveries::new(&config.webhooks, streams),
            accounts: Vec::new(),
            account_ids: streams.stream("accounts.ids"),
            payouts: BTreeMap::new(),
            swept: BTreeMap::new(),
            credit_note_lines: BTreeMap::new(),
            automatic: false,
            balances: BTreeMap::new(),
            last_balance_event: BTreeMap::new(),
            intent_invoices: BTreeMap::new(),
            default_version: ApiVersion::parse(&config.api_version).unwrap_or(ApiVersion::LATEST),
        }
    }

    /// The balance of `scope`, as `GET /v1/balance` serves it: per currency, the sum of
    /// `net` over its `available` balance transactions (payouts included, so what a payout
    /// swept is gone) and over its `pending` ones.
    pub(crate) fn balance(&self, scope: &Scope) -> stripe::Balance {
        let amounts = self.balances.get(scope);
        let side = |pick: fn(&(i64, i64)) -> i64| -> Vec<(String, i64)> {
            amounts
                .into_iter()
                .flatten()
                .map(|(currency, sums)| (currency.clone(), pick(sums)))
                .collect()
        };
        let source_types = |amount: i64| {
            Some(stripe::BalanceAmountBySourceType {
                bank_account: None,
                card: Some(amount),
                fpx: None,
            })
        };
        stripe::Balance {
            available: side(|s| s.0)
                .into_iter()
                .map(|(currency, amount)| stripe::BalanceAmountAvailable {
                    amount,
                    currency,
                    source_types: source_types(amount),
                })
                .collect(),
            connect_reserved: None,
            instant_available: None,
            issuing: None,
            livemode: false,
            object: stripe::BalanceObject::Balance,
            pending: side(|s| s.1)
                .into_iter()
                .map(|(currency, amount)| stripe::BalanceAmount {
                    amount,
                    currency,
                    source_types: source_types(amount),
                })
                .collect(),
            refund_and_dispute_prefunding: None,
        }
    }

    /// Keeps the scope's balance in step with a balance transaction's creation or change,
    /// and announces `balance.available` when the available side moved (calibration C.4):
    /// one event per scope and instant, whose object is the balance at the end of it.
    fn track_balance(&mut self, previous: Option<&Value>, update: &StateUpdate) {
        if update.object_type != ObjectType::BalanceTransaction {
            return;
        }
        let part = |v: &Value| -> Option<(String, bool, i64)> {
            Some((
                v["currency"].as_str()?.to_string(),
                v["status"] == "available",
                v["net"].as_i64()?,
            ))
        };
        let mut moved = false;
        let sums = self.balances.entry(self.scope.clone()).or_default();
        for (v, sign) in [(previous, -1), (Some(&update.state), 1)] {
            let Some((currency, available, net)) = v.and_then(part) else {
                continue;
            };
            let entry = sums.entry(currency).or_default();
            if available {
                entry.0 += sign * net;
                moved |= net != 0;
            } else {
                entry.1 += sign * net;
            }
        }
        // An account that has disconnected sends the platform nothing more.
        let gone = self
            .scope
            .as_ref()
            .is_some_and(|id| !self.account_meta(id).is_some_and(|m| m.connected));
        if !moved || gone {
            return;
        }
        let object =
            serde_json::to_value(self.balance(&self.scope.clone())).expect("a balance serializes");
        if let Some((at, event)) = self.last_balance_event.get(&self.scope)
            && *at == self.now
        {
            self.events.set_object(event, object);
            return;
        }
        let cause = update.cause.clone().expect("mutations have a cause");
        let related = events::Related {
            id: None,
            type_: "balance".to_string(),
            url: "/v1/balance".to_string(),
        };
        let id = self.automatically(|e| {
            e.emit_event(
                "balance.available",
                object,
                ObjectType::BalanceTransaction,
                &update.object_id,
                Some(related),
                &cause,
            )
        });
        self.last_balance_event
            .insert(self.scope.clone(), (self.now, id));
    }

    /// Runs `f` as time-driven work: the events it produces name no API request.
    pub(crate) fn automatically<R>(&mut self, f: impl FnOnce(&mut Engine) -> R) -> R {
        let previous = std::mem::replace(&mut self.automatic, true);
        let result = f(self);
        self.automatic = previous;
        result
    }

    /// Announces an event that has no mutation of its own (`invoice.upcoming`,
    /// `capability.updated`, `subscription_schedule.expiring`, ...), in the current scope.
    /// `object` is its `data.object`; the event is anchored to the stored object
    /// `(anchor_type, anchor_id)`, which must exist in the current scope. `related` is the
    /// thin twin's `related_object` (`None` for a snapshot-only event). Returns the snapshot
    /// event's ID.
    pub(crate) fn emit_event(
        &mut self,
        event_type: &str,
        object: Value,
        anchor_type: ObjectType,
        anchor_id: &str,
        related: Option<events::Related>,
        cause: &Cause,
    ) -> String {
        let anchor = self
            .latest(anchor_type, anchor_id)
            .unwrap_or_else(|| panic!("{event_type}: no {anchor_type:?} {anchor_id} to anchor to"));
        let label = if anchor_type == ObjectType::Account {
            Some(anchor_id.to_string())
        } else {
            self.scope.clone()
        };
        let event = events::AdhocEvent {
            event_type: event_type.to_string(),
            object,
            related,
            anchor_type,
            anchor_id: anchor_id.to_string(),
            anchor_version: anchor.version,
            anchor_seq: anchor.seq,
            scope: self.scope.clone(),
            label,
        };
        let request =
            (!self.automatic).then(|| self.projector.request_for(&cause.action_id, self.now));
        let (snapshot, thin) = self
            .projector
            .project_adhoc(self.now, event, request.as_ref());
        let mut id = String::new();
        for record in [snapshot, thin].into_iter().flatten() {
            if id.is_empty() {
                id = record.id.clone();
            }
            self.deliveries
                .schedule_for_event(&record, &self.destinations, self.default_version);
            self.events.push(record);
        }
        id
    }

    /// Records, in the current scope, that `payout` swept the balance transactions `swept`.
    /// A transaction is swept at most once.
    pub(crate) fn record_payout(&mut self, payout: &str, swept: Vec<String>) {
        let set = self.swept.entry(self.scope.clone()).or_default();
        for id in &swept {
            let fresh = set.insert(id.clone());
            debug_assert!(fresh, "{id} swept twice");
        }
        self.payouts
            .entry(self.scope.clone())
            .or_default()
            .insert(payout.to_string(), swept);
    }

    /// The balance transactions `payout` swept in `scope`, in creation order; empty for an
    /// unknown payout.
    pub(crate) fn payout_members(&self, scope: &Scope, payout: &str) -> &[String] {
        self.payouts
            .get(scope)
            .and_then(|p| p.get(payout))
            .map_or(&[], Vec::as_slice)
    }

    /// Records, in the current scope, the line items of `credit_note`, in creation order.
    pub(crate) fn record_credit_note_lines(&mut self, credit_note: &str, lines: Vec<String>) {
        let previous = self
            .credit_note_lines
            .entry(self.scope.clone())
            .or_default()
            .insert(credit_note.to_string(), lines);
        debug_assert!(previous.is_none(), "{credit_note} lines recorded twice");
    }

    /// The line items of `credit_note` in `scope`, in creation order; empty for an unknown
    /// note.
    pub(crate) fn credit_note_lines(&self, scope: &Scope, credit_note: &str) -> &[String] {
        self.credit_note_lines
            .get(scope)
            .and_then(|n| n.get(credit_note))
            .map_or(&[], Vec::as_slice)
    }

    /// Whether a payout in `scope` swept the balance transaction `txn`.
    pub(crate) fn swept(&self, scope: &Scope, txn: &str) -> bool {
        self.swept.get(scope).is_some_and(|s| s.contains(txn))
    }

    /// What the mock knows about an account ever connected.
    pub(crate) fn account_meta(&self, id: &str) -> Option<&AccountMeta> {
        self.accounts.iter().find(|a| a.id == id)
    }

    /// Every account ever connected, in connection order.
    pub(crate) fn account_metas(&self) -> &[AccountMeta] {
        &self.accounts
    }

    /// IDs of accounts that are still connected, in connection order.
    pub(crate) fn connected_ids(&self) -> Vec<String> {
        self.accounts
            .iter()
            .filter(|a| a.connected)
            .map(|a| a.id.clone())
            .collect()
    }

    /// Connects a new account to the platform now; returns its ID. Accounts live in
    /// the platform scope.
    pub(crate) fn connect_account(
        &mut self,
        api: AccountApi,
        kind: AccountKind,
        configurations: Vec<Configuration>,
        content: AccountContent,
    ) -> String {
        // Calibration J.8: `acct_` plus 16 characters, for every kind.
        let id = self.account_ids.id_len(ObjectType::Account.id_prefix(), 16);
        let now = self.now.unix_seconds();
        let acct = account::v1_account(&id, kind, now, &content);
        // Calibration A.35, D.11: every kind sends `account.application.authorized` (no thin
        // twin); a v2 account also sends its thin-only events, one per part that was set.
        let mut events = vec!["account.application.authorized".to_string()];
        if api == AccountApi::V2 {
            events.push("v2.core.account.created".to_string());
            events.push("v2.core.account[identity].updated".to_string());
            events.push("v2.core.account[defaults].updated".to_string());
            for c in &configurations {
                events.push(format!(
                    "v2.core.account[configuration.{}].updated",
                    c.as_str()
                ));
            }
        }
        let events: Vec<&str> = events.iter().map(String::as_str).collect();
        let cause = self.begin_action("connect_account");
        self.in_scope(None, |e| {
            e.create_obj(
                ObjectType::Account,
                id.clone(),
                &acct,
                cause.clone(),
                &events,
            );
            // Every kind but Standard also announces its capabilities becoming active.
            if kind != AccountKind::Standard {
                for capability in account::CAPABILITIES {
                    let object = serde_json::to_value(account::capability(&id, capability, now))
                        .expect("a capability serializes");
                    e.emit_event(
                        "capability.updated",
                        object,
                        ObjectType::Account,
                        &id,
                        Some(events::Related {
                            id: Some(capability.to_string()),
                            type_: "capability".to_string(),
                            url: format!("/v1/account/capabilities/{capability}"),
                        }),
                        &cause,
                    );
                }
            }
        });
        self.accounts.push(AccountMeta {
            id: id.clone(),
            api,
            kind,
            configurations,
            connected: true,
        });
        id
    }

    /// Disconnects an account now: a delete in the store. An unknown or already
    /// disconnected ID is `UnknownAccount`.
    pub(crate) fn disconnect_account(&mut self, id: &str) -> Result<(), MockError> {
        let api = self.connected_api(id)?;
        let events: &[&str] = match api {
            AccountApi::V1 => &["account.application.deauthorized"],
            AccountApi::V2 => &["account.application.deauthorized", "v2.core.account.closed"],
        };
        let tombstone = account::deleted_account(id);
        let cause = self.begin_action("disconnect_account");
        self.in_scope(None, |e| {
            e.delete(ObjectType::Account, id, &tombstone, cause, events)
        })?;
        if let Some(meta) = self.accounts.iter_mut().find(|a| a.id == id) {
            meta.connected = false;
        }
        Ok(())
    }

    /// Changes a connected account's fields now.
    pub(crate) fn update_account(
        &mut self,
        id: &str,
        content: AccountContent,
    ) -> Result<(), MockError> {
        let events = self.account_updated_events(id)?;
        self.update_account_with(id, |a| account::apply_content(a, &content), events)
    }

    /// The events announcing a change to a connected account's identity (name, email): V2
    /// accounts add the thin-only event of that part (calibration D.11: Stripe sends no
    /// plain `v2.core.account.updated`).
    pub(crate) fn account_updated_events(
        &self,
        id: &str,
    ) -> Result<&'static [&'static str], MockError> {
        Ok(match self.connected_api(id)? {
            AccountApi::V1 => &["account.updated"],
            AccountApi::V2 => &["account.updated", "v2.core.account[identity].updated"],
        })
    }

    /// The events announcing a change to a connected account's requirements.
    pub(crate) fn account_requirements_events(
        &self,
        id: &str,
    ) -> Result<&'static [&'static str], MockError> {
        Ok(match self.connected_api(id)? {
            AccountApi::V1 => &["account.updated"],
            AccountApi::V2 => &["account.updated", "v2.core.account[requirements].updated"],
        })
    }

    /// Changes a connected account with `f` now, in the platform scope, as an
    /// `account_update`; `events` announces the change (none for a silent one).
    pub(crate) fn update_account_with(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut stripe::Account),
        events: &[&str],
    ) -> Result<(), MockError> {
        self.connected_api(id)?;
        let cause = self.begin_action("account_update");
        self.in_scope(None, |e| {
            e.update_obj(
                ObjectType::Account,
                id,
                f,
                cause,
                ChangeKind::Updated,
                events,
            )
        })?;
        Ok(())
    }

    fn connected_api(&self, id: &str) -> Result<AccountApi, MockError> {
        self.accounts
            .iter()
            .find(|a| a.id == id && a.connected)
            .map(|a| a.api)
            .ok_or_else(|| MockError::UnknownAccount(id.to_string()))
    }

    /// Adds the configured destinations at the current time (after history).
    pub(crate) fn add_config_destinations(&mut self, config: &Config) {
        for c in &config.destinations {
            self.destinations
                .add(c.clone(), self.now)
                .expect("config destinations are validated");
        }
    }

    pub(crate) fn destinations(&self) -> &Destinations {
        &self.destinations
    }

    pub(crate) fn destinations_mut(&mut self) -> &mut Destinations {
        &mut self.destinations
    }

    pub(crate) fn events(&self) -> &EventStore {
        &self.events
    }

    /// Non-duplicate deliveries of the event that have not succeeded.
    pub(crate) fn pending_webhooks(&self, event_id: &str) -> usize {
        self.deliveries.pending_for_event(event_id)
    }

    /// The earliest queued delivery attempt.
    pub(crate) fn next_delivery_due(&self) -> Option<SimTime> {
        self.deliveries.next_due()
    }

    /// Attempts due at the earliest due time `<= upto`, marked in flight. A snapshot event
    /// is sent in the shape of its destination's API version.
    pub(crate) fn due_batch(&mut self, upto: SimTime) -> Option<(SimTime, Vec<PreparedAttempt>)> {
        let (due, mut batch) = self
            .deliveries
            .due_batch(upto, &self.events, &self.destinations)?;
        for attempt in &mut batch {
            let version = self.destination_version(&attempt.destination_id);
            if attempt.thin || version.is_latest() {
                continue;
            }
            let record = self
                .events
                .get(&attempt.event_id)
                .expect("delivered events are stored");
            let stored: Value =
                serde_json::from_slice(&attempt.body).expect("a delivery body is JSON");
            let body = versions::event_at(self, record, stored, version);
            attempt.body = serde_json::to_vec(&body).expect("JSON serializes");
        }
        Some((due, batch))
    }

    /// The account's default API version.
    pub(crate) fn default_version(&self) -> ApiVersion {
        self.default_version
    }

    /// The API version the snapshot destination `id` is sent events at: its own, else the
    /// account's default.
    pub(crate) fn destination_version(&self, id: &str) -> ApiVersion {
        self.destinations
            .get(id)
            .and_then(|d| d.info.api_version.as_deref())
            .and_then(ApiVersion::parse)
            .unwrap_or(self.default_version)
    }

    /// Reads objects of `scope` for a version change: as they are now, or (`upto`) as they
    /// were after the truth-log entry of that `seq`.
    pub(crate) fn lookup(&self, scope: Scope, upto: Option<u64>) -> Lookup<'_> {
        Lookup::new(self, scope, upto)
    }

    /// The invoice the payment intent `intent` of `scope` pays.
    pub(crate) fn invoice_of_intent(&self, scope: &Scope, intent: &str) -> Option<&str> {
        self.intent_invoices
            .get(scope)?
            .get(intent)
            .map(String::as_str)
    }

    /// The truth-log entry of the event's object before the mutation the event announces;
    /// `None` for an event of a creation, or one with no mutation of its own.
    pub(crate) fn state_before(&self, r: &events::EventRecord) -> Option<&StateUpdate> {
        let stored = self.store_in(&r.scope)?.get(r.object_type, &r.object_id)?;
        let before = usize::try_from(r.object_version).ok()?.checked_sub(2)?;
        stored.versions.get(before).map(|&pos| &self.log[pos])
    }

    /// The `seq` of the last truth-log entry at or before `at` (0 if there is none).
    pub(crate) fn seq_at(&self, at: SimTime) -> u64 {
        self.log.partition_point(|u| u.at <= at) as u64
    }

    /// Logs a finished attempt at `now`.
    pub(crate) fn record_outcome(
        &mut self,
        a: &PreparedAttempt,
        outcome: AttemptOutcome,
        elapsed_ms: u64,
        now: SimTime,
    ) {
        let latest_version = self
            .events
            .get(&a.event_id)
            .and_then(|ev| self.store_in(&ev.scope)?.get(ev.object_type, &ev.object_id))
            .map_or(a.object_version, |o| o.latest.version);
        self.deliveries.record_outcome(
            a,
            outcome,
            elapsed_ms,
            now,
            latest_version,
            &mut self.destinations,
        );
    }

    /// Enables or disables a destination; disabling abandons its queued deliveries.
    pub(crate) fn set_destination_enabled(
        &mut self,
        id: &str,
        enabled: bool,
    ) -> Result<(), MockError> {
        let d = self.destinations.get_mut(id)?;
        if d.info.enabled == enabled {
            return Ok(());
        }
        d.info.enabled = enabled;
        d.first_failure_since_success = None;
        if !enabled {
            self.deliveries.abandon_for_destination(
                id,
                AbandonReason::DestinationDisabled,
                self.now,
            );
        }
        Ok(())
    }

    /// Removes a destination and abandons its queued deliveries.
    pub(crate) fn remove_destination(&mut self, id: &str) -> Result<(), MockError> {
        self.destinations.remove(id)?;
        self.deliveries
            .abandon_for_destination(id, AbandonReason::DestinationRemoved, self.now);
        Ok(())
    }

    /// Quiesce support: retries go to `now`, every queued attempt is due now and
    /// every event is visible now.
    pub(crate) fn begin_quiesce(&mut self) {
        self.deliveries.quiescing = true;
        self.events.flush_visibility(self.now);
    }

    pub(crate) fn end_quiesce(&mut self) {
        self.deliveries.quiescing = false;
    }

    pub(crate) fn rush_deliveries(&mut self) {
        self.deliveries.rush_all(self.now);
    }

    pub(crate) fn has_pending_deliveries(&self) -> bool {
        self.deliveries.has_pending()
    }

    pub(crate) fn webhooks_config(&self) -> &crate::WebhooksConfig {
        &self.deliveries.config
    }

    pub(crate) fn set_webhooks_config(&mut self, c: crate::WebhooksConfig) {
        self.deliveries.config = c;
    }

    pub(crate) fn delivery_log(&self) -> &[DeliveryRecord] {
        self.deliveries.log()
    }

    pub(crate) fn retention_ms(&self) -> i64 {
        self.projector.retention_ms
    }

    pub(crate) fn projector(&self) -> &Projector {
        &self.projector
    }

    pub(crate) fn projector_mut(&mut self) -> &mut Projector {
        &mut self.projector
    }

    pub(crate) fn now(&self) -> SimTime {
        self.now
    }

    pub(crate) fn set_now(&mut self, t: SimTime) {
        debug_assert!(t >= self.now, "time moved backwards");
        self.now = t;
    }

    /// The number the next `begin_action` takes.
    pub(crate) fn action_mark(&self) -> u64 {
        self.next_action
    }

    /// Gives back action numbers taken since `mark` by a call that failed before
    /// mutating anything, so the failure leaves no trace in later causes.
    pub(crate) fn rewind_actions(&mut self, mark: u64) {
        self.next_action = mark;
    }

    /// Starts a business action; all its mutations share the returned cause.
    pub(crate) fn begin_action(&mut self, name: &str) -> Cause {
        let n = self.next_action;
        self.next_action += 1;
        Cause {
            action: name.to_string(),
            action_id: format!("act_{n}"),
        }
    }

    /// Creates an object from raw JSON, announcing `events` (snapshot event types; may be
    /// empty). Private to `engine`: everything else writes through
    /// [`create_obj`](Self::create_obj), so only generated types reach the store.
    fn create_raw(
        &mut self,
        t: ObjectType,
        id: String,
        state: Value,
        cause: Cause,
        events: &[&str],
    ) -> StateUpdate {
        let created = state["created"].as_i64().unwrap_or(self.now.unix_seconds());
        let update = self.record(t, id, 1, ChangeKind::Created, state, cause, None, events);
        let pos = self.log.len() - 1;
        self.store_mut().insert(update.clone(), created, pos);
        self.notify(&update);
        self.track_balance(None, &update);
        if t == ObjectType::InvoicePayment
            && let Some(intent) = update.state["payment"]["payment_intent"].as_str()
            && let Some(invoice) = update.state["invoice"].as_str()
        {
            self.intent_invoices
                .entry(self.scope.clone())
                .or_default()
                .insert(intent.to_string(), invoice.to_string());
        }
        update
    }

    /// Applies `f` to the object's raw state; records nothing if the state is unchanged.
    /// `kind` is `Updated`, `Archived` or `StateChanged`. Private to `engine`: everything else
    /// writes through [`update_obj`](Self::update_obj).
    #[allow(clippy::too_many_arguments)] // every argument is part of the entry
    fn update_raw(
        &mut self,
        t: ObjectType,
        id: &str,
        f: impl FnOnce(&mut Value),
        cause: Cause,
        kind: ChangeKind,
        events: &[&str],
    ) -> Result<Option<StateUpdate>, MockError> {
        debug_assert!(matches!(
            kind,
            ChangeKind::Updated | ChangeKind::Archived | ChangeKind::StateChanged
        ));
        let latest = self.live(t, id)?;
        let mut state = latest.state.clone();
        f(&mut state);
        if state == latest.state {
            return Ok(None);
        }
        let version = latest.version + 1;
        let previous = latest.state.clone();
        let update = self.record(
            t,
            id.to_string(),
            version,
            kind,
            state,
            cause,
            Some(previous.clone()),
            events,
        );
        let pos = self.log.len() - 1;
        self.store_mut().replace(update.clone(), pos);
        self.notify(&update);
        self.track_balance(Some(&previous), &update);
        Ok(Some(update))
    }

    /// Creates a typed object, announcing `events` (snapshot event types; may be empty): the
    /// generated struct is the only way in.
    pub(crate) fn create_obj<T: Serialize>(
        &mut self,
        t: ObjectType,
        id: String,
        obj: &T,
        cause: Cause,
        events: &[&str],
    ) -> StateUpdate {
        let state = serde_json::to_value(obj)
            .unwrap_or_else(|e| panic!("{t:?} {id}: object does not serialize: {e}"));
        self.create_raw(t, id, state, cause, events)
    }

    /// Updates through the typed object: the latest state is deserialized into `T`, `f`
    /// changes it, and the result is stored; records nothing if the state is unchanged.
    /// `kind` is `Updated`, `Archived` or `StateChanged`. A state that does not deserialize
    /// is a bug in the mock, so it panics with the type, the ID and the path.
    #[allow(clippy::too_many_arguments)] // every argument is part of the entry
    pub(crate) fn update_obj<T: Serialize + DeserializeOwned>(
        &mut self,
        t: ObjectType,
        id: &str,
        f: impl FnOnce(&mut T),
        cause: Cause,
        kind: ChangeKind,
        events: &[&str],
    ) -> Result<Option<StateUpdate>, MockError> {
        self.update_raw(
            t,
            id,
            |state| {
                let mut obj: T = serde_path_to_error::deserialize(&*state).unwrap_or_else(|e| {
                    panic!(
                        "{t:?} {id}: stored state is not a valid object at {}: {}",
                        e.path(),
                        e.inner()
                    )
                });
                f(&mut obj);
                *state = serde_json::to_value(&obj)
                    .unwrap_or_else(|e| panic!("{t:?} {id}: object does not serialize: {e}"));
            },
            cause,
            kind,
            events,
        )
    }

    /// The object's latest state as `T`; `None` if it does not exist. Panics, like
    /// [`update_obj`](Self::update_obj), if the stored state is not a valid `T`.
    pub(crate) fn latest_obj<T: DeserializeOwned>(&self, t: ObjectType, id: &str) -> Option<T> {
        let latest = self.latest(t, id)?;
        Some(
            serde_path_to_error::deserialize(&latest.state).unwrap_or_else(|e| {
                panic!(
                    "{t:?} {id}: stored state is not a valid object at {}: {}",
                    e.path(),
                    e.inner()
                )
            }),
        )
    }

    /// Deletes an object; `tombstone` (a generated `Deleted*` struct, or the `{deleted, id,
    /// object}` shape where the schema has none) becomes its last state.
    pub(crate) fn delete(
        &mut self,
        t: ObjectType,
        id: &str,
        tombstone: &impl Serialize,
        cause: Cause,
        events: &[&str],
    ) -> Result<StateUpdate, MockError> {
        let tombstone = serde_json::to_value(tombstone)
            .unwrap_or_else(|e| panic!("{t:?} {id}: tombstone does not serialize: {e}"));
        let latest = self.live(t, id)?;
        let version = latest.version + 1;
        let previous = latest.state.clone();
        let update = self.record(
            t,
            id.to_string(),
            version,
            ChangeKind::Deleted,
            tombstone,
            cause,
            Some(previous),
            events,
        );
        let pos = self.log.len() - 1;
        self.store_mut().replace(update.clone(), pos);
        self.notify(&update);
        Ok(update)
    }

    /// Creates `id` from raw JSON, announcing nothing: for tests outside this module that
    /// need an object without building its generated struct.
    #[cfg(test)]
    pub(crate) fn create_json_for_test(&mut self, t: ObjectType, id: &str, state: Value) {
        let cause = self.begin_action("test");
        self.create_raw(t, id.to_string(), state, cause, &[]);
    }

    /// The object's latest version with `at <= at`; `None` if it did not exist yet.
    #[cfg(test)]
    pub(crate) fn as_of(&self, t: ObjectType, id: &str, at: SimTime) -> Option<&StateUpdate> {
        self.as_of_in(&self.scope, t, id, at)
    }

    /// Like [`as_of`](Self::as_of), reading the object in `scope`.
    pub(crate) fn as_of_in(
        &self,
        scope: &Scope,
        t: ObjectType,
        id: &str,
        at: SimTime,
    ) -> Option<&StateUpdate> {
        self.store_in(scope)?
            .get(t, id)?
            .versions
            .iter()
            .rev()
            .map(|&pos| &self.log[pos])
            .find(|u| u.at <= at)
    }

    pub(crate) fn latest(&self, t: ObjectType, id: &str) -> Option<&StateUpdate> {
        self.store().get(t, id).map(|o| &o.latest)
    }

    pub(crate) fn log(&self) -> &[StateUpdate] {
        &self.log
    }

    /// The current scope's store (an empty one if the scope has no objects yet).
    pub(crate) fn store(&self) -> &ObjectStore {
        self.scope_store(&self.scope)
    }

    /// `scope`'s store, or an empty one if it has no objects yet.
    pub(crate) fn scope_store(&self, scope: &Scope) -> &ObjectStore {
        static EMPTY: OnceLock<ObjectStore> = OnceLock::new();
        self.store_in(scope)
            .unwrap_or_else(|| EMPTY.get_or_init(ObjectStore::default))
    }

    pub(crate) fn store_in(&self, scope: &Scope) -> Option<&ObjectStore> {
        self.stores.get(scope)
    }

    fn store_mut(&mut self) -> &mut ObjectStore {
        self.stores.entry(self.scope.clone()).or_default()
    }

    pub(crate) fn scope(&self) -> &Scope {
        &self.scope
    }

    /// Runs `f` with `scope` as the current scope, then restores the previous one.
    pub(crate) fn in_scope<R>(&mut self, scope: Scope, f: impl FnOnce(&mut Engine) -> R) -> R {
        let previous = std::mem::replace(&mut self.scope, scope);
        let result = f(self);
        self.scope = previous;
        result
    }

    fn live(&self, t: ObjectType, id: &str) -> Result<&StateUpdate, MockError> {
        match self.store().get(t, id) {
            None => Err(MockError::NoSuchObject {
                object_type: t,
                id: id.to_string(),
            }),
            Some(o) if o.deleted => Err(MockError::Deleted {
                object_type: t,
                id: id.to_string(),
            }),
            Some(o) => Ok(&o.latest),
        }
    }

    #[allow(clippy::too_many_arguments)] // private helper; every field is part of the entry
    fn record(
        &mut self,
        t: ObjectType,
        id: String,
        version: u64,
        kind: ChangeKind,
        state: Value,
        cause: Cause,
        previous: Option<Value>,
        events: &[&str],
    ) -> StateUpdate {
        let mut update = StateUpdate {
            seq: self.next_seq,
            at: self.now,
            account: self.scope.clone(),
            object_type: t,
            object_id: id,
            version,
            kind,
            state,
            events: EventRefs::default(),
            cause: Some(cause),
        };
        self.next_seq += 1;
        // Events are attributed to the API request of their action instant, unless the
        // change is time-driven (calibration D.5).
        let request = (!events.is_empty() && !self.automatic).then(|| {
            let action = update.cause.as_ref().map_or("", |c| c.action_id.as_str());
            self.projector.request_for(action, self.now)
        });
        let pairs = self
            .projector
            .project(&update, previous.as_ref(), events, request.as_ref());
        for (snapshot, thin) in pairs {
            if let Some(snapshot) = snapshot {
                update.events.snapshot.push(snapshot.id.clone());
                self.deliveries.schedule_for_event(
                    &snapshot,
                    &self.destinations,
                    self.default_version,
                );
                self.events.push(snapshot);
            }
            if let Some(thin) = thin {
                update.events.thin.push(thin.id.clone());
                self.deliveries
                    .schedule_for_event(&thin, &self.destinations, self.default_version);
                self.events.push(thin);
            }
        }
        self.log.push(update.clone());
        update
    }

    /// Snapshot plus registration, atomically (the caller holds the sim lock).
    pub(crate) fn subscribe(
        &mut self,
        filter: SubscribeFilter,
        options: &SubscribeOptions,
    ) -> Subscription {
        let snapshot = self
            .stores
            .iter()
            .filter(|(scope, _)| filter.matches_scope(scope))
            .flat_map(|(_, store)| {
                let mut types: Vec<ObjectType> = store
                    .all_types()
                    .into_iter()
                    .filter(|t| filter.matches(*t))
                    .collect();
                types.sort();
                types.into_iter().flat_map(|t| store.in_creation_order(t))
            })
            .map(|o| StateUpdate {
                kind: if o.deleted {
                    ChangeKind::Deleted
                } else {
                    ChangeKind::Snapshot
                },
                events: EventRefs::default(),
                cause: None,
                ..o.latest.clone()
            })
            .collect();
        let (subscriber, subscription) = stream::pair(filter, options, snapshot);
        self.subscribers.push(subscriber);
        subscription
    }

    /// Latest state of every live object matching `filter`, per scope (platform
    /// first) and type, in creation order. Types without live objects are omitted.
    pub(crate) fn dump_state(&self, filter: &SubscribeFilter) -> Value {
        let scopes: Vec<Value> = self
            .stores
            .iter()
            .filter(|(scope, _)| filter.matches_scope(scope))
            .map(|(scope, store)| {
                let mut objects = serde_json::Map::new();
                for t in ObjectType::ALL.into_iter().filter(|t| filter.matches(*t)) {
                    let live: Vec<Value> = store
                        .in_creation_order(t)
                        .into_iter()
                        .filter(|o| !o.deleted)
                        .map(|o| o.latest.state.clone())
                        .collect();
                    if !live.is_empty() {
                        objects.insert(t.serde_name(), Value::Array(live));
                    }
                }
                serde_json::json!({"account": scope, "objects": objects})
            })
            .collect();
        serde_json::json!({"at": self.now, "scopes": scopes})
    }

    /// Ends every subscription (used on shutdown).
    pub(crate) fn clear_subscribers(&mut self) {
        self.subscribers.clear();
    }

    /// Offers the update to every subscriber without waiting; drops lagging or closed ones.
    fn notify(&mut self, update: &StateUpdate) {
        self.subscribers.retain(|s| s.offer(update));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_engine() -> Engine {
        Engine::new(SimTime(0), &Config::default(), &RngStreams::new(0))
    }

    fn cust(id: &str, created: i64) -> Value {
        json!({"id": id, "object": "customer", "created": created, "email": null})
    }

    #[test]
    fn update_obj_round_trips_a_customer() {
        use crate::stripe::Customer;
        let mut e = test_engine();
        let c = e.begin_action("t");
        let customer: Customer = serde_json::from_value(json!({
            "id": "cus_a", "object": "customer", "created": 1, "livemode": false, "name": null
        }))
        .unwrap();
        e.create_obj(
            ObjectType::Customer,
            "cus_a".into(),
            &customer,
            c.clone(),
            &[],
        );
        let u = e
            .update_obj::<Customer>(
                ObjectType::Customer,
                "cus_a",
                |c| c.name = Some(Some("Ada".into())),
                c.clone(),
                ChangeKind::Updated,
                &[],
            )
            .unwrap()
            .unwrap();
        assert_eq!(u.state["name"], "Ada");
        let back: Customer = e.latest_obj(ObjectType::Customer, "cus_a").unwrap();
        assert_eq!(back.name, Some(Some("Ada".to_string())));
        let same = e
            .update_obj::<Customer>(
                ObjectType::Customer,
                "cus_a",
                |_| {},
                c,
                ChangeKind::Updated,
                &[],
            )
            .unwrap();
        assert!(same.is_none());
        assert!(
            e.latest_obj::<Customer>(ObjectType::Customer, "cus_zz")
                .is_none()
        );
    }

    #[test]
    fn as_of_picks_version_at_time() {
        let mut e = test_engine();
        let c = e.begin_action("t");
        e.set_now(SimTime(1_000));
        e.create_raw(
            ObjectType::Customer,
            "cus_a".into(),
            cust("cus_a", 1),
            c.clone(),
            &[],
        );
        for (t, name) in [(11_000, "two"), (21_000, "three")] {
            e.set_now(SimTime(t));
            e.update_raw(
                ObjectType::Customer,
                "cus_a",
                |v| v["name"] = json!(name),
                c.clone(),
                ChangeKind::Updated,
                &[],
            )
            .unwrap();
        }
        let version = |at: i64| {
            e.as_of(ObjectType::Customer, "cus_a", SimTime(at))
                .map(|u| u.version)
        };
        assert_eq!(version(6_000), Some(1));
        assert_eq!(version(11_000), Some(2));
        assert_eq!(version(26_000), Some(3));
        assert_eq!(version(500), None);
        assert_eq!(
            e.as_of(ObjectType::Customer, "cus_zz", SimTime(26_000))
                .map(|u| u.version),
            None
        );
    }

    #[test]
    fn seq_and_versions() {
        let mut e = test_engine();
        let c = e.begin_action("t");
        let a = e.create_raw(
            ObjectType::Customer,
            "cus_a".into(),
            cust("cus_a", 0),
            c.clone(),
            &["customer.created"],
        );
        let b = e
            .update_raw(
                ObjectType::Customer,
                "cus_a",
                |v| v["email"] = json!("x@example.com"),
                c.clone(),
                ChangeKind::Updated,
                &["customer.updated"],
            )
            .unwrap()
            .unwrap();
        let d = e
            .delete(
                ObjectType::Customer,
                "cus_a",
                &json!({"id": "cus_a", "object": "customer", "deleted": true}),
                c,
                &["customer.deleted"],
            )
            .unwrap();
        assert_eq!((a.seq, b.seq, d.seq), (1, 2, 3));
        assert_eq!((a.version, b.version, d.version), (1, 2, 3));
        assert_eq!(
            (a.kind, b.kind, d.kind),
            (
                ChangeKind::Created,
                ChangeKind::Updated,
                ChangeKind::Deleted
            )
        );
        assert_eq!(e.log().len(), 3);
        assert!(
            e.store()
                .get(ObjectType::Customer, "cus_a")
                .unwrap()
                .deleted
        );
        assert!(e.store().live_ids(ObjectType::Customer).is_empty());
    }

    #[test]
    fn noop_update_records_nothing() {
        let mut e = test_engine();
        let c = e.begin_action("t");
        e.create_raw(
            ObjectType::Customer,
            "cus_a".into(),
            cust("cus_a", 0),
            c.clone(),
            &["customer.created"],
        );
        assert_eq!(
            e.update_raw(
                ObjectType::Customer,
                "cus_a",
                |_| {},
                c,
                ChangeKind::Updated,
                &["customer.updated"]
            )
            .unwrap(),
            None
        );
        assert_eq!(e.log().len(), 1);
    }

    #[test]
    fn mutating_deleted_or_missing_errors() {
        let mut e = test_engine();
        let c = e.begin_action("t");
        assert!(matches!(
            e.update_raw(
                ObjectType::Customer,
                "cus_x",
                |_| {},
                c.clone(),
                ChangeKind::Updated,
                &["customer.updated"]
            ),
            Err(MockError::NoSuchObject { .. })
        ));
        e.create_raw(
            ObjectType::Customer,
            "cus_a".into(),
            cust("cus_a", 0),
            c.clone(),
            &["customer.created"],
        );
        e.delete(
            ObjectType::Customer,
            "cus_a",
            &json!({}),
            c.clone(),
            &["customer.deleted"],
        )
        .unwrap();
        assert!(matches!(
            e.delete(
                ObjectType::Customer,
                "cus_a",
                &json!({}),
                c,
                &["customer.deleted"]
            ),
            Err(MockError::Deleted { .. })
        ));
        assert_eq!(e.log().len(), 2);
    }

    #[test]
    fn list_order_breaks_ties_by_creation() {
        let mut e = test_engine();
        let c = e.begin_action("t");
        // `created` never decreases in creation order (it is always "now").
        for (id, t) in [("cus_1", 5), ("cus_2", 5), ("cus_3", 6)] {
            e.create_raw(
                ObjectType::Customer,
                id.into(),
                cust(id, t),
                c.clone(),
                &["customer.created"],
            );
        }
        let ids: Vec<_> = e
            .store()
            .list_order(ObjectType::Customer)
            .iter()
            .map(|o| o.latest.object_id.clone())
            .collect();
        assert_eq!(ids, ["cus_3", "cus_2", "cus_1"]);
    }

    fn make_customer(e: &mut Engine, id: &str) {
        let c = e.begin_action("t");
        e.create_raw(
            ObjectType::Customer,
            id.into(),
            cust(id, 0),
            c,
            &["customer.created"],
        );
    }

    #[test]
    fn scoped_writes_are_isolated() {
        let mut e = test_engine();
        make_customer(&mut e, "cus_p");
        e.in_scope(Some("acct_1".into()), |e| make_customer(e, "cus_c"));
        assert!(e.latest(ObjectType::Customer, "cus_p").is_some());
        assert!(e.latest(ObjectType::Customer, "cus_c").is_none());
        e.in_scope(Some("acct_1".into()), |e| {
            assert!(e.latest(ObjectType::Customer, "cus_c").is_some());
            assert!(e.latest(ObjectType::Customer, "cus_p").is_none());
        });
        let accounts: Vec<_> = e.log().iter().map(|u| u.account.clone()).collect();
        assert_eq!(accounts, [None, Some("acct_1".to_string())]);
    }

    #[test]
    fn in_scope_restores() {
        let mut e = test_engine();
        e.in_scope(Some("a".into()), |e| {
            assert_eq!(e.scope(), &Some("a".to_string()));
            e.in_scope(Some("b".into()), |e| {
                assert_eq!(e.scope(), &Some("b".to_string()));
            });
            assert_eq!(e.scope(), &Some("a".to_string()));
        });
        assert_eq!(e.scope(), &None);
    }

    #[test]
    fn connected_event_payloads_carry_account() {
        let mut e = test_engine();
        make_customer(&mut e, "cus_p");
        e.in_scope(Some("acct_1".into()), |e| make_customer(e, "cus_c"));
        let payload = |id: &str, format: events::EventFormat| {
            let r = e
                .events()
                .all()
                .iter()
                .find(|r| r.object_id == id && r.format == format)
                .unwrap();
            r.payload.clone()
        };
        let snap = payload("cus_c", events::EventFormat::Snapshot);
        assert_eq!(snap["account"], "acct_1");
        // Calibration D.6: stored events carry the path `{platform}/{account}`.
        let platform = e.projector.platform_account.clone();
        assert_eq!(snap["context"], format!("{platform}/acct_1"));
        let thin = payload("cus_c", events::EventFormat::Thin);
        assert_eq!(thin["context"], format!("{platform}/acct_1"));
        let snap = payload("cus_p", events::EventFormat::Snapshot);
        assert!(snap.get("account").is_none());
        assert!(snap.get("context").is_none());
        let thin = payload("cus_p", events::EventFormat::Thin);
        assert_eq!(thin["context"], platform.as_str());
        let rec = e
            .events()
            .all()
            .iter()
            .find(|r| r.object_id == "cus_c")
            .unwrap();
        assert_eq!(rec.scope, Some("acct_1".to_string()));
        assert_eq!(rec.account, Some("acct_1".to_string()));
    }

    #[test]
    fn as_of_is_scoped() {
        let mut e = test_engine();
        e.in_scope(Some("acct_1".into()), |e| make_customer(e, "cus_c"));
        let at = SimTime(1_000);
        assert!(e.as_of(ObjectType::Customer, "cus_c", at).is_none());
        e.in_scope(Some("acct_1".into()), |e| {
            assert!(e.as_of(ObjectType::Customer, "cus_c", at).is_some());
        });
    }

    #[test]
    fn credit_note_lines_are_kept_per_scope() {
        let mut e = test_engine();
        e.record_credit_note_lines("cn_1", vec!["cnli_1".into(), "cnli_2".into()]);
        e.in_scope(Some("acct_1".into()), |e| {
            e.record_credit_note_lines("cn_1", vec!["cnli_3".into()]);
        });
        assert_eq!(e.credit_note_lines(&None, "cn_1"), ["cnli_1", "cnli_2"]);
        assert_eq!(
            e.credit_note_lines(&Some("acct_1".into()), "cn_1"),
            ["cnli_3"]
        );
        assert!(e.credit_note_lines(&None, "cn_2").is_empty());
        assert!(
            e.credit_note_lines(&Some("acct_2".into()), "cn_1")
                .is_empty()
        );
    }

    #[test]
    fn begin_action_ids() {
        let mut e = test_engine();
        assert_eq!(e.begin_action("a").action_id, "act_1");
        assert_eq!(e.begin_action("b").action_id, "act_2");
    }
}
