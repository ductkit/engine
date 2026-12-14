//! The acceptance suite (spec 14): the mock's proof that its faults bite. Two small sync
//! consumers built only on the mock's public surface (the handle, the HTTP API and
//! webhooks) face the same faulty run: a naive one, which must end up wrong for reasons the
//! test names, and a careful one, which must end up equal to the truth. Then one scripted
//! test per hazard (`hazards.rs`).
//!
//! The summary each scenario test prints (`--nocapture`) is the same in every run: the run
//! is deterministic (`scenario.rs`).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod careful;
mod client;
mod compare;
mod hazards;
mod hooks;
mod naive;
mod scenario;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ductkit_stripe_mock::{
    AccountId, ApiVersion, AttemptOutcome, DeliveryRecord, EventInfo, FaultKind, MockStripe,
    ObjectKey, ObjectType, SimTime, SubscribeFilter, SubscriptionItem, TruthEntry, TruthState,
};
use futures_util::StreamExt;
use serde_json::Value;

use compare::{COMPARED, Diff, diff};
use naive::{Naive, Source};
use scenario::{Options, Run, SEED};

/// Once per supported API version, every fault on, with the naive consumer beside the
/// careful one.
///
/// - **Naive.** It ends up wrong: stale and resurrected objects, and canceled subscriptions
///   it removed. Each difference is attributed to a cause from evidence about that object
///   (its copy's sources, the delivery log, the event timeline, the fault log and the truth
///   history), and none may be left unexplained (`Cause::Other`). In this scenario the
///   lasting differences come from silent changes, embedded copies, `*.deleted` meaning
///   canceled, retries of failed first attempts, and a few stale backfill reads.
///   Duplicates, reordering, the late tail, shuffle and visibility lag fire too (or, for
///   visibility lag, are on), but a later event overwrites what they did here; each bites
///   in its own test in `hazards.rs`. "Fired" and "caused a lasting difference" are
///   asserted and printed separately.
/// - **Careful, before its re-list.** After settle and its last tick, its copy may still
///   differ from the truth, but only by a stale read (the last read that stored or removed
///   the object was served stale) or a silent change (the object's latest write, or that of
///   an object its body embeds, announced nothing): its rule 5 is eventual. Every
///   difference is checked to be one of these.
/// - **Careful, after its re-list.** It equals the truth.
mod naive_diverges_and_careful_converges {
    use super::*;

    #[tokio::test]
    async fn acacia() {
        naive_diverges_and_careful_converges(ApiVersion::Acacia).await;
    }

    #[tokio::test]
    async fn dahlia() {
        naive_diverges_and_careful_converges(ApiVersion::Dahlia).await;
    }

    #[tokio::test]
    async fn endive() {
        naive_diverges_and_careful_converges(ApiVersion::Endive).await;
    }
}

