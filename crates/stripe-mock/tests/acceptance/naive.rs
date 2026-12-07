//! The naive consumer, as an engineer unaware of the hazards would write it: it trusts every
//! snapshot event. It backfills, then upserts `data.object` from every webhook and from an
//! `ending_before` poller, in arrival order, with no dedupe and no ordering check, and
//! removes an object on any `*.deleted` event.
//!
//! It also records where each object's copy came from (`Source`), so that the test can
//! name the hazard behind each way it ends up wrong.

use std::collections::BTreeMap;

use ductkit_stripe_mock::{AccountId, ObjectKey, SimTime};
use serde_json::Value;

use crate::client::{Client, Scope};
use crate::compare::{Target, compared_type};
use crate::hooks::Hooks;

/// Where the naive copy of an object came from, or what removed it.
#[derive(Clone, Debug)]
pub enum Source {
    /// The backfill, from the page served under `request_id`.
    Backfill { request_id: String },
    /// The `n`th webhook the endpoint accepted (from 0), carrying `event`.
    Webhook { n: usize, event: String },
    /// A page of the events poller, read at simulated time `at`.
    Poll { event: String, at: SimTime },
}

impl Source {
    /// The event the copy came from, if it came from one.
    pub fn event(&self) -> Option<&str> {
        match self {
            Source::Backfill { .. } => None,
            Source::Webhook { event, .. } | Source::Poll { event, .. } => Some(event),
        }
    }
}

pub struct Naive {
    pub target: Target,
    /// Per object, where its last write (an upsert or a removal) came from.
    pub source: BTreeMap<ObjectKey, Source>,
    /// Per object, where each of its writes came from, in order.
    pub history: BTreeMap<ObjectKey, Vec<Source>>,
    hooks: Hooks,
    /// How many webhooks it has taken.
    taken: usize,
    /// Per scope, the newest event the poller has seen: its `ending_before` cursor.
    newest: BTreeMap<AccountId, String>,
}

impl Naive {
    pub fn new(hooks: Hooks) -> Naive {
        Naive {
            target: Target::new(),
            source: BTreeMap::new(),
            history: BTreeMap::new(),
            hooks,
            taken: 0,
            newest: BTreeMap::new(),
        }
    }

    /// Lists everything, then starts the poller at each scope's newest event: what came
    /// before is in the lists.
    pub async fn backfill(&mut self, c: &Client, scopes: &[Scope]) {
        for (key, (obj, request_id)) in c.backfill(scopes).await {
            self.target.insert(key.clone(), obj);
            self.record(key, Source::Backfill { request_id });
        }
        for scope in scopes {
            let page = c.get("/v1/events?limit=1", scope.context()).await;
            if let Some(id) = page.body["data"][0]["id"].as_str() {
                self.newest.insert(scope.id.clone(), id.to_string());
            }
        }
    }

    /// Applies every webhook received, then polls each scope for the events newer than the
    /// newest it has seen, applying each page oldest first. `now` is the simulated time.
    pub async fn tick(&mut self, c: &Client, scopes: &[Scope], platform: &AccountId, now: SimTime) {
        for e in self.hooks.take() {
            // A connected account's event names it in `account`.
            let scope = match e["account"].as_str() {
                Some(a) => AccountId::parse(a).expect("an account ID"),
                None => platform.clone(),
            };
            let source = Source::Webhook {
                n: self.taken,
                event: e["id"].as_str().unwrap().to_string(),
            };
            self.taken += 1;
            self.apply(scope, &e, source);
        }
        for scope in scopes {
            loop {
                let path = match self.newest.get(&scope.id) {
                    Some(id) => format!("/v1/events?limit=100&ending_before={id}"),
                    None => "/v1/events?limit=100".to_string(),
                };
                let page = c.get(&path, scope.context()).await;
                assert_eq!(page.status, 200, "GET {path}: {}", page.body);
                let data = page.body["data"].as_array().unwrap();
                if let Some(first) = data.first() {
                    let id = first["id"].as_str().unwrap().to_string();
                    self.newest.insert(scope.id.clone(), id);
                }
                for e in data.iter().rev() {
                    let event = e["id"].as_str().unwrap().to_string();
                    self.apply(scope.id.clone(), e, Source::Poll { event, at: now });
                }
                if page.body["has_more"] != true {
                    break;
                }
            }
        }
    }

    /// Upserts the event's object, or removes it on a `*.deleted` event. Events about types
    /// the suite does not sync, and the upcoming invoice (which has no ID), are skipped.
    fn apply(&mut self, scope: AccountId, e: &Value, source: Source) {
        let obj = &e["data"]["object"];
        let (Some(ty), Some(id)) = (
            obj["object"].as_str().and_then(compared_type),
            obj["id"].as_str(),
        ) else {
            return;
        };
        let key = ObjectKey {
            scope,
            ty,
            id: id.to_string(),
        };
        if e["type"].as_str().unwrap().ends_with(".deleted") {
            self.target.remove(&key);
        } else {
            self.target.insert(key.clone(), obj.clone());
        }
        self.record(key, source);
    }

    fn record(&mut self, key: ObjectKey, source: Source) {
        self.history
            .entry(key.clone())
            .or_default()
            .push(source.clone());
        self.source.insert(key, source);
    }

    /// Webhook requests refused for a bad signature.
    pub fn refused(&self) -> u64 {
        self.hooks.refused()
    }
}
