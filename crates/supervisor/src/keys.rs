//! The key set of a dynamic supervisor (design section 5.6).

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::watch;

/// A key of a dynamic child. `Display` gives the name of the child.
pub trait Key: Clone + Ord + fmt::Display + Send + Sync + 'static {}

impl<T: Clone + Ord + fmt::Display + Send + Sync + 'static> Key for T {}

/// The map from each key to its generation.
pub(crate) type Generations<K> = BTreeMap<K, u64>;

/// The keys of a dynamic supervisor. It is the only source of truth for its children.
/// A clone is a second handle to the same set.
///
/// Code that holds a clone calls `insert` and `discard`. The dynamic supervisor starts a
/// child for each new key, and stops the child of each removed key. The set keeps its keys
/// also when no supervisor reads it, for example while the dynamic supervisor restarts.
pub struct KeySet<K> {
    shared: Arc<Shared<K>>,
}

/// The state that all clones of a `KeySet` share.
struct Shared<K> {
    sender: watch::Sender<Generations<K>>,
    /// The next generation.
    next: AtomicU64,
}

impl<K> Clone for KeySet<K> {
    fn clone(&self) -> Self {
        KeySet {
            shared: self.shared.clone(),
        }
    }
}

impl<K: Key + fmt::Debug> fmt::Debug for KeySet<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set()
            .entries(self.shared.sender.borrow().keys())
            .finish()
    }
}

impl<K: Key> KeySet<K> {
    /// Makes an empty set.
    pub fn new() -> Self {
        KeySet {
            shared: Arc::new(Shared {
                sender: watch::Sender::new(BTreeMap::new()),
                next: AtomicU64::new(0),
            }),
        }
    }

    /// Adds a key. A key that was not in the set gets a new generation. Returns false if the
    /// set already has it.
    pub fn insert(&self, key: K) -> bool {
        // `send_if_modified` changes the value also when no receiver exists.
        self.shared
            .sender
            .send_if_modified(|map| match map.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(self.generation());
                    true
                }
                Entry::Occupied(_) => false,
            })
    }

    /// Removes a key. The supervisor stops its child. Returns false if the set does not have
    /// it.
    pub fn discard(&self, key: &K) -> bool {
        self.shared
            .sender
            .send_if_modified(|map| map.remove(key).is_some())
    }

    /// Replaces the whole set, for example after a full list of the connected accounts.
    /// A key that stays keeps its generation.
    pub fn replace(&self, keys: BTreeSet<K>) {
        self.shared.sender.send_if_modified(|map| {
            let before = map.len();
            map.retain(|key, _| keys.contains(key));
            let mut changed = map.len() != before;
            for key in keys {
                if let Entry::Vacant(entry) = map.entry(key) {
                    entry.insert(self.generation());
                    changed = true;
                }
            }
            changed
        });
    }

    /// A copy of the keys now.
    pub fn keys(&self) -> BTreeSet<K> {
        self.shared.sender.borrow().keys().cloned().collect()
    }

    /// A receiver of the keys and their generations, for a dynamic supervisor.
    pub(crate) fn subscribe(&self) -> watch::Receiver<Generations<K>> {
        self.shared.sender.subscribe()
    }

    /// A new generation. No two calls on the clones of one set give the same value.
    fn generation(&self) -> u64 {
        self.shared.next.fetch_add(1, Ordering::Relaxed)
    }
}

impl<K: Key> Default for KeySet<K> {
    fn default() -> Self {
        KeySet::new()
    }
}