async fn naive_diverges_and_careful_converges(version: ApiVersion) {
    let run = scenario::run(Options {
        version,
        silent_changes: true,
        stale_reads: true,
        naive: true,
        relist: true,
    })
    .await;
    let truth = run.m.state(version);
    let naive = run.naive.as_ref().expect("the naive consumer ran");
    let n = diff(&naive.target, &truth);
    let before = diff(&run.before_relist, &truth);
    let c = diff(&run.careful.target, &truth);
    let evidence = Evidence::of(&run.m, version, run.start).await;
    let causes = evidence.causes(naive, &n);
    let lags = evidence.careful_causes(&run, &before);
    let summary = summary(
        &run,
        version,
        Some((&n, &causes)),
        Some((&before, &lags)),
        &c,
    );
    println!("{summary}");

    // Careful: before the re-list, behind only by stale reads and silent changes; after
    // it, equal to the truth.
    assert!(
        !lags.keys().any(|(_, cause)| *cause == Lag::Other),
        "the careful consumer differs before its re-list for no stale read or silent \
         change\n{summary}"
    );
    // The scripted silent change is a lag before the re-list: stale, or missing if a stale
    // read of it answered from before it existed.
    assert!(
        before.stale.contains(&run.silent) || before.missing.contains(&run.silent),
        "the scripted silent change is not seen as a lag before the re-list\n{summary}"
    );
    assert!(c.is_empty(), "careful consumer: {c}\n{summary}");

    // Naive: every difference has a cause shown by evidence about its object.
    assert!(
        n.unknown.is_empty(),
        "naive consumer invented objects\n{summary}"
    );
    assert!(
        !causes.keys().any(|(_, cause)| *cause == Cause::Other),
        "a difference no evidence explains\n{summary}"
    );
    for class in ["stale", "resurrected"] {
        assert!(
            causes.keys().any(|(k, _)| *k == class),
            "no {class} object\n{summary}"
        );
    }
    // The causes the doc names as lasting each left a difference.
    let caused: BTreeSet<Cause> = causes.keys().map(|(_, cause)| *cause).collect();
    // The scripted draft rename: the naive consumer's draft is stale by it, and the careful
    // consumer fetched the draft again for its customer's hint (rule 8).
    assert!(
        causes
            .get(&("stale", Cause::DraftCustomer))
            .is_some_and(|keys| keys.contains(&run.renamed_draft)),
        "the scripted draft rename is not a DraftCustomer difference\n{summary}"
    );
    assert!(
        run.careful.draft_refetches > 0,
        "rule 8 never fetched a draft again\n{summary}"
    );
    for cause in [
        Cause::Silent,
        Cause::Embedded,
        Cause::DeletedIsCancel,
        Cause::Retry,
        Cause::DraftCustomer,
    ] {
        assert!(
            caused.contains(&cause),
            "no difference by {cause:?}\n{summary}"
        );
    }
    // Each scripted customer whose delete went through at once is resurrected by its
    // update's late retry, as scripted (the scenario checked there is one).
    for k in &run.scripted {
        let delete = evidence.of_object[k]
            .iter()
            .find(|e| e.ty == "customer.deleted")
            .expect("the scripted delete");
        if !hooks::fails_first(&delete.id) {
            assert!(
                n.resurrected.contains(k)
                    && evidence.cause(naive, "resurrected", k) == Cause::Retry,
                "scripted {} is not resurrected by its retry\n{summary}",
                k.id
            );
        }
    }

    // Fired, apart from caused: every fault the config turns on fired. (A cause that rests
    // on a logged fault checks, in `cause`, that it fired for the object in question.)
    let fired = fired_kinds(&run.m);
    for kind in [
        FaultKind::StaleRead,
        FaultKind::PaginationWrite,
        FaultKind::Error500,
        FaultKind::RateLimit,
        FaultKind::LateTail,
        FaultKind::Shuffle,
        FaultKind::Duplicate,
        FaultKind::Reorder,
    ] {
        assert!(fired.contains(&kind), "{kind:?} never fired\n{summary}");
    }
    assert_eq!(
        naive.refused() + run.careful.refused(),
        0,
        "a signature failed"
    );
    for scope in &run.scopes {
        assert!(
            run.careful.target.keys().any(|k| k.scope == scope.id),
            "nothing synced in {scope:?}"
        );
    }
    assert_eq!(run.m.validation_failures(), Vec::<String>::new());
}

/// With every change announced and no stale read, the careful consumer's event handling
/// alone (backfill, then a fetch per hint) reaches the truth, with no final re-list.
#[tokio::test]
async fn careful_converges_from_events_alone_with_silent_changes_off() {
    let version = ApiVersion::Endive;
    let run = scenario::run(Options {
        version,
        silent_changes: false,
        stale_reads: false,
        naive: false,
        relist: false,
    })
    .await;
    let c = diff(&run.careful.target, &run.m.state(version));
    let summary = summary(&run, version, None, None, &c);
    println!("{summary}");
    assert!(c.is_empty(), "careful consumer: {c}\n{summary}");
    assert_eq!(run.m.validation_failures(), Vec::<String>::new());
}

/// With silent changes on (stale reads off, no re-list), the careful consumer lags behind
/// exactly the objects whose last change sent no event: the scripted silent change among
/// them, and nothing else.
#[tokio::test]
async fn careful_lags_only_behind_silent_changes_with_them_on() {
    let version = ApiVersion::Endive;
    let run = scenario::run(Options {
        version,
        silent_changes: true,
        stale_reads: false,
        naive: false,
        relist: false,
    })
    .await;
    let c = diff(&run.careful.target, &run.m.state(version));
    let summary = summary(&run, version, None, None, &c);
    println!("{summary}");
    assert!(
        c.missing.is_empty() && c.resurrected.is_empty() && c.unknown.is_empty(),
        "careful consumer: {c}\n{summary}"
    );
    let latest = latest_entries(&run.m, version).await;
    let loud: Vec<&ObjectKey> = c.stale.iter().filter(|k| !silent(&latest[*k])).collect();
    assert!(
        loud.is_empty(),
        "behind an announced change: {loud:?}\n{summary}"
    );
    assert!(
        c.stale.contains(&run.silent),
        "the scripted silent change is not seen as a lag: {c}"
    );
    assert_eq!(run.m.validation_failures(), Vec::<String>::new());
}

