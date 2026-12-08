//! The relay client for a relay service with more than one instance (section 6.8).

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use async_trait::async_trait;
use ductkit_engine::{AgentId, ChannelKey, Duplex, Relay, RelayError};
use ductkit_relay_proto::{EngineAuthKey, Transport};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::RelayClient;

/// A `Relay` across the instances of a relay service.
///
/// It keeps one [`RelayClient`] for each address in its `instances` channel. When the
/// addresses change, it adds and drops clients. Its list of agents holds the lists of all
/// clients. `open` goes to the client whose list has the agent.
///
/// Dropping it stops its task and drops all its clients, which closes their connections.
pub struct MultiRelayClient<T: Transport> {
    inner: Arc<Inner<T>>,
    task: JoinHandle<()>,
    key: ChannelKey,
}

/// The state that the client, its task and the watchers of the member lists share.
struct Inner<T: Transport> {
    members: Mutex<BTreeMap<SocketAddr, Member<T>>>,
    /// The merged list of the agents of all members.
    agents: watch::Sender<Vec<AgentId>>,
}

/// The client for one instance address.
struct Member<T: Transport> {
    client: Arc<RelayClient<T>>,
    list: watch::Receiver<Vec<AgentId>>,
    /// The task that merges the lists again on each change of this member's list.
    watcher: JoinHandle<()>,
}

impl<T: Transport> Drop for Member<T> {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

impl<T: Transport> MultiRelayClient<T> {
    /// Makes the client and starts its task.
    ///
    /// `instances` holds the addresses of the instances that have agents of the project.
    /// `dial` makes a transport for one address. Each `RelayClient` authenticates with the
    /// token ID and the engine auth key. The engine uses `key` for the secure channel.
    ///
    /// # Panics
    ///
    /// This spawns tasks, so call it in a tokio runtime.
    pub fn new(
        instances: watch::Receiver<Vec<SocketAddr>>,
        dial: impl Fn(SocketAddr) -> T + Send + Sync + 'static,
        token_id: String,
        auth_key: EngineAuthKey,
        key: ChannelKey,
    ) -> Self {
        let inner = Arc::new(Inner {
            members: Mutex::new(BTreeMap::new()),
            agents: watch::Sender::new(Vec::new()),
        });
        let make = {
            let key = key.clone();
            move |addr| {
                RelayClient::new(dial(addr), token_id.clone(), auth_key.clone(), key.clone())
            }
        };
        let task = tokio::spawn(follow_instances(instances, make, inner.clone()));
        MultiRelayClient { inner, task, key }
    }
}

impl<T: Transport> Drop for MultiRelayClient<T> {
    fn drop(&mut self) {
        self.task.abort();
        // Drop the clients now, and not only when the task ends.
        let members = std::mem::take(&mut *self.inner.lock());
        drop(members);
    }
}

impl<T: Transport> Inner<T> {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<SocketAddr, Member<T>>> {
        self.members.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes the members match `wanted`: drops the members of other addresses, and adds a
    /// member for each new address.
    fn update(
        self: &Arc<Self>,
        wanted: &BTreeSet<SocketAddr>,
        make: &impl Fn(SocketAddr) -> RelayClient<T>,
    ) {
        let removed: Vec<Member<T>> = {
            let mut members = self.lock();
            let gone: Vec<SocketAddr> = members
                .keys()
                .filter(|addr| !wanted.contains(addr))
                .copied()
                .collect();
            let removed = gone
                .iter()
                .filter_map(|addr| members.remove(addr))
                .collect();
            for addr in wanted {
                if members.contains_key(addr) {
                    continue;
                }
                tracing::debug!(%addr, "the relay client adds an instance");
                let client = Arc::new(make(*addr));
                let list = client.subscribe();
                let watcher = tokio::spawn(watch_member(Arc::downgrade(self), list.clone()));
                members.insert(
                    *addr,
                    Member {
                        client,
                        list,
                        watcher,
                    },
                );
            }
            removed
        };
        for member in &removed {
            tracing::debug!(agents = ?*member.list.borrow(), "the relay client drops an instance");
        }
        // This drops the clients outside the lock.
        drop(removed);
        self.publish();
    }

    /// Sends the merged list of all members, if it changed.
    fn publish(&self) {
        let members = self.lock();
        let merged: Vec<AgentId> = members
            .values()
            .flat_map(|member| member.list.borrow().clone())
            .collect();
        self.agents.send_if_modified(|current| {
            if *current == merged {
                false
            } else {
                *current = merged;
                true
            }
        });
    }

    /// Returns the client whose list has `agent`.
    fn client_of(&self, agent: &AgentId) -> Option<Arc<RelayClient<T>>> {
        self.lock()
            .values()
            .find(|member| member.list.borrow().contains(agent))
            .map(|member| member.client.clone())
    }
}

/// Follows the instance addresses until their sender is dropped. Then the members stay.
async fn follow_instances<T: Transport>(
    mut instances: watch::Receiver<Vec<SocketAddr>>,
    make: impl Fn(SocketAddr) -> RelayClient<T>,
    inner: Arc<Inner<T>>,
) {
    loop {
        let wanted: BTreeSet<SocketAddr> = instances.borrow_and_update().iter().copied().collect();
        inner.update(&wanted, &make);
        if instances.changed().await.is_err() {
            return;
        }
    }
}

/// Merges the lists again on each change of one member's list.
async fn watch_member<T: Transport>(
    inner: Weak<Inner<T>>,
    mut list: watch::Receiver<Vec<AgentId>>,
) {
    while list.changed().await.is_ok() {
        let Some(inner) = inner.upgrade() else {
            return;
        };
        inner.publish();
    }
}

#[async_trait]
impl<T: Transport> Relay for MultiRelayClient<T> {
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        self.inner.agents.subscribe()
    }

    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError> {
        match self.inner.client_of(agent) {
            Some(client) => client.open(agent).await,
            None => Err(RelayError::NotConnected(agent.clone())),
        }
    }

    fn channel_key(&self) -> ChannelKey {
        self.key.clone()
    }
}
