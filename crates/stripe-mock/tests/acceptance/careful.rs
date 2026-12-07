//! The careful consumer: the reference for what following Stripe's documented contract
//! means. Its rules, each with the hazard it answers:
//!
//! 1. **Backfill every list, a later copy winning** (pagination writes; a cursor is a
//!    position). An object created behind the cursor during the pass is learnt from its
//!    event (rule 2). Subscriptions are listed with `status=all`: the default hides canceled
//!    ones.
//! 2. **An event is a hint, never data.** A thin event says which object changed; the
//!    consumer fetches `related_object.url` in the event's scope (`Stripe-Context` from its
//!    `context`, the bare account ID in a delivery of a connected account's event, absent on
//!    the platform's) and stores what the fetch returns. So a
//!    late retry, a duplicate, a reordered delivery or a webhook that arrives before its
//!    event is listed all lead to the same fetch of the current object, whatever order they
//!    come in; a retry's outdated body is never read.
//! 3. **Gone is a stub or a 404.** A fetch answering `deleted: true` (a customer) or 404 (a
//!    product, a draft invoice) removes the object. A subscription's `*.deleted` event means
//!    canceled, and the fetch returns it, canceled: it stays.
//! 4. **Hints are coalesced per object within a drain**: one fetch, after every hint of the
//!    batch is in, is as new as one per hint.
//! 5. **A fetch can be stale, and nothing in the body says so.** Stripe objects carry no
//!    version, so a stale read cannot be told from a fresh one, and a fetch may put an
//!    older body over a newer one. The consumer does not guess with timestamps, so under
//!    stale reads it is only eventually right: a stale fetch can regress its copy (an older
//!    body, a deleted object back, a new one missing) until the re-list. Once the mock is
//!    settled, when every read returns the latest truth, it re-lists everything and
//!    replaces its copy (`relist`). The same re-list catches changes no event announces
//!    (silent changes, rule 6). Before the re-list, every difference from the truth is a
//!    stale read or a silent change (the main acceptance test checks this).
//! 6. **Not every change has an event.** Silent changes (an invoice's
//!    `webhooks_delivered_at`) send no hint; only the re-list sees them. Of the compared
//!    types, every announced change has a thin event: the snapshot-only types
//!    (`invoice.upcoming`, `account.application.*`) write no compared object.
//! 7. **An embedded object is a copy.** A body can embed other objects whole (a
//!    subscription's items embed their `price`), rendered as they are now: a price's update
//!    changes the subscription's body, and no event of the subscription says so. So a hint
//!    about an object is also a hint about every stored object that embeds it, in the same
//!    scope, and those are fetched again too.
//! 8. **A draft invoice shows its customer as it is now.** A draft's `customer_name` is the
//!    customer's current name (calibration T.11), and its `customer_email` the current email
//!    (the API reference; otherwise assumed). The mock sends no invoice event when they
//!    change (assumed: T.11 did not read whether Stripe sends one). So a hint about a
//!    customer is also a hint about every stored draft invoice of that customer, fetched
//!    again too.

use std::collections::{BTreeMap, BTreeSet};

use ductkit_stripe_mock::{AccountId, ObjectKey, ObjectType};
use serde_json::Value;

use crate::client::{Client, Scope};
use crate::compare::{COMPARED, Target, compared_type};
use crate::hooks::Hooks;

pub struct Careful {
    pub target: Target,
    hooks: Hooks,
    /// How many hints it has taken, and how many fetches it made.
    pub hints: u64,
    pub fetches: u64,
    /// The stored draft invoices fetched again for a hint about their customer (rule 8).
    pub draft_refetches: u64,
    /// Per object, the `Request-Id` of the last read that stored or removed it: a backfill
    /// page or a fetch.
    pub last_read: BTreeMap<ObjectKey, String>,
    /// The scope of a delivery without `context`.
    platform: AccountId,
}

impl Careful {
    pub fn new(hooks: Hooks, platform: AccountId) -> Careful {
        Careful {
            target: Target::new(),
            hooks,
            hints: 0,
            fetches: 0,
            draft_refetches: 0,
            last_read: BTreeMap::new(),
            platform,
        }
    }