/// The kinds of fault that fired, once each, in name order.
fn fired_kinds(m: &MockStripe) -> Vec<FaultKind> {
    let mut kinds: Vec<FaultKind> = Vec::new();
    for r in m.fault_log() {
        if !kinds.contains(&r.kind) {
            kinds.push(r.kind);
        }
    }
    kinds.sort_by_key(|k| format!("{k:?}"));
    kinds
}

/// The latest truth entry of every compared object: the snapshot a truth subscription
/// starts with.
async fn latest_entries(m: &MockStripe, version: ApiVersion) -> HashMap<ObjectKey, TruthEntry> {
    let filter = SubscribeFilter {
        types: Some(COMPARED.iter().map(|c| c.ty).collect()),
        scopes: None,
    };
    let mut snapshot = Box::pin(m.subscribe(version, filter));
    let mut latest = HashMap::new();
    while let Some(item) = snapshot.next().await {
        match item {
            SubscriptionItem::Update(e) => {
                latest.insert(e.key.clone(), e);
            }
            SubscriptionItem::Synced | SubscriptionItem::Lagged => break,
        }
    }
    latest
}

/// Whether the entry announced nothing: `Announced::Silent`. A truth entry lists the
/// snapshot events its write emitted, empty for a write announced by its parent, by a scope
/// event or silently; the compared types have no parent and only accounts write with scope
/// events, so for them empty means silent.
fn silent(e: &TruthEntry) -> bool {
    e.events.is_empty()
}

/// Why the naive consumer holds what it holds for one differing object, each shown by
/// evidence about that object: its copy's sources (`naive::Source`), the delivery log, the
/// event timeline, the fault log and the truth history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Cause {
    /// The object's latest write came after its copy and announced nothing: a silent
    /// change.
    Silent,
    /// The object was not written after its copy, but every part of its body that differs
    /// lies inside an embedded object (a subscription item's `price`) written after the
    /// copy: a body renders the objects it embeds as they are now.
    Embedded,
    /// The copy is a retried webhook's body (the first attempt's), sent after a newer event
    /// of the object was delivered: the endpoint failed the first attempt, and
    /// `retry_schedule` sent it again 30 minutes later.
    Retry,
    /// The copy came from a duplicate delivery, sent after a newer event of the object.
    Duplicate,
    /// The copy's event was sent after a newer event of the object, and the reorder fault
    /// fired for one of the two.
    Reorder,
    /// The poller replayed the copy's event while a newer event of the object, held back
    /// by the late tail, was not yet listed; `ending_before` then missed it.
    LateTail,
    /// The poller replayed the copy's event while a newer event of the object, already
    /// applied from its webhook, was not yet listed (its visibility lag).
    VisibilityLag,
    /// The poller replayed the copy's event last although a newer event of the object,
    /// listed by then, shares its second, and shuffle fired for one of the two.
    Shuffle,
    /// The backfill page that served the copy was a stale read.
    StaleRead,
    /// `customer.subscription.deleted` removed a subscription that is live, canceled.
    DeletedIsCancel,
    /// The copy is of a draft invoice whose customer was written after the copy, and it
    /// differs only in `customer_name` and `customer_email`: a draft shows its customer's
    /// current name (T.11) and email (the API reference; otherwise assumed), and the mock
    /// sends no invoice event when they change (assumed: T.11 did not read it).
    DraftCustomer,
    /// No evidence: a bug of the suite or of the mock.
    Other,
}

impl Cause {
    /// The logged fault the cause rests on, if any.
    fn fault(self) -> Option<FaultKind> {
        match self {
            Cause::Duplicate => Some(FaultKind::Duplicate),
            Cause::Reorder => Some(FaultKind::Reorder),
            Cause::LateTail => Some(FaultKind::LateTail),
            Cause::Shuffle => Some(FaultKind::Shuffle),
            Cause::StaleRead => Some(FaultKind::StaleRead),
            _ => None,
        }
    }
}

