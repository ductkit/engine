//! The acceptance suite (spec 14): the mock's proof that its faults bite. Two small sync
//! consumers built only on the mock's public surface (the handle, the HTTP API and
//! webhooks) face the same faulty run: a naive one, which must end up wrong for reasons the
//! test names, and a careful one, which must end up equal to the truth. Then one scripted
//! test per hazard (`hazards.rs`).
//!
//! The summary each scenario test prints (`--nocapture`) is the same in every run: the run
//! is deterministic (`scenario.rs`).

mod careful;
mod client;
mod compare;
mod hazards;
mod hooks;
mod naive;
mod scenario;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ductkit_stripe_mock::{
    ApiVersion, AttemptOutcome, DeliveryRecord, EventInfo, FaultKind, MockStripe, ObjectKey,
    SimTime, SubscribeFilter, SubscriptionItem, TruthEntry,
};
use futures_util::StreamExt;

use compare::{COMPARED, Diff, diff};
use naive::{Naive, Source};
use scenario::{Options, Run, SEED};

/// The naive consumer diverges with stale and resurrected objects, each traced to a hazard,
/// and the careful one, with a final re-list after `settle`, equals the truth: once per
/// supported API version, every fault on.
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
    let mut run = scenario::run(Options {
        version,
        silent_changes: true,
        stale_reads: true,
        naive: true,
    })
    .await;
    run.careful.relist(&run.client, &run.scopes).await;
    let truth = run.m.state(version);
    let naive = run.naive.as_ref().expect("the naive consumer ran");
    let n = diff(&naive.target, &truth);
    let c = diff(&run.careful.target, &truth);
    let evidence = Evidence::of(&run.m, version, run.start).await;
    let causes = evidence.causes(naive, &n);
    let summary = summary(&run, version, &n, &c, &causes);
    println!("{summary}");

    assert!(c.is_empty(), "careful consumer: {c}\n{summary}");
    assert!(
        n.unknown.is_empty(),
        "naive consumer invented objects\n{summary}"
    );
    // The naive consumer is wrong for named reasons only: every difference is traced to a
    // hazard, and there are stale and resurrected objects among them.
    assert!(
        !causes.keys().any(|(_, cause)| *cause == Cause::Other),
        "a difference no hazard explains\n{summary}"
    );
    for class in ["stale", "resurrected"] {
        assert!(
            causes.keys().any(|(k, _)| *k == class),
            "no {class} object\n{summary}"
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
    // Every fault the config turns on fired, the causes named above among them.
    let fired: BTreeSet<String> = run
        .m
        .fault_log()
        .iter()
        .map(|r| format!("{:?}", r.kind))
        .collect();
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
        assert!(
            fired.contains(&format!("{kind:?}")),
            "{kind:?} never fired\n{summary}"
        );
    }
    for (_, cause) in causes.keys() {
        if let Some(kind) = cause.fault() {
            assert!(
                fired.contains(&format!("{kind:?}")),
                "{cause:?} without a firing"
            );
        }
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
    })
    .await;
    let c = diff(&run.careful.target, &run.m.state(version));
    let summary = summary(&run, version, &Diff::default(), &c, &Causes::new());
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
    })
    .await;
    let c = diff(&run.careful.target, &run.m.state(version));
    let summary = summary(&run, version, &Diff::default(), &c, &Causes::new());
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

/// Why the naive consumer holds what it holds for one differing object: the hazard, named
/// from where its copy came from (`naive::Source`), the delivery log and the fault log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Cause {
    /// The object changed after its last event, with no event: a silent change.
    Silent,
    /// The object did not change after its last event, but an object its body embeds did
    /// (a subscription item's `price`): the body is rendered as of now.
    Embedded,
    /// The copy is a retried webhook's body, the first attempt's, applied after a newer
    /// event (or the delete): the endpoint failed the first attempt, and `retry_schedule`
    /// sent it again 30 minutes later.
    Retry,
    /// The copy came from a duplicate delivery, after a newer event.
    Duplicate,
    /// The reorder window delivered the copy's event after a newer one.
    Reorder,
    /// The poller replayed the copy's event after a newer event's webhook, the newer event
    /// listed late and missed by `ending_before`.
    LateTail,
    /// The poller replayed the copy's event last although a newer one shares its second.
    Shuffle,
    /// The poller replayed an older event after a newer event's webhook, before the newer
    /// event was listed: webhooks arrive before their event is listed.
    VisibilityLag,
    /// The backfill read an older version.
    StaleRead,
    /// A `*.deleted` event that deletes nothing: `customer.subscription.deleted` cancels.
    DeletedIsCancel,
    /// None of the above: a bug of the suite or of the mock.
    Other,
}

impl Cause {
    /// The fault whose firing the cause needs, if it is a logged fault.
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

/// The naive consumer's differing objects, by class (missing, stale, resurrected) and cause.
type Causes = BTreeMap<(&'static str, Cause), Vec<ObjectKey>>;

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
    /// Each compared object's latest truth entry.
    latest: HashMap<ObjectKey, TruthEntry>,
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
        Evidence {
            events: timeline.into_iter().map(|e| (e.id.clone(), e)).collect(),
            of_object,
            fired: m
                .fault_log()
                .into_iter()
                .map(|r| (r.kind, r.subject))
                .collect(),
            delivered: m
                .delivery_log()
                .into_iter()
                .filter(|r| r.destination == "snapshot")
                .filter(|r| matches!(r.outcome, AttemptOutcome::Delivered { .. }))
                .collect(),
            latest: latest_entries(m, version).await,
            start,
        }
    }