    /// Rule 1.
    pub async fn backfill(&mut self, c: &Client, scopes: &[Scope]) {
        self.target.clear();
        for (k, (obj, request_id)) in c.backfill(scopes).await {
            self.last_read.insert(k.clone(), request_id);
            self.target.insert(k, obj);
        }
    }

    /// Rules 2 to 4, 7 and 8: takes the thin events received, and fetches once each object
    /// they name, each stored object that embeds one of those, and each stored draft invoice
    /// of a customer they name.
    pub async fn tick(&mut self, c: &Client) {
        let mut hinted = BTreeSet::new();
        let mut fetch = Vec::new();
        for e in self.hooks.take() {
            self.hints += 1;
            let related = &e["related_object"];
            // A delivery's `context` is the bare ID of a connected account; a platform
            // event's delivery has none (D.8, F.2).
            let scope = match e.get("context") {
                Some(Value::String(c)) => AccountId::parse(c).expect("an account ID"),
                None => self.platform.clone(),
                Some(other) => panic!("a delivery's context is {other}"),
            };
            let id = related["id"].as_str().unwrap().to_string();
            hinted.insert((scope.clone(), id.clone()));
            let Some(ty) = related["type"].as_str().and_then(compared_type) else {
                continue;
            };
            fetch.push((
                ObjectKey { scope, ty, id },
                related["url"].as_str().unwrap().to_string(),
            ));
        }
        for (key, body) in &self.target {
            let draft =
                draft_of(key, body).is_some_and(|c| hinted.contains(&(key.scope.clone(), c)));
            if draft {
                self.draft_refetches += 1;
            }
            if draft
                || embedded(body)
                    .into_iter()
                    .any(|id| hinted.contains(&(key.scope.clone(), id)))
            {
                fetch.push((key.clone(), retrieve_path(key)));
            }
        }
        let mut seen = BTreeSet::new();
        for (key, url) in fetch {
            if !seen.insert(key.clone()) {
                continue;
            }
            self.fetches += 1;
            let reply = c.get(&url, Some(key.scope.as_str())).await;
            self.last_read.insert(key.clone(), reply.request_id.clone());
            if reply.gone() {
                self.target.remove(&key);
            } else {
                self.target.insert(key, reply.body);
            }
        }
    }

    /// Rule 5: after `settle`, every list again, replacing the copy.
    pub async fn relist(&mut self, c: &Client, scopes: &[Scope]) {
        self.backfill(c, scopes).await;
    }

    /// Webhook requests refused for a bad signature.
    pub fn refused(&self) -> u64 {
        self.hooks.refused()
    }
}

/// The IDs of the objects `body` embeds whole, at any depth below its own top level: every
/// nested JSON object with an `object` and an `id`. A bare ID string is a link, which a
/// change to its object does not alter.
pub fn embedded(body: &Value) -> Vec<String> {
    fn walk(v: &Value, top: bool, out: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                if !top
                    && map.get("object").is_some_and(Value::is_string)
                    && let Some(Value::String(id)) = map.get("id")
                {
                    out.push(id.clone());
                }
                map.values().for_each(|x| walk(x, false, out));
            }
            Value::Array(items) => items.iter().for_each(|x| walk(x, false, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(body, true, &mut out);
    out
}

/// The customer of a stored draft invoice: its ID, expanded or not.
fn draft_of(key: &ObjectKey, body: &Value) -> Option<String> {
    if key.ty != ObjectType::Invoice || body["status"] != "draft" {
        return None;
    }
    match &body["customer"] {
        Value::String(id) => Some(id.clone()),
        other => other["id"].as_str().map(str::to_owned),
    }
}

/// The retrieve path of a compared object.
fn retrieve_path(key: &ObjectKey) -> String {
    let c = COMPARED
        .iter()
        .find(|c| c.ty == key.ty)
        .expect("a compared type");
    format!("{}/{}", c.path, key.id)
}