/// Why the careful consumer's copy differs from the truth before its re-list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Lag {
    /// The last read that stored or removed the object was served stale.
    StaleRead,
    /// The object's latest write, or that of an object its body embeds, announced nothing.
    Silent,
    /// Neither.
    Other,
}

/// The naive consumer's differing objects, by class (missing, stale, resurrected) and cause.
type Causes = BTreeMap<(&'static str, Cause), Vec<ObjectKey>>;
/// The careful consumer's differing objects before its re-list, by class and cause.
type Lags = BTreeMap<(&'static str, Lag), Vec<ObjectKey>>;

/// The point in the run a naive copy shows its object as of.
#[derive(Clone, Copy)]
enum Point {
    /// The backfill, at the run's start.
    Backfill,
    /// An event's payload: the object as of this truth `seq`.
    Seq(u64),
}

/// What the mock's logs say about a finished run, read once.
struct Evidence {
    events: HashMap<String, EventInfo>,
    /// Each object's events, in timeline order.
    of_object: HashMap<ObjectKey, Vec<EventInfo>>,
    /// Every firing, by fault and subject.
    fired: HashSet<(FaultKind, String)>,
    /// The snapshot destination's delivered attempts, in send order: the `n`th is the `n`th
    /// webhook the naive consumer's endpoint accepted.
    delivered: Vec<DeliveryRecord>,
    /// Per event, the indices in `delivered` of its delivered attempts.
    sent: HashMap<String, Vec<usize>>,
    /// Each compared object's latest truth entry.
    latest: HashMap<ObjectKey, TruthEntry>,
    /// The same, by scope and ID: an embedded object is named by its ID only.
    by_id: HashMap<(AccountId, String), TruthEntry>,
    truth: BTreeMap<ObjectKey, TruthState>,
    /// When the backfill ran.
    start: SimTime,
}

impl Evidence {
    async fn of(m: &MockStripe, version: ApiVersion, start: SimTime) -> Evidence {
        let timeline = m.event_timeline();
        let mut of_object: HashMap<ObjectKey, Vec<EventInfo>> = HashMap::new();
        for e in &timeline {
            if let Some(k) = &e.object {
                of_object.entry(k.clone()).or_default().push(e.clone());
            }
        }
        let delivered: Vec<DeliveryRecord> = m
            .delivery_log()
            .into_iter()
            .filter(|r| r.destination == "snapshot")
            .filter(|r| matches!(r.outcome, AttemptOutcome::Delivered { .. }))
            .collect();
        let mut sent: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, r) in delivered.iter().enumerate() {
            sent.entry(r.event_id.clone()).or_default().push(i);
        }
        let latest = latest_entries(m, version).await;
        let by_id = latest
            .iter()
            .map(|(k, e)| ((k.scope.clone(), k.id.clone()), e.clone()))
            .collect();
        Evidence {
            events: timeline.into_iter().map(|e| (e.id.clone(), e)).collect(),
            of_object,
            fired: m
                .fault_log()
                .into_iter()
                .map(|r| (r.kind, r.subject))
                .collect(),
            delivered,
            sent,
            latest,
            by_id,
            truth: m.state(version),
            start,
        }
    }

    fn fired(&self, kind: FaultKind, subject: &str) -> bool {
        self.fired.contains(&(kind, subject.to_string()))
    }

    /// Whether `e` was written after `point`.
    fn after(&self, e: &TruthEntry, point: Point) -> bool {
        match point {
            Point::Seq(seq) => e.seq > seq,
            Point::Backfill => e.at > self.start,
        }
    }

    /// Whether every part of `held` that differs from the truth's body of `key` lies inside
    /// an object the truth's body embeds that was written after `point`.
    fn embedded_explains(&self, key: &ObjectKey, held: &Value, point: Point) -> bool {
        let Some(TruthState::Live(want)) = self.truth.get(key) else {
            return false;
        };
        let mut paths = Vec::new();
        differing(held, want, &mut Vec::new(), &mut paths);
        !paths.is_empty()
            && paths.iter().all(|path| {
                embedders(want, path).iter().any(|id| {
                    self.by_id
                        .get(&(key.scope.clone(), id.clone()))
                        .is_some_and(|e| self.after(e, point))
                })
            })
    }

    /// Whether `key` is an invoice that is a draft in the truth, whose customer has a truth
    /// entry newer than `point`, and `held` differs from the truth's body only in
    /// `customer_name` and `customer_email`.
    fn draft_customer_explains(&self, key: &ObjectKey, held: &Value, point: Point) -> bool {
        let Some(TruthState::Live(want)) = self.truth.get(key) else {
            return false;
        };
        if key.ty != ObjectType::Invoice || want["status"] != "draft" {
            return false;
        }
        let customer = match &want["customer"] {
            Value::String(id) => id.clone(),
            other => match other["id"].as_str() {
                Some(id) => id.to_owned(),
                None => return false,
            },
        };
        let renamed = self
            .by_id
            .get(&(key.scope.clone(), customer))
            .is_some_and(|e| self.after(e, point));
        let mut paths = Vec::new();
        differing(held, want, &mut Vec::new(), &mut paths);
        renamed
            && !paths.is_empty()
            && paths.iter().all(|p| {
                matches!(p.as_slice(), [Step::Field(f)] if f == "customer_name" || f == "customer_email")
            })
    }

    /// The cause of the naive consumer's difference of class `class` (missing, stale or
    /// resurrected) on `key`.
    fn cause(&self, naive: &Naive, class: &str, key: &ObjectKey) -> Cause {
        let Some(history) = naive.history.get(key) else {
            return Cause::Other;
        };
        let source = history.last().expect("a write");
        if class == "missing" {
            let live = matches!(self.truth.get(key), Some(TruthState::Live(_)));
            return match source.event().map(|id| &self.events[id]) {
                Some(e)
                    if e.ty == "customer.subscription.deleted"
                        && key.ty == ObjectType::Subscription
                        && live =>
                {
                    Cause::DeletedIsCancel
                }
                _ => Cause::Other,
            };
        }
        let mine = self.of_object.get(key).map_or(&[][..], Vec::as_slice);
        let (point, applied) = match source {
            Source::Backfill { request_id } => {
                if self.fired(FaultKind::StaleRead, request_id) {
                    return Cause::StaleRead;
                }
                (Point::Backfill, None)
            }
            Source::Webhook { event, .. } | Source::Poll { event, .. } => {
                let e = &self.events[event];
                (Point::Seq(e.seq), Some(e))
            }
        };
        // The object's events the copy is older than.
        let newer: Vec<&EventInfo> = mine
            .iter()
            .filter(|e| match point {
                Point::Seq(seq) => e.seq > seq,
                Point::Backfill => e.created > self.start,
            })
            .collect();
        if newer.is_empty() {
            if class != "stale" {
                return Cause::Other;
            }
            let latest = &self.latest[key];
            if self.after(latest, point) {
                return if silent(latest) {
                    Cause::Silent
                } else {
                    Cause::Other
                };
            }
            return if self.draft_customer_explains(key, &naive.target[key], point) {
                Cause::DraftCustomer
            } else if self.embedded_explains(key, &naive.target[key], point) {
                Cause::Embedded
            } else {
                Cause::Other
            };
        }
        let Some(applied) = applied else {
            // A backfill copy older than an event the consumer never applied.
            return Cause::Other;
        };
        match source {
            Source::Webhook { n, event } => {
                let r = &self.delivered[*n];
                assert_eq!(
                    &r.event_id, event,
                    "the endpoint's queue is the log's order"
                );
                // Out of order: a newer event of the object was delivered before this one.
                let earlier: Vec<&&EventInfo> = newer
                    .iter()
                    .filter(|e| {
                        self.sent
                            .get(&e.id)
                            .is_some_and(|s| s.iter().any(|i| i < n))
                    })
                    .collect();
                if earlier.is_empty() {
                    Cause::Other
                } else if r.attempt > 1 {
                    Cause::Retry
                } else if r.duplicate {
                    Cause::Duplicate
                } else if self.fired(FaultKind::Reorder, event)
                    || earlier
                        .iter()
                        .any(|e| self.fired(FaultKind::Reorder, &e.id))
                {
                    Cause::Reorder
                } else {
                    Cause::Other
                }
            }
            Source::Poll { at, .. } => {
                let earlier = &history[..history.len() - 1];
                let webhooked = |e: &EventInfo| {
                    earlier
                        .iter()
                        .any(|s| matches!(s, Source::Webhook { event, .. } if *event == e.id))
                };
                let unlisted: Vec<&&EventInfo> =
                    newer.iter().filter(|e| e.visible_at > *at).collect();
                if unlisted
                    .iter()
                    .any(|e| self.fired(FaultKind::LateTail, &e.id))
                {
                    Cause::LateTail
                } else if unlisted.iter().any(|e| webhooked(e)) {
                    Cause::VisibilityLag
                } else if newer.iter().any(|e| {
                    e.visible_at <= *at
                        && e.created.unix_seconds() == applied.created.unix_seconds()
                        && (self.fired(FaultKind::Shuffle, &e.id)
                            || self.fired(FaultKind::Shuffle, &applied.id))
                }) {
                    Cause::Shuffle
                } else {
                    Cause::Other
                }
            }
            Source::Backfill { .. } => unreachable!("handled above"),
        }
    }

    /// The naive consumer's differing objects, by class and cause.
    fn causes(&self, naive: &Naive, d: &Diff) -> Causes {
        let mut out = Causes::new();
        for (class, keys) in [
            ("missing", &d.missing),
            ("stale", &d.stale),
            ("resurrected", &d.resurrected),
        ] {
            for k in keys {
                let cause = self.cause(naive, class, k);
                out.entry((class, cause)).or_default().push(k.clone());
            }
        }
        out
    }

    /// Whether the object's latest write, or that of an object its truth body embeds,
    /// announced nothing.
    fn quiet(&self, k: &ObjectKey) -> bool {
        let own = self.latest.get(k).is_some_and(silent);
        let embeds = match self.truth.get(k) {
            Some(TruthState::Live(body)) => careful::embedded(body).iter().any(|id| {
                self.by_id
                    .get(&(k.scope.clone(), id.clone()))
                    .is_some_and(silent)
            }),
            _ => false,
        };
        own || embeds
    }

    /// The careful consumer's differing objects before its re-list (`d`), by class and
    /// cause. An object it holds that never existed (`unknown`) has no cause.
    fn careful_causes(&self, run: &Run, d: &Diff) -> Lags {
        let mut out = Lags::new();
        for (class, keys) in [
            ("missing", &d.missing),
            ("stale", &d.stale),
            ("resurrected", &d.resurrected),
            ("unknown", &d.unknown),
        ] {
            for k in keys {
                let stale = run
                    .read_before_relist
                    .get(k)
                    .is_some_and(|id| self.fired(FaultKind::StaleRead, id));
                let cause = if class == "unknown" {
                    Lag::Other
                } else if stale {
                    Lag::StaleRead
                } else if self.quiet(k) {
                    Lag::Silent
                } else {
                    Lag::Other
                };
                out.entry((class, cause)).or_default().push(k.clone());
            }
        }
        out
    }
}

/// A step into a JSON value: a field or an array index.
#[derive(Clone, Debug)]
enum Step {
    Field(String),
    Index(usize),
}

/// Collects into `out` the paths at which `a` and `b` differ, as deep as both have the
/// same shape.
fn differing(a: &Value, b: &Value, path: &mut Vec<Step>, out: &mut Vec<Vec<Step>>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let fields: BTreeSet<&String> = x.keys().chain(y.keys()).collect();
            for f in fields {
                path.push(Step::Field(f.clone()));
                match (x.get(f), y.get(f)) {
                    (Some(p), Some(q)) => differing(p, q, path, out),
                    _ => out.push(path.clone()),
                }
                path.pop();
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (p, q)) in x.iter().zip(y).enumerate() {
                path.push(Step::Index(i));
                differing(p, q, path, out);
                path.pop();
            }
        }
        _ if a != b => out.push(path.clone()),
        _ => {}
    }
}

