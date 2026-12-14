//! Truth reads and the latest-state subscription (spec 12.1): the truth log, the latest
//! state and one object, rendered at an API version the caller names, and a stream of the
//! latest state followed by every change.
//!
//! An object is rendered as an unexpanded retrieve serves it at that version, by the world's
//! renderer directly: never through HTTP, the request gate or payload validation.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{
    AccountId, Announced, Cause, ChangeKind, Entry, ExpandTree, Found, ObjectKey, ObjectType,
    SimTime, World, descriptor, render,
};
use futures_core::Stream;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::handle::Shared;

/// The live updates a subscriber may have waiting before it counts as lagged.
const BUFFER: usize = 1024;

/// An object's state at one API version.
#[derive(Clone, PartialEq, Debug)]
pub enum TruthState {
    /// The object as an unexpanded retrieve serves it.
    Live(Value),
    /// Deleted, whatever the type's delete style.
    Deleted,
}

/// One truth log entry (spec 8.1), its state rendered at one API version.
///
/// The state is the entry's own object as of the entry. An object embedding another (a
/// subscription or subscription item embedding its price; at acacia also `plan` and invoice
/// lines) gets no entry of its own when the embedded object changes, so the last entry of
/// such an object may carry a stale embedded body; `MockStripe::state` renders it afresh.
#[derive(Clone, PartialEq, Debug)]
pub struct TruthEntry {
    /// Global, gap-free, from 1.
    pub seq: u64,
    pub at: SimTime,
    pub key: ObjectKey,
    /// Per object, from 1.
    pub version: u64,
    pub kind: ChangeKind,
    /// The state the entry recorded; for a subscription's snapshot, the latest state.
    pub state: TruthState,
    /// The IDs of the snapshot events the write emitted; empty for a write announced by its
    /// parent, by a scope event, or silently.
    pub events: Vec<String>,
    pub cause: Cause,
}

/// Which objects a subscription covers. `None` means all; an empty list matches nothing.
#[derive(Clone, Default, Debug)]
pub struct SubscribeFilter {
    pub types: Option<Vec<ObjectType>>,
    pub scopes: Option<Vec<AccountId>>,
}

impl SubscribeFilter {
    fn matches(&self, key: &ObjectKey) -> bool {
        self.types.as_ref().is_none_or(|t| t.contains(&key.ty))
            && self.scopes.as_ref().is_none_or(|s| s.contains(&key.scope))
    }
}

/// One item of a subscription.
// Not boxed: items move straight to the consumer, and `Update(e)` matches without a box.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq, Debug)]
pub enum SubscriptionItem {
    /// An object's latest state (the snapshot), or one change (after `Synced`).
    Update(TruthEntry),
    /// The snapshot is complete; changes follow.
    Synced,
    /// The subscriber fell behind and was dropped: the stream ends. Resubscribe for a fresh
    /// snapshot.
    Lagged,
}

/// Whether the world has the type at `v`.
fn has_type(ty: ObjectType, v: ApiVersion) -> bool {
    descriptor(ty).since <= v
}

/// The object's state at `v`, as of truth `seq` `as_of`; `None` if it did not exist yet.
fn render_state(world: &World, v: ApiVersion, key: &ObjectKey, as_of: u64) -> Option<TruthState> {
    let view = world.view(key.scope.clone(), v, as_of);
    // Embedded lists are cut to the page size by their parent's renderer. A type with no
    // retrieve endpoint (invoice lines) renders unexpanded as its sub-list serves it
    // (spec 12.1), which is the same renderer.
    Some(match view.find(key.ty, &key.id)? {
        Found::Live(obj) => TruthState::Live(render(&view, &obj, &ExpandTree::default())),
        Found::Deleted(_) => TruthState::Deleted,
    })
}

/// `entry` at `v`, its state rendered as of truth `seq` `as_of` (at least `entry.seq`);
/// `None` for a type the version does not have.
fn truth_entry(world: &World, v: ApiVersion, entry: &Entry, as_of: u64) -> Option<TruthEntry> {
    if !has_type(entry.key.ty, v) {
        return None;
    }
    let events = match &entry.announced {
        Announced::Events(ordinals) => ordinals
            .iter()
            .map(|&o| world.events()[(o - 1) as usize].id.clone())
            .collect(),
        Announced::ByParent | Announced::ScopeEvent | Announced::Silent => Vec::new(),
    };
    Some(TruthEntry {
        seq: entry.seq,
        at: entry.at,
        key: entry.key.clone(),
        version: entry.version,
        kind: entry.kind,
        state: render_state(world, v, &entry.key, as_of)
            .expect("an entry's object exists as of its own seq and every later one"),
        events,
        cause: entry.cause,
    })
}

