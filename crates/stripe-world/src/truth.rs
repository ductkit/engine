//! The truth log: one append-only entry per write (spec 8.1).

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use crate::id::AccountId;
use crate::registry::{Model, Object, ObjectKey, ObjectType};
use crate::time::SimTime;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChangeKind {
    Created,
    Updated,
    Deleted,
}

/// Whether a request or the passing of time caused a write.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    Request,
    Time,
}

/// The flow step a write belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cause {
    pub flow: &'static str,
    pub run: u64,
    pub step: u32,
    pub origin: Origin,
}

/// How a recorded write was announced.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Announced {
    /// The ordinals of the events the write emitted.
    Events(Vec<u64>),
    ByParent,
    ScopeEvent,
    Silent,
}

/// One write.
#[derive(Clone, Debug)]
pub struct Entry {
    /// Global, gap-free, from 1: the entry's index plus one.
    pub seq: u64,
    pub at: SimTime,
    pub key: ObjectKey,
    /// Per object, from 1.
    pub version: u64,
    pub kind: ChangeKind,
    /// The internal state after the write; for a delete, the last state.
    pub(crate) state: Object,
    pub announced: Announced,
    pub cause: Cause,
}

/// The log, with each object's history of `(seq, version, kind)` in `seq` order, so the
/// state of an object as of a `seq` is a binary search away, and the IDs of the live objects
/// per scope and type, so the generator picks one without scanning the world.
#[derive(Default)]
pub(crate) struct Truth {
    entries: Vec<Entry>,
    history: BTreeMap<ObjectKey, Vec<(u64, u64, ChangeKind)>>,
    live: BTreeMap<AccountId, BTreeMap<ObjectType, LiveIds>>,
}

/// The IDs of the live objects of one scope and type. The order is that of creation, except
/// that a deletion moves the last ID into the deleted one's place; it depends only on the
/// sequence of writes, so picks from it replay.
#[derive(Default)]
struct LiveIds {
    ids: Vec<String>,
    index: HashMap<String, usize>,
}

impl LiveIds {
    fn insert(&mut self, id: &str) {
        self.index.insert(id.to_owned(), self.ids.len());
        self.ids.push(id.to_owned());
    }

    fn remove(&mut self, id: &str) {
        let Some(i) = self.index.remove(id) else {
            return;
        };
        self.ids.swap_remove(i);
        if let Some(moved) = self.ids.get(i) {
            self.index.insert(moved.clone(), i);
        }
    }
}

impl Truth {
    pub(crate) fn len(&self) -> u64 {
        self.entries.len() as u64
    }

    /// Entries by index: `range` `a..b` holds the entries with `seq` in `a + 1..=b`.
    pub(crate) fn entries(&self, range: Range<u64>) -> &[Entry] {
        &self.entries[range.start as usize..range.end as usize]
    }

    /// `entries`, to rewrite how they were announced (a step's events are renumbered when
    /// they are sorted into the declared order).
    pub(crate) fn entries_mut(&mut self, range: Range<u64>) -> &mut [Entry] {
        &mut self.entries[range.start as usize..range.end as usize]
    }

    /// The entry with `seq`.
    pub(crate) fn entry(&self, seq: u64) -> &Entry {
        &self.entries[(seq - 1) as usize]
    }

    /// The object's latest entry, deleted or not.
    pub(crate) fn latest(&self, key: &ObjectKey) -> Option<&Entry> {
        let &(seq, _, _) = self.history.get(key)?.last()?;
        Some(self.entry(seq))
    }

    /// The object's current state, unless it does not exist or is deleted.
    pub(crate) fn live(&self, key: &ObjectKey) -> Option<&Object> {
        self.latest(key)
            .filter(|e| e.kind != ChangeKind::Deleted)
            .map(|e| &e.state)
    }

    /// The object's last entry with a `seq` up to `seq`, deleted or not, and the `seq` of its
    /// creation; `None` if the object did not exist yet.
    pub(crate) fn as_of(&self, key: &ObjectKey, seq: u64) -> Option<(&Entry, u64)> {
        let history = self.history.get(key)?;
        let n = history.partition_point(|&(s, _, _)| s <= seq);
        let &(at, _, _) = history.get(n.checked_sub(1)?)?;
        Some((self.entry(at), history[0].0))
    }

    /// The object's entries with a `seq` up to `seq`, oldest first, each with the `seq` of the
    /// object's creation; empty if it did not exist yet.
    pub(crate) fn versions_to(&self, key: &ObjectKey, seq: u64) -> Vec<(&Entry, u64)> {
        let Some(history) = self.history.get(key) else {
            return Vec::new();
        };
        let created = history[0].0;
        history
            .iter()
            .take_while(|&&(s, _, _)| s <= seq)
            .map(|&(s, _, _)| (self.entry(s), created))
            .collect()
    }

    /// The keys of every object of type `ty` in `scope` ever written, in key order.
    pub(crate) fn keys<'a>(
        &'a self,
        scope: &'a AccountId,
        ty: ObjectType,
    ) -> impl Iterator<Item = &'a ObjectKey> {
        let start = ObjectKey {
            scope: scope.clone(),
            ty,
            id: String::new(),
        };
        self.history
            .range(start..)
            .map(|(k, _)| k)
            .take_while(move |k| k.scope == *scope && k.ty == ty)
    }

    /// The keys of every object ever written, in key order.
    pub(crate) fn all_keys(&self) -> impl Iterator<Item = &ObjectKey> {
        self.history.keys()
    }

    /// The newest entry.
    pub(crate) fn last(&self) -> Option<&Entry> {
        self.entries.last()
    }

    /// The current states of the live objects of type `T` in `scope`, in creation order.
    pub(crate) fn all_live<T: Model>(&self, scope: &AccountId) -> Vec<&T> {
        let mut live: Vec<(u64, &T)> = self
            .live_ids(scope, T::TYPE)
            .iter()
            .map(|id| {
                let key = ObjectKey {
                    scope: scope.clone(),
                    ty: T::TYPE,
                    id: id.clone(),
                };
                let history = &self.history[&key];
                let state = T::of(&self.entry(history[history.len() - 1].0).state)
                    .unwrap_or_else(|| panic!("{key:?} holds another type"));
                (history[0].0, state)
            })
            .collect();
        live.sort_by_key(|&(created, _)| created);
        live.into_iter().map(|(_, t)| t).collect()
    }

    /// The IDs of the live objects of type `ty` in `scope`, in the order `LiveIds` describes.
    pub(crate) fn live_ids(&self, scope: &AccountId, ty: ObjectType) -> &[String] {
        self.live
            .get(scope)
            .and_then(|types| types.get(&ty))
            .map_or(&[], |live| &live.ids)
    }

    /// Appends a write and returns its `seq`. The version follows the object's last one.
    pub(crate) fn append(
        &mut self,
        at: SimTime,
        key: ObjectKey,
        kind: ChangeKind,
        state: Object,
        announced: Announced,
        cause: Cause,
    ) -> u64 {
        let seq = self.len() + 1;
        if kind != ChangeKind::Updated {
            let live = self
                .live
                .entry(key.scope.clone())
                .or_default()
                .entry(key.ty)
                .or_default();
            match kind {
                ChangeKind::Created => live.insert(&key.id),
                _ => live.remove(&key.id),
            }
        }
        let history = self.history.entry(key.clone()).or_default();
        let version = history.last().map_or(1, |&(_, v, _)| v + 1);
        history.push((seq, version, kind));
        self.entries.push(Entry {
            seq,
            at,
            key,
            version,
            kind,
            state,
            announced,
            cause,
        });
        seq
    }
}