/// The IDs of the objects `body` embeds (below its top level) that contain `path`.
fn embedders(body: &Value, path: &[Step]) -> Vec<String> {
    let mut out = Vec::new();
    let mut v = body;
    for step in path {
        let next = match (step, v) {
            (Step::Field(f), Value::Object(map)) => map.get(f),
            (Step::Index(i), Value::Array(items)) => items.get(*i),
            _ => None,
        };
        let Some(next) = next else { break };
        v = next;
        if let Value::Object(map) = v
            && map.get("object").is_some_and(Value::is_string)
            && let Some(Value::String(id)) = map.get("id")
        {
            out.push(id.clone());
        }
    }
    out
}

/// The run's counts, the same in every run of the seed.
fn summary(
    run: &Run,
    version: ApiVersion,
    naive: Option<(&Diff, &Causes)>,
    before_relist: Option<(&Diff, &Lags)>,
    careful: &Diff,
) -> String {
    let m = &run.m;
    let mut faults: BTreeMap<String, u64> = BTreeMap::new();
    for r in m.fault_log() {
        *faults.entry(format!("{:?}", r.kind)).or_default() += 1;
    }
    let log = m.delivery_log();
    let retried = log.iter().filter(|r| r.attempt > 1).count();
    let truth = m.state(version);
    let compared = truth
        .keys()
        .filter(|k| COMPARED.iter().any(|c| c.ty == k.ty))
        .count();
    let mut s = format!(
        "seed {SEED}, {}: {compared} compared objects, {} events, {} webhook attempts \
         ({retried} retries); careful: {} hints, {} fetches ({} draft refetches by rule 8)\n",
        version.as_str(),
        m.event_timeline().len(),
        log.len(),
        run.careful.hints,
        run.careful.fetches,
        run.careful.draft_refetches,
    );
    if let Some((n, causes)) = naive {
        s += &format!("  naive:                  {n}\n");
        for ((class, cause), keys) in causes {
            s += &format!("    lasting {class} by {cause:?}: {}\n", keys.len());
            if *cause == Cause::Other {
                s += &keys_with_sources(run, keys);
            }
        }
    }
    if let Some((d, lags)) = before_relist {
        s += &format!("  careful before re-list: {d}\n");
        for ((class, cause), keys) in lags {
            s += &format!("    {class} by {cause:?}: {}\n", keys.len());
            if *cause == Lag::Other {
                s += &compare::fields(&run.before_relist, &truth, keys, 10);
            }
        }
    }
    let label = if run.careful_relisted {
        "careful after re-list: "
    } else {
        "careful:               "
    };
    s += &format!("  {label} {careful}\n");
    let differing: Vec<ObjectKey> = [
        &careful.missing,
        &careful.stale,
        &careful.resurrected,
        &careful.unknown,
    ]
    .into_iter()
    .flatten()
    .cloned()
    .collect();
    s += &compare::fields(&run.careful.target, &truth, &differing, 10);
    s += &format!("  faults fired: {faults:?}\n");
    if let Some((_, causes)) = naive {
        let caused: Vec<FaultKind> = causes
            .keys()
            .filter_map(|(_, cause)| cause.fault())
            .collect();
        // Of the faults that can leave a naive difference (the rest only cost retries),
        // those that fired and left none.
        let idle: Vec<FaultKind> = fired_kinds(m)
            .into_iter()
            .filter(|k| {
                matches!(
                    k,
                    FaultKind::Duplicate
                        | FaultKind::Reorder
                        | FaultKind::LateTail
                        | FaultKind::Shuffle
                        | FaultKind::StaleRead
                )
            })
            .filter(|k| !caused.contains(k))
            .collect();
        let lag = if causes.keys().any(|(_, c)| *c == Cause::VisibilityLag) {
            "left some"
        } else {
            "left none"
        };
        s += &format!(
            "  fired but left no lasting naive difference (they bite in hazards.rs): \
             {idle:?}; visibility lag (not logged) {lag}\n"
        );
    }
    s += &format!("  client retries: {:?}", run.client.retries());
    s
}