/// The entries with `seq` in `range.start + 1..=range.end`, cut to the log.
pub(crate) fn truth_log(world: &World, v: ApiVersion, range: Range<u64>) -> Vec<TruthEntry> {
    let end = range.end.min(world.truth_len());
    let start = range.start.min(end);
    world
        .entries(start..end)
        .iter()
        .filter_map(|e| truth_entry(world, v, e, e.seq))
        .collect()
}

/// The latest state of every object that ever existed, in every scope.
pub(crate) fn state(world: &World, v: ApiVersion) -> BTreeMap<ObjectKey, TruthState> {
    let now = world.truth_len();
    world
        .keys()
        .filter(|k| has_type(k.ty, v))
        .filter_map(|k| Some((k.clone(), render_state(world, v, k, now)?)))
        .collect()
}

/// The latest state of one object; `None` if it never existed or its type is not in `v`.
pub(crate) fn object(world: &World, v: ApiVersion, key: &ObjectKey) -> Option<TruthState> {
    if !has_type(key.ty, v) {
        return None;
    }
    render_state(world, v, key, world.truth_len())
}

/// The subscribers of one mock. Lives with the world, under its lock.
#[derive(Default)]
pub(crate) struct Subscribers {
    list: Vec<Subscriber>,
}

/// The mock's side of one subscription.
struct Subscriber {
    version: ApiVersion,
    filter: SubscribeFilter,
    tx: mpsc::Sender<SubscriptionItem>,
    lagged: Arc<AtomicBool>,
}

impl Subscribers {
    /// Sends every subscriber the entries from index `from` to the end of the log that match
    /// its filter, rendered as of each entry. A subscriber whose buffer is full is marked
    /// lagged and dropped; one whose stream was dropped is unregistered.
    pub(crate) fn publish(&mut self, world: &World, from: u64) {
        let entries = world.entries(from..world.truth_len());
        self.list.retain(|s| {
            if s.tx.is_closed() {
                return false;
            }
            for e in entries.iter().filter(|e| s.filter.matches(&e.key)) {
                let Some(t) = truth_entry(world, s.version, e, e.seq) else {
                    continue;
                };
                match s.tx.try_send(SubscriptionItem::Update(t)) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        s.lagged.store(true, Ordering::SeqCst);
                        return false;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return false,
                }
            }
            true
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.list.len()
    }
}

/// Subscribes at `v`: the snapshot is taken and the subscriber registered under one world
/// lock, so the changes that follow start right after the snapshot.
pub(crate) fn subscribe(shared: &Shared, v: ApiVersion, filter: SubscribeFilter) -> Subscription {
    let mut sim = shared.lock();
    let sim = &mut *sim;
    let world = &sim.world;
    let now = world.truth_len();
    let mut pending: VecDeque<SubscriptionItem> = world
        .keys()
        .filter(|k| filter.matches(k))
        .filter_map(|k| {
            let latest = world.latest(k).expect("a written object has an entry");
            truth_entry(world, v, latest, now)
        })
        .map(SubscriptionItem::Update)
        .collect();
    pending.push_back(SubscriptionItem::Synced);
    let (tx, rx) = mpsc::channel(BUFFER);
    let lagged = Arc::new(AtomicBool::new(false));
    sim.subscribers.list.push(Subscriber {
        version: v,
        filter,
        tx,
        lagged: lagged.clone(),
    });
    Subscription {
        pending,
        rx,
        lagged,
        done: false,
    }
}

/// The subscriber's stream: the snapshot, `Synced`, then the changes; `Lagged` last if it
/// fell behind.
pub(crate) struct Subscription {
    pending: VecDeque<SubscriptionItem>,
    rx: mpsc::Receiver<SubscriptionItem>,
    lagged: Arc<AtomicBool>,
    done: bool,
}

impl Stream for Subscription {
    type Item = SubscriptionItem;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<SubscriptionItem>> {
        let this = self.get_mut();
        if let Some(item) = this.pending.pop_front() {
            return Poll::Ready(Some(item));
        }
        if this.done {
            return Poll::Ready(None);
        }
        match this.rx.poll_recv(cx) {
            Poll::Ready(Some(item)) => Poll::Ready(Some(item)),
            Poll::Ready(None) => {
                this.done = true;
                if this.lagged.load(Ordering::SeqCst) {
                    Poll::Ready(Some(SubscriptionItem::Lagged))
                } else {
                    Poll::Ready(None)
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;
    use crate::Config;

    #[test]
    fn a_dropped_stream_is_unregistered() {
        let shared = Shared::new(&Config::new(7, ApiVersion::Endive));
        let s = subscribe(&shared, ApiVersion::Endive, SubscribeFilter::default());
        let kept = subscribe(&shared, ApiVersion::Endive, SubscribeFilter::default());
        assert_eq!(shared.lock().subscribers.len(), 2);
        drop(s);
        // Releasing the lock publishes, which unregisters closed streams.
        drop(shared.lock());
        assert_eq!(shared.lock().subscribers.len(), 1);
        drop(kept);
    }
}
