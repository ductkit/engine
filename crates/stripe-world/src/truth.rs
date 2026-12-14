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
/// per scope and type, so the generator picks one without scanning the world; and the live
/// objects per owner (`owners`), so a flow reads an invoice's lines or a customer's invoices
/// without scanning every object of the type.
#[derive(Default)]
pub(crate) struct Truth {
    entries: Vec<Entry>,
    history: BTreeMap<ObjectKey, Vec<(u64, u64, ChangeKind)>>,
    live: BTreeMap<AccountId, BTreeMap<ObjectType, LiveIds>>,
    owned: HashMap<OwnerKey, BTreeMap<u64, String>>,
}

/// One owner of live objects: the objects of `ty` in `scope` whose field `link` is `owner`.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct OwnerKey {
    scope: AccountId,
    ty: ObjectType,
    link: &'static str,
    owner: String,
}

/// An object's owners: `(link, owner)` pairs.
type Owners = Vec<(&'static str, String)>;

fn owned(ty: ObjectType, state: &Object) -> Owners {
    owners(state)
        .into_iter()
        .map(|(link, owner)| {
            debug_assert!(
                indexed(ty, link),
                "owners gives {link} for a type INDEXED does not list it for"
            );
            (link, owner.to_owned())
        })
        .collect()
}

/// The fields by which flows look up live objects (`Truth::live_owned`), and their values in
/// `state`: an invoice's lines and payments, a customer's or a subscription's invoices, a
/// customer's or an invoice's items, a subscription's items, an invoice's payment intents and
/// a customer's subscriptions and payment methods.
fn owners(state: &Object) -> Vec<(&'static str, &str)> {
    match state {
        Object::InvoiceLineItem(l) => vec![("invoice", l.invoice.as_str())],
        Object::InvoicePayment(p) => vec![("invoice", p.invoice.as_str())],
        Object::Invoice(i) => {
            let mut o = vec![("customer", i.customer.as_str())];
            o.extend(i.subscription.as_deref().map(|s| ("subscription", s)));
            o
        }
        Object::InvoiceItem(i) => {
            let mut o = vec![("customer", i.customer.as_str())];
            o.extend(i.invoice.as_deref().map(|s| ("invoice", s)));
            o
        }
        Object::SubscriptionItem(i) => vec![("subscription", i.subscription.as_str())],
        Object::PaymentIntent(p) => p
            .invoice
            .as_deref()
            .map(|i| ("invoice", i))
            .into_iter()
            .collect(),
        Object::Subscription(s) => vec![("customer", s.customer.as_str())],
        Object::PaymentMethod(p) => p
            .customer
            .as_deref()
            .map(|c| ("customer", c))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// The IDs of the live objects of one scope and type. The order is that of creation, except
/// that a deletion moves the last ID into the deleted one's place; it depends only on the
/// sequence of writes, so picks from it replay. Beside each ID, the `seq`s of the object's
/// creation and of its latest entry (`at`), so its current state is read without a lookup.
#[derive(Default)]
struct LiveIds {
    ids: Vec<String>,
    at: Vec<(u64, u64)>,
    index: HashMap<String, usize>,
}

impl LiveIds {
    fn insert(&mut self, id: &str, seq: u64) {
        self.index.insert(id.to_owned(), self.ids.len());
        self.ids.push(id.to_owned());
        self.at.push((seq, seq));
    }

    fn update(&mut self, id: &str, seq: u64) {
        if let Some(&i) = self.index.get(id) {
            self.at[i].1 = seq;
        }
    }

    fn remove(&mut self, id: &str) {
        let Some(i) = self.index.remove(id) else {
            return;
        };
        self.ids.swap_remove(i);
        self.at.swap_remove(i);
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
        let mut live = self.live_at::<T>(scope);
        live.sort_by_key(|&(created, _)| created);
        live.into_iter().map(|(_, t)| t).collect()
    }

    /// The current states of the live objects of type `T` in `scope`, in the order of
    /// `live_ids`.
    pub(crate) fn live_states<T: Model>(&self, scope: &AccountId) -> Vec<&T> {
        self.live_at::<T>(scope)
            .into_iter()
            .map(|(_, t)| t)
            .collect()
    }

    /// The live objects of type `T` in `scope` in the order of `live_ids`, each with the
    /// `seq` of its creation.
    fn live_at<T: Model>(&self, scope: &AccountId) -> Vec<(u64, &T)> {
        let Some(live) = self.live.get(scope).and_then(|types| types.get(&T::TYPE)) else {
            return Vec::new();
        };
        live.at
            .iter()
            .zip(&live.ids)
            .map(|(&(created, latest), id)| {
                let state = T::of(&self.entry(latest).state)
                    .unwrap_or_else(|| panic!("{id} in {scope:?} holds another type"));
                (created, state)
            })
            .collect()
    }

    /// The current states of the live objects of type `T` in `scope` whose field `link` is
    /// `owner`, in creation order: `all_live` filtered by that field, without the scan.
    /// Panics on a `link` that `owners` does not index for the type.
    pub(crate) fn live_owned<T: Model>(
        &self,
        scope: &AccountId,
        link: &'static str,
        owner: &str,
    ) -> Vec<&T> {
        assert!(
            indexed(T::TYPE, link),
            "{:?} objects are not indexed by {link}",
            T::TYPE
        );
        let key = OwnerKey {
            scope: scope.clone(),
            ty: T::TYPE,
            link,
            owner: owner.to_owned(),
        };
        let Some(ids) = self.owned.get(&key) else {
            return Vec::new();
        };
        ids.values()
            .map(|id| {
                let key = ObjectKey {
                    scope: scope.clone(),
                    ty: T::TYPE,
                    id: id.clone(),
                };
                let state = &self
                    .latest(&key)
                    .expect("an owned object was written")
                    .state;
                T::of(state).unwrap_or_else(|| panic!("{key:?} holds another type"))
            })
            .collect()
    }

    /// Moves the object between owners as its owners change from `before` to `after`
    /// (empty: not live). `created` is the `seq` of its creation, the owners' order.
    fn reown(&mut self, key: &ObjectKey, created: u64, before: Owners, after: Owners) {
        if before == after {
            return;
        }
        let owner_key = |(link, owner): &(&'static str, String)| OwnerKey {
            scope: key.scope.clone(),
            ty: key.ty,
            link,
            owner: owner.clone(),
        };
        for o in before.iter().filter(|o| !after.contains(o)) {
            let k = owner_key(o);
            if let Some(ids) = self.owned.get_mut(&k) {
                ids.remove(&created);
                if ids.is_empty() {
                    self.owned.remove(&k);
                }
            }
        }
        for o in after.iter().filter(|o| !before.contains(o)) {
            self.owned
                .entry(owner_key(o))
                .or_default()
                .insert(created, key.id.clone());
        }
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
        let live = self
            .live
            .entry(key.scope.clone())
            .or_default()
            .entry(key.ty)
            .or_default();
        match kind {
            ChangeKind::Created => live.insert(&key.id, seq),
            ChangeKind::Updated => live.update(&key.id, seq),
            ChangeKind::Deleted => live.remove(&key.id),
        }
        let before = match kind {
            ChangeKind::Created => Owners::new(),
            ChangeKind::Updated | ChangeKind::Deleted => self
                .latest(&key)
                .map(|e| owned(key.ty, &e.state))
                .unwrap_or_default(),
        };
        let after = match kind {
            ChangeKind::Deleted => Owners::new(),
            ChangeKind::Created | ChangeKind::Updated => owned(key.ty, &state),
        };
        let history = self.history.entry(key.clone()).or_default();
        let version = history.last().map_or(1, |&(_, v, _)| v + 1);
        history.push((seq, version, kind));
        let created = history[0].0;
        self.reown(&key, created, before, after);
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

/// The `(type, link)` pairs `owners` produces: the one list `live_owned` accepts. `owned`
/// asserts (in debug and test builds) that `owners` produces no other, and
/// `live_owned_is_all_live_filtered_by_its_owner` that it produces each of these.
const INDEXED: &[(ObjectType, &str)] = &[
    (ObjectType::InvoiceLineItem, "invoice"),
    (ObjectType::InvoicePayment, "invoice"),
    (ObjectType::Invoice, "customer"),
    (ObjectType::Invoice, "subscription"),
    (ObjectType::InvoiceItem, "customer"),
    (ObjectType::InvoiceItem, "invoice"),
    (ObjectType::SubscriptionItem, "subscription"),
    (ObjectType::PaymentIntent, "invoice"),
    (ObjectType::Subscription, "customer"),
    (ObjectType::PaymentMethod, "customer"),
];

/// Whether `owners` indexes objects of `ty` by `link`.
fn indexed(ty: ObjectType, link: &str) -> bool {
    INDEXED.contains(&(ty, link))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use std::time::Duration;

    use super::*;
    use crate::types::invoice::Invoice;
    use crate::types::invoice_item::InvoiceItem;
    use crate::types::invoice_line_item::InvoiceLineItem;
    use crate::types::invoice_payment::InvoicePayment;
    use crate::types::payment_intent::PaymentIntent;
    use crate::types::payment_method::PaymentMethod;
    use crate::types::subscription::Subscription;
    use crate::types::subscription_item::SubscriptionItem;
    use crate::{AccountsConfig, HistoryConfig, Rates, World, WorldConfig};

    /// `live_owned` is `all_live` filtered by the owner, for every indexed owner of a busy
    /// world, in every scope.
    #[test]
    fn live_owned_is_all_live_filtered_by_its_owner() {
        let w = World::new(WorldConfig {
            seed: 7,
            start: SimTime(1_767_225_600_000),
            silent_changes: true,
            accounts: AccountsConfig {
                platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
                initial: 1,
                ..AccountsConfig::default()
            },
            nested_list_page_size: 10,
            rates: Rates {
                create_customer: 6.0,
                delete_customer: 0.8,
                create_product: 1.5,
                create_price: 2.0,
                start_subscription: 2.0,
                cancel_subscription: 1.0,
                one_off_invoice: 1.5,
                create_invoice_item: 1.0,
                delete_invoice_item: 0.4,
                one_off_payment: 2.0,
                detach_payment_method: 0.4,
                checkout: 1.0,
                ..Rates::default()
            },
            history: Some(HistoryConfig {
                duration: Duration::from_secs(2 * 86_400),
                scale: 1.0,
            }),
        });
        fn check<T: Model>(t: &Truth, scope: &AccountId, link: &'static str) -> usize {
            let all = t.all_live::<T>(scope);
            let mut checked = 0;
            let mut seen = std::collections::BTreeSet::new();
            for o in &all {
                for (l, owner) in owned(T::TYPE, &(*o).clone().into()) {
                    if l != link || !seen.insert(owner.clone()) {
                        continue;
                    }
                    let want: Vec<Object> = all
                        .iter()
                        .map(|&x| x.clone().into())
                        .filter(|x: &Object| owned(T::TYPE, x).contains(&(link, owner.clone())))
                        .collect();
                    let got: Vec<Object> = t
                        .live_owned::<T>(scope, link, &owner)
                        .into_iter()
                        .map(|x| x.clone().into())
                        .collect();
                    assert_eq!(format!("{got:?}"), format!("{want:?}"), "{link} {owner}");
                    checked += 1;
                }
            }
            checked
        }
        // Owners checked per `INDEXED` pair, over every scope: each pair is checked, and
        // each one checked is in `INDEXED`.
        let mut checked: BTreeMap<(ObjectType, &str), usize> = BTreeMap::new();
        for (scope, _) in w.scopes() {
            let t = &w.truth;
            let mut add = |ty: ObjectType, link: &'static str, n: usize| {
                *checked.entry((ty, link)).or_default() += n;
            };
            add(
                ObjectType::InvoiceLineItem,
                "invoice",
                check::<InvoiceLineItem>(t, &scope, "invoice"),
            );
            add(
                ObjectType::InvoicePayment,
                "invoice",
                check::<InvoicePayment>(t, &scope, "invoice"),
            );
            add(
                ObjectType::Invoice,
                "customer",
                check::<Invoice>(t, &scope, "customer"),
            );
            add(
                ObjectType::Invoice,
                "subscription",
                check::<Invoice>(t, &scope, "subscription"),
            );
            add(
                ObjectType::InvoiceItem,
                "customer",
                check::<InvoiceItem>(t, &scope, "customer"),
            );
            add(
                ObjectType::InvoiceItem,
                "invoice",
                check::<InvoiceItem>(t, &scope, "invoice"),
            );
            add(
                ObjectType::SubscriptionItem,
                "subscription",
                check::<SubscriptionItem>(t, &scope, "subscription"),
            );
            add(
                ObjectType::PaymentIntent,
                "invoice",
                check::<PaymentIntent>(t, &scope, "invoice"),
            );
            add(
                ObjectType::Subscription,
                "customer",
                check::<Subscription>(t, &scope, "customer"),
            );
            add(
                ObjectType::PaymentMethod,
                "customer",
                check::<PaymentMethod>(t, &scope, "customer"),
            );
        }
        let pairs: Vec<(ObjectType, &str)> = checked.keys().copied().collect();
        let mut indexed = INDEXED.to_vec();
        indexed.sort();
        assert_eq!(pairs, indexed);
        for (pair, n) in &checked {
            assert!(*n > 0, "no owner of {pair:?} checked");
        }
    }
}