/// For a failure message: each key with its naive copy's sources.
fn keys_with_sources(run: &Run, keys: &[ObjectKey]) -> String {
    let mut s = String::new();
    for k in keys.iter().take(10) {
        let history = run.naive.as_ref().and_then(|n| n.history.get(k));
        s += &format!(
            "      {} {:?} {}: {history:?}\n",
            k.scope.as_str(),
            k.ty,
            k.id
        );
    }
    s
}

/// The mock crate's manifests never turn on the world crate's `testing` feature (which
/// would let it write past the announcing interface), its sources and tests never name the
/// world's testing module, and this suite names nothing of the world crate at all: it uses
/// what an outside crate could.
#[test]
fn only_the_public_surface_is_used() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for manifest in [root.join("Cargo.toml"), root.join("../../Cargo.toml")] {
        let text = std::fs::read_to_string(&manifest).unwrap();
        let found = world_testing(&text);
        assert!(found.is_empty(), "{}: {found:?}", manifest.display());
    }
    // Built from pieces, so that this file does not name them itself.
    let testing_module = ["stripe_world", "::testing"].concat();
    let world_crate = ["ductkit_", "stripe_world"].concat();
    let mut files = Vec::new();
    let mut dirs = vec![root.join("src"), root.join("tests")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    assert!(files.len() > 20, "{files:?}");
    for path in &files {
        let text = std::fs::read_to_string(path).unwrap();
        assert!(
            !text.contains(&testing_module),
            "{} names {testing_module}",
            path.display()
        );
        if path.components().any(|c| c.as_os_str() == "acceptance") {
            assert!(
                !text.contains(&world_crate),
                "{} names {world_crate}",
                path.display()
            );
        }
    }
}