    /// Whether the object was written after `seq` (an event's), or after the backfill if
    /// `seq` is `None`.
    fn written_after(&self, key: &ObjectKey, seq: Option<u64>) -> bool {
        let e = &self.latest[key];
        match seq {
            Some(seq) => e.seq > seq,
            None => e.at > self.start,
        }
    }

    fn fired(&self, kind: FaultKind, subject: &str) -> bool {
        self.fired.contains(&(kind, subject.to_string()))
    }

    /// The cause of the naive consumer's difference of class `class` (missing, stale or
    /// resurrected) on `key`.
    fn cause(&self, naive: &Naive, class: &str, key: &ObjectKey) -> Cause {
        let Some(source) = naive.source.get(key) else {
            return Cause::Other;
        };
        if class == "missing" {
            return match source.event().map(|id| &self.events[id]) {
                Some(e) if e.ty.ends_with(".deleted") => Cause::DeletedIsCancel,
                _ => Cause::Other,
            };
        }
        let mine = self.of_object.get(key).map_or(&[][..], Vec::as_slice);
        let applied = match source {
            Source::Backfill { request_id } if self.fired(FaultKind::StaleRead, request_id) => {
                return Cause::StaleRead;
            }
            // No event since the backfill (history events are older, and never delivered).
            Source::Backfill { .. }
                if class == "stale" && mine.iter().all(|e| e.created < self.start) =>
            {
                return if self.written_after(key, None) {
                    Cause::Silent
                } else {
                    Cause::Embedded
                };
            }
            Source::Backfill { .. } => return Cause::Other,
            Source::Webhook { event, .. } | Source::Poll { event } => &self.events[event],
        };
        // The events the copy is older than: those of the object's later steps.
        let newer: Vec<&EventInfo> = mine.iter().filter(|e| e.seq > applied.seq).collect();
        if class == "stale" && newer.is_empty() {
            return if self.written_after(key, Some(applied.seq)) {
                Cause::Silent
            } else {
                Cause::Embedded
            };
        }
        let any_newer = |kind| newer.iter().any(|e| self.fired(kind, &e.id));
        match source {
            Source::Webhook { n, event } => {
                let r = &self.delivered[*n];
                assert_eq!(
                    &r.event_id, event,
                    "the endpoint's queue is the log's order"
                );
                if r.attempt > 1 {
                    Cause::Retry
                } else if r.duplicate {
                    Cause::Duplicate
                } else if self.fired(FaultKind::Reorder, event) || any_newer(FaultKind::Reorder) {
                    Cause::Reorder
                } else {
                    Cause::Other
                }
            }
            Source::Poll { event } => {
                if any_newer(FaultKind::LateTail) {
                    Cause::LateTail
                } else if self.fired(FaultKind::Shuffle, event) || any_newer(FaultKind::Shuffle) {
                    Cause::Shuffle
                } else {
                    Cause::VisibilityLag
                }
            }
            Source::Backfill { .. } => unreachable!("returned above"),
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
}

/// The run's counts, the same in every run of the seed.
fn summary(
    run: &Run,
    version: ApiVersion,
    naive: &Diff,
    careful: &Diff,
    causes: &Causes,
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
         ({retried} retries); careful: {} hints, {} fetches\n",
        version.as_str(),
        m.event_timeline().len(),
        log.len(),
        run.careful.hints,
        run.careful.fetches,
    );
    s += &format!("  naive:   {naive}\n  careful: {careful}\n");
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
    for ((class, cause), keys) in causes {
        s += &format!("  naive {class} by {cause:?}: {}\n", keys.len());
        if *cause == Cause::Other {
            for k in keys {
                let source = run.naive.as_ref().and_then(|n| n.source.get(k));
                s += &format!("    {} {:?} {}: {source:?}\n", k.scope.as_str(), k.ty, k.id);
            }
        }
    }
    s += &format!("  faults fired: {faults:?}\n");
    s += &format!("  client retries: {:?}", run.client.retries());
    s
}

/// The mock crate's sources, tests and manifest never name the world crate's `testing`
/// feature, which would let it write past the announcing interface, and this suite names
/// nothing of the world crate at all: it uses what an outside crate could.
#[test]
fn only_the_public_surface_is_used() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    // Built from pieces, so that this file does not name them itself.
    let testing_module = ["stripe_world", "::testing"].concat();
    let world_crate = ["ductkit_", "stripe_world"].concat();
    let mut files = vec![root.join("Cargo.toml")];
    let mut dirs = vec![root.join("src"), root.join("tests")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs" || e == "toml") {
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
        for line in text.lines().filter(|l| l.contains("stripe-world")) {
            assert!(
                !line.contains("testing"),
                "{} enables the world's testing feature: {line}",
                path.display()
            );
        }
        if path.components().any(|c| c.as_os_str() == "acceptance") {
            assert!(
                !text.contains(&world_crate),
                "{} names {world_crate}",
                path.display()
            );
        }
    }
}