/// Where a manifest turns on the world crate's `testing` feature: a dependency on it (in
/// any `*dependencies` table at any depth, inline or as its own table, by name or renamed
/// with `package`) that lists the feature, or a feature of the manifest that forwards to it
/// (`<dep>/testing`, `<dep>?/testing`).
fn world_testing(manifest: &str) -> Vec<String> {
    const WORLD: &str = "ductkit-stripe-world";
    fn walk(path: &str, table: &toml::Table, names: &mut BTreeSet<String>, out: &mut Vec<String>) {
        for (key, value) in table {
            let Some(inner) = value.as_table() else {
                continue;
            };
            let here = format!("{path}{key}");
            if key.ends_with("dependencies") {
                for (name, spec) in inner {
                    let package = spec.get("package").and_then(|p| p.as_str());
                    if name != WORLD && package != Some(WORLD) {
                        continue;
                    }
                    names.insert(name.clone());
                    let features = spec.get("features").and_then(|f| f.as_array());
                    if features.is_some_and(|f| f.iter().any(|x| x.as_str() == Some("testing"))) {
                        out.push(format!("{here}.{name}"));
                    }
                }
            } else {
                walk(&format!("{here}."), inner, names, out);
            }
        }
    }
    let table: toml::Table = manifest.parse().expect("a TOML manifest");
    let mut names = BTreeSet::from([WORLD.to_string()]);
    let mut out = Vec::new();
    walk("", &table, &mut names, &mut out);
    if let Some(features) = table.get("features").and_then(|f| f.as_table()) {
        for (feature, enables) in features {
            for x in enables.as_array().into_iter().flatten() {
                let x = x.as_str().unwrap_or_default();
                if names
                    .iter()
                    .any(|n| x == format!("{n}/testing") || x == format!("{n}?/testing"))
                {
                    out.push(format!("features.{feature}: {x}"));
                }
            }
        }
    }
    out
}

/// The manifest check catches every form that turns the feature on, and nothing else.
#[test]
fn the_manifest_check_finds_every_form() {
    let w = "ductkit-stripe-world";
    let caught = [
        format!("[dependencies]\n{w} = {{ workspace = true, features = [\"testing\"] }}\n"),
        format!("[dev-dependencies.{w}]\npath = \"x\"\nfeatures = [\"testing\"]\n"),
        format!(
            "[target.'cfg(unix)'.dev-dependencies]\n\
             x = {{ package = \"{w}\", features = [\"testing\"] }}\n"
        ),
        format!("[workspace.dependencies]\n{w} = {{ path = \"x\", features = [\"testing\"] }}\n"),
        format!("[dependencies]\n{w} = {{ path = \"x\" }}\n[features]\nt = [\"{w}/testing\"]\n"),
        format!(
            "[dependencies]\nx = {{ package = \"{w}\", optional = true }}\n\
             [features]\nt = [\"x?/testing\"]\n"
        ),
    ];
    for manifest in &caught {
        assert_eq!(world_testing(manifest).len(), 1, "missed in:\n{manifest}");
    }
    let clean = format!(
        "[dependencies]\n{w} = {{ workspace = true }}\n\
         other = {{ path = \"y\", features = [\"testing\"] }}\n\
         [features]\nt = [\"other/testing\"]\n"
    );
    assert_eq!(world_testing(&clean), Vec::<String>::new());
}
