//! The state of the limiter. It is behind one mutex, and the driver task and the callers change it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::config::{ConfigError, LimitConfig, LimiterConfig, NodeConfig, Policy};
use crate::event::{BackoffIgnoredReason, LimiterEvent};
use crate::limit::{Limit, LimitKey};
use crate::limiter::{
    AcquireError, BreakerSnapshot, Effect, Health, LimitSnapshot, NodeSnapshot, Outcome, Request,
    Snapshot,
};
use crate::policy::{self, stride};
use crate::recovery::{Breaker, BreakerState, RetryBudget, Transition};
use crate::tree::{Node, NodeId, NodePath, Tree, WaiterId, is_leaf};

/// A request that waits for its grant.
#[derive(Debug)]
pub(crate) struct Waiter {
    pub node: NodeId,
    /// The limits that the request names itself.
    pub limits: Vec<String>,
    pub cost: u32,
    pub attempt: u32,
    pub not_before: Option<Instant>,
    /// When the request started to wait.
    pub since: Instant,
    /// The nodes whose retry budget holds a reservation for this request.
    pub budgets: Vec<NodeId>,
    pub tx: oneshot::Sender<Reply>,
}

/// What the limiter took for a grant. A `Permit` holds it.
#[derive(Debug)]
pub(crate) struct Grant {
    /// The number of the grant. A later grant has a larger number.
    pub seq: u64,
    pub granted_at: Instant,
    /// The nodes from the root to the leaf.
    pub nodes: Vec<NodeId>,
    /// Each limit that the grant used.
    pub limits: Vec<String>,
    pub cost: u32,
    /// The nodes whose retry budget holds a reservation for this request.
    pub budgets: Vec<NodeId>,
    /// The amount that a first attempt added to the retry budget of each node.
    pub ratio_added: Vec<(NodeId, f64)>,
}

pub(crate) type Reply = Result<Grant, AcquireError>;

pub(crate) struct State {
    pub config: LimiterConfig,
    pub tree: Tree,
    pub limits: BTreeMap<String, Limit>,
    /// Limits that a reconfiguration removed while permits that use them were in flight. No new
    /// request uses them. Each one goes when its last permit finishes, or comes back to
    /// `limits` if a new configuration has its key again.
    draining: BTreeMap<String, Limit>,
    waiters: HashMap<WaiterId, Waiter>,
    next_waiter: WaiterId,
    /// The events to send after the lock is released.
    pub events: Vec<LimiterEvent>,
    pub rng: StdRng,
    /// `Limiter::close_and_wait` closed the limiter. No request can wait after this.
    closed: bool,
    /// `Limiter::follow` got a configuration that is not valid. No request can wait after
    /// this.
    pub failed: Option<ConfigError>,
}

fn push_unique(keys: &mut Vec<String>, key: &str) {
    if !keys.iter().any(|k| k == key) {
        keys.push(key.to_owned());
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

impl State {
    pub fn new(config: LimiterConfig, now: Instant) -> State {
        let tree = Tree::new(&config.root, now);
        let limits = config
            .limits
            .iter()
            .map(|(k, c)| (k.clone(), Limit::new(c.clone(), None, now)))
            .collect();
        let seed = config.seed.unwrap_or_else(rand::random);
        State {
            tree,
            limits,
            draining: BTreeMap::new(),
            waiters: HashMap::new(),
            next_waiter: 0,
            events: Vec::new(),
            rng: StdRng::seed_from_u64(seed),
            config,
            closed: false,
            failed: None,
        }
    }

    /// The template for a key that no fixed limit has: the longest matching prefix.
    fn template_for(&self, key: &str) -> Option<(&String, &LimitConfig)> {
        self.config
            .limit_templates
            .iter()
            .filter(|(prefix, _)| key.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
    }

    /// Makes the limit if it does not exist. Returns false if no limit and no template has
    /// the key.
    fn ensure_limit(&mut self, key: &str, now: Instant) -> bool {
        if self.limits.contains_key(key) {
            return true;
        }
        let (cfg, template) = if let Some(cfg) = self.config.limits.get(key) {
            (cfg.clone(), None)
        } else if let Some((prefix, cfg)) = self.template_for(key) {
            (cfg.clone(), Some(prefix.clone()))
        } else {
            return false;
        };
        let limit = match self.draining.remove(key) {
            // The key comes back: the limit keeps the count of its permits in flight.
            Some(mut l) => {
                l.advance(now, key, &mut self.events);
                l.reconfigure(cfg, template, now);
                l
            }
            None => Limit::new(cfg, template, now),
        };
        self.limits.insert(key.to_owned(), limit);
        true
    }

    /// The keys of the limits of a request: those of the nodes on its path, then its own,
    /// with no repeats.
    fn limits_of(&self, node: NodeId, own: &[String]) -> Vec<String> {
        let mut keys = Vec::new();
        for id in self.tree.path_to(node) {
            for k in &self.tree.node(id).cfg.limits {
                push_unique(&mut keys, k);
            }
        }
        for k in own {
            push_unique(&mut keys, k);
        }
        keys
    }

    /// Checks a request and adds it to the queue of its leaf.
    pub fn enqueue(
        &mut self,
        req: Request,
        now: Instant,
    ) -> Result<(WaiterId, oneshot::Receiver<Reply>), AcquireError> {
        if self.closed {
            return Err(AcquireError::Closed);
        }
        if let Some(error) = &self.failed {
            return Err(AcquireError::ConfigInvalid(error.clone()));
        }
        let cfgs = self
            .tree
            .configs_on_path(&req.node)
            .ok_or_else(|| AcquireError::UnknownNode(req.node.clone()))?;
        if !is_leaf(cfgs.last().expect("the root is on each path")) {
            return Err(AcquireError::NotALeaf(req.node.clone()));
        }
        let mut keys = Vec::new();
        for cfg in &cfgs {
            for k in &cfg.limits {
                push_unique(&mut keys, k);
            }
        }
        let mut own = Vec::new();
        for k in &req.limits {
            push_unique(&mut own, k.as_str());
        }
        for k in &own {
            push_unique(&mut keys, k);
        }
        for key in &keys {
            let burst = match self.limits.get(key) {
                Some(l) => l.burst(),
                None => {
                    let cfg = self
                        .config
                        .limits
                        .get(key)
                        .or_else(|| self.template_for(key).map(|(_, c)| c))
                        .ok_or_else(|| AcquireError::UnknownLimit(LimitKey::new(key.clone())))?;
                    cfg.rate.as_ref().map(|r| r.burst)
                }
            };
            if let Some(burst) = burst
                && f64::from(req.cost) > burst
            {
                return Err(AcquireError::CostTooHigh {
                    limit: LimitKey::new(key.clone()),
                    cost: req.cost,
                    burst,
                });
            }
        }

        if req.attempt > 0 {
            for id in self.tree.existing_on_path(&req.node) {
                let n = self.tree.node_mut(id);
                if let (Some(b), Some(cfg)) = (&mut n.budget, &n.cfg.retry_budget) {
                    b.refill(cfg, now);
                    if b.tokens < 1.0 {
                        return Err(AcquireError::RetryBudgetExhausted(n.path.clone()));
                    }
                }
            }
        }

        let node = self.tree.make(&req.node, now);
        let mut budgets = Vec::new();
        if req.attempt > 0 {
            for id in self.tree.path_to(node) {
                let n = self.tree.node_mut(id);
                if let (Some(b), Some(cfg)) = (&mut n.budget, &n.cfg.retry_budget) {
                    b.refill(cfg, now);
                    b.tokens -= 1.0;
                    budgets.push(id);
                }
            }
        }
        for key in &keys {
            self.ensure_limit(key, now);
            if let Some(l) = self.limits.get_mut(key) {
                l.last_used = now;
            }
        }
        let id = self.next_waiter;
        self.next_waiter += 1;
        let (tx, rx) = oneshot::channel();
        self.tree.node_mut(node).queue.push_back(id);
        for n in self.tree.path_to(node) {
            let n = self.tree.node_mut(n);
            n.waiting += 1;
            n.last_used = now;
        }
        self.waiters.insert(
            id,
            Waiter {
                node,
                limits: own,
                cost: req.cost,
                attempt: req.attempt,
                not_before: req.not_before,
                since: now,
                budgets,
                tx,
            },
        );
        Ok((id, rx))
    }

    /// Removes a waiter from the queue of its leaf and from the counts of its path.
    fn unqueue(&mut self, id: WaiterId, node: NodeId, now: Instant) {
        if let Some(n) = self.tree.get_mut(node) {
            n.queue.retain(|w| *w != id);
        }
        for n in self.tree.path_to(node) {
            let n = self.tree.node_mut(n);
            n.waiting = n.waiting.saturating_sub(1);
            n.last_used = now;
        }
    }

    /// The caller dropped the `acquire` future before the grant.
    pub fn cancel(&mut self, id: WaiterId, now: Instant) {
        if let Some(w) = self.waiters.remove(&id) {
            self.unqueue(id, w.node, now);
            self.return_budgets(&w.budgets);
        }
    }

    /// Gives back the reservations of a retry that was not sent.
    fn return_budgets(&mut self, budgets: &[NodeId]) {
        for &id in budgets {
            if let Some(n) = self.tree.get_mut(id)
                && let (Some(b), Some(cfg)) = (&mut n.budget, &n.cfg.retry_budget)
            {
                b.add(cfg, 1.0);
            }
        }
    }

    /// Grants each ready request, removes the idle dynamic nodes and limits, and returns the
    /// next time when something can change.
    pub fn run(&mut self, now: Instant) -> Option<Instant> {
        self.advance_limits(now);
        self.tick_breakers(now);
        loop {
            self.update_backlog(self.tree.root, now);
            let mut ready = HashSet::new();
            let mut path_limits = Vec::new();
            let Some(w) = self.choose(self.tree.root, now, &mut path_limits, &mut ready) else {
                break;
            };
            self.grant(w, &ready, now);
        }
        self.collect(now);
        self.next_wake(now)
    }

    /// Moves each open breaker whose time has passed to half-open.
    fn tick_breakers(&mut self, now: Instant) {
        let ids: Vec<NodeId> = self
            .tree
            .nodes()
            .filter(|n| n.breaker.is_some())
            .map(|n| n.id)
            .collect();
        for id in ids {
            let n = self.tree.node_mut(id);
            if n.breaker.as_mut().is_some_and(|b| b.tick(now)) {
                let node = n.path.clone();
                self.events.push(LimiterEvent::BreakerHalfOpen { node });
            }
        }
    }

    fn advance_limits(&mut self, now: Instant) {
        for (k, l) in self.limits.iter_mut() {
            l.advance(now, k, &mut self.events);
        }
    }

    /// True if the node is eligible: its backoff has passed, and its breaker is closed, or
    /// half-open with no probe in flight.
    fn eligible(&self, node: &Node, now: Instant) -> bool {
        node.backoff.eligible(now) && node.breaker.as_ref().is_none_or(|b| b.eligible())
    }

    /// Updates the backlog state of the subtree (design section 4.3, rule 4), and the time when
    /// the oldest waiting request of each node started to wait. Returns true if the subtree has
    /// a waiting request whose `not_before` has passed.
    fn update_backlog(&mut self, id: NodeId, now: Instant) -> bool {
        let node = self.tree.node(id);
        let (pending, oldest) = if node.children.is_empty() {
            let waiters = node.queue.iter().map(|w| &self.waiters[w]);
            let pending = waiters
                .clone()
                .any(|w| w.not_before.is_none_or(|t| t <= now));
            (pending, waiters.map(|w| w.since).min())
        } else {
            let children = node.children.clone();
            let mut pending = false;
            for &c in &children {
                pending |= self.update_backlog(c, now);
            }
            let oldest = children
                .iter()
                .filter_map(|c| self.tree.node(*c).wait_since)
                .min();
            (pending, oldest)
        };
        let node = self.tree.node(id);
        let backlogged = pending && self.eligible(node, now);
        let parent_vtime = node
            .parent
            .map(|p| self.tree.node(p))
            .filter(|p| p.cfg.policy == Policy::Weighted)
            .map(|p| p.vtime);
        let node = self.tree.node_mut(id);
        node.wait_since = oldest;
        if backlogged
            && !node.backlogged
            && let Some(vtime) = parent_vtime
        {
            node.pass = node.pass.max(vtime);
        }
        node.backlogged = backlogged;
        pending
    }

    /// True if the request is ready: its `not_before` has passed, and each limit has capacity.
    fn waiter_ready(&self, id: WaiterId, path_limits: &[&str], now: Instant) -> bool {
        let w = &self.waiters[&id];
        if w.not_before.is_some_and(|t| t > now) {
            return false;
        }
        path_limits
            .iter()
            .copied()
            .chain(w.limits.iter().map(String::as_str))
            .all(|k| self.limits.get(k).is_none_or(|l| l.has(w.cost)))
    }

    /// The request that the subtree grants next, if the node is ready. Adds each ready node
    /// to `ready`.
    fn choose<'a>(
        &'a self,
        id: NodeId,
        now: Instant,
        path_limits: &mut Vec<&'a str>,
        ready: &mut HashSet<NodeId>,
    ) -> Option<WaiterId> {
        let node = self.tree.node(id);
        if !self.eligible(node, now) {
            return None;
        }
        let base = path_limits.len();
        path_limits.extend(node.cfg.limits.iter().map(String::as_str));
        let found = if node.children.is_empty() {
            node.queue
                .iter()
                .copied()
                .find(|w| self.waiter_ready(*w, path_limits, now))
        } else {
            let mut candidates = Vec::new();
            for &c in &node.children {
                if let Some(w) = self.choose(c, now, path_limits, ready) {
                    candidates.push((c, w));
                }
            }
            policy::choose(&self.tree, node, &candidates).map(|(_, w)| w)
        };
        path_limits.truncate(base);
        if found.is_some() {
            ready.insert(id);
        }
        found
    }

    fn grant(&mut self, id: WaiterId, ready: &HashSet<NodeId>, now: Instant) {
        let w = self.waiters.remove(&id).expect("a waiting request");
        let keys = self.limits_of(w.node, &w.limits);
        self.unqueue(id, w.node, now);
        for k in &keys {
            if let Some(l) = self.limits.get_mut(k) {
                l.take(w.cost, now);
            }
        }
        let seq = self.tree.next_seq;
        self.tree.next_seq += 1;
        let nodes = self.tree.path_to(w.node);
        let mut ratio_added = Vec::new();
        for &id in &nodes {
            let n = self.tree.node_mut(id);
            n.in_flight += 1;
            n.grants += 1;
            n.last_used = now;
            if let Some(b) = &mut n.breaker {
                b.on_grant(seq);
            }
            if w.attempt == 0
                && let (Some(b), Some(cfg)) = (&mut n.budget, &n.cfg.retry_budget)
            {
                b.refill(cfg, now);
                ratio_added.push((id, b.add(cfg, cfg.ratio)));
            }
        }
        // Stride scheduling (design section 4.3, rules 1, 3 and 5).
        for pair in nodes.windows(2) {
            let (parent, child) = (pair[0], pair[1]);
            if self.tree.node(parent).cfg.policy != Policy::Weighted {
                continue;
            }
            // Rule 3: the virtual time is the pass of the child before the increase.
            let vtime = self.tree.node(child).pass;
            self.tree.node_mut(parent).vtime = vtime;
            let c = self.tree.node_mut(child);
            c.pass += stride(w.cost, c.cfg.weight);
            for s in self.tree.node(parent).children.clone() {
                if s == child || ready.contains(&s) {
                    continue;
                }
                let s = self.tree.node_mut(s);
                if s.backlogged {
                    s.pass = s
                        .pass
                        .max(vtime.saturating_sub(stride(w.cost, s.cfg.weight)));
                }
            }
        }
        let grant = Grant {
            seq,
            granted_at: now,
            nodes,
            limits: keys,
            cost: w.cost,
            budgets: w.budgets,
            ratio_added,
        };
        if let Err(Ok(grant)) = w.tx.send(Ok(grant)) {
            self.rollback(grant, now);
        }
    }

    /// Gives back what a grant took. The caller did not receive the grant, so the request was
    /// certainly not sent.
    pub fn rollback(&mut self, grant: Grant, now: Instant) {
        for k in &grant.limits {
            self.release_limit(k, Some(grant.cost), now);
        }
        self.release_nodes(&grant, now);
        for &id in &grant.nodes {
            if let Some(n) = self.tree.get_mut(id) {
                n.grants = n.grants.saturating_sub(1);
            }
        }
        self.lose_probe(&grant);
        self.return_budgets(&grant.budgets);
        // The ratio that the grant of a first attempt added to the retry budgets.
        for &(id, added) in &grant.ratio_added {
            if let Some(b) = self.tree.get_mut(id).and_then(|n| n.budget.as_mut()) {
                b.tokens = (b.tokens - added).max(0.0);
            }
        }
    }

    /// Gives back the slot of a permit, and the tokens if `tokens` is set. A limit that a
    /// reconfiguration removed stays as a draining limit until its last permit finishes.
    fn release_limit(&mut self, key: &str, tokens: Option<u32>, now: Instant) {
        if let Some(l) = self.limits.get_mut(key) {
            if let Some(cost) = tokens {
                l.return_tokens(cost);
            }
            l.release(now);
        } else if let Some(l) = self.draining.get_mut(key) {
            l.release(now);
            if l.in_flight == 0 {
                self.draining.remove(key);
            }
        }
    }

    /// The grant has no outcome. If it was a probe, the next grant is a new probe.
    fn lose_probe(&mut self, grant: &Grant) {
        for &id in &grant.nodes {
            if let Some(b) = self.tree.get_mut(id).and_then(|n| n.breaker.as_mut()) {
                b.on_lost(grant.seq);
            }
        }
    }

    fn release_nodes(&mut self, grant: &Grant, now: Instant) {
        for &n in &grant.nodes {
            if let Some(n) = self.tree.get_mut(n) {
                n.in_flight = n.in_flight.saturating_sub(1);
                n.last_used = now;
            }
        }
    }

    /// The caller finished the permit, or dropped it (`outcome` is `None`, a neutral outcome).
    pub fn finish(&mut self, grant: Grant, outcome: Option<Outcome>, now: Instant) {
        for k in &grant.limits {
            self.release_limit(k, None, now);
        }
        self.release_nodes(&grant, now);
        let Some(outcome) = outcome else {
            self.lose_probe(&grant);
            return;
        };
        let seq = grant.seq;
        let next_seq = self.tree.next_seq;

        // The breakers on the path.
        let mut restarts = Vec::new();
        for &id in &grant.nodes {
            let Some(n) = self.tree.get_mut(id) else {
                continue;
            };
            let (Some(b), Some(cfg)) = (&mut n.breaker, &n.cfg.breaker) else {
                continue;
            };
            match b.on_outcome(cfg, seq, outcome.health, now, next_seq, &mut self.rng) {
                Some(Transition::Opened(until)) => self.events.push(LimiterEvent::BreakerOpened {
                    node: n.path.clone(),
                    until,
                }),
                Some(Transition::Closed) => {
                    self.events.push(LimiterEvent::BreakerClosed {
                        node: n.path.clone(),
                    });
                    restarts.push((cfg.restart_limits.clone(), cfg.restart_fraction));
                }
                None => {}
            }
        }
        for (keys, fraction) in restarts {
            for k in keys {
                self.ensure_limit(&k, now);
                if let Some(l) = self.limits.get_mut(&k) {
                    l.advance(now, &k, &mut self.events);
                    if let Some(rate) = l.slow_start(fraction, now) {
                        self.events.push(LimiterEvent::RateChanged {
                            limit: LimitKey::new(k.clone()),
                            rate,
                        });
                    }
                }
            }
        }

        if outcome.health == Health::Success {
            for &id in &grant.nodes {
                if let Some(n) = self.tree.get_mut(id) {
                    n.backoff.on_success(seq);
                }
            }
            for k in &grant.limits {
                if let Some(l) = self.limits.get_mut(k) {
                    l.advance(now, k, &mut self.events);
                    l.success();
                }
            }
        }

        for effect in outcome.effects {
            match effect {
                Effect::RateExceeded(key) => {
                    if let Some(l) = self.limits.get_mut(key.as_str()) {
                        l.advance(now, key.as_str(), &mut self.events);
                        if let Some(rate) = l.rate_exceeded(seq, now, next_seq) {
                            self.events
                                .push(LimiterEvent::RateChanged { limit: key, rate });
                        }
                    }
                }
                Effect::ConcurrencyExceeded(key) => {
                    if let Some(l) = self.limits.get_mut(key.as_str()) {
                        l.advance(now, key.as_str(), &mut self.events);
                        if let Some(max) = l.concurrency_exceeded(seq, now, next_seq) {
                            self.events
                                .push(LimiterEvent::ConcurrencyChanged { limit: key, max });
                        }
                    }
                }
                Effect::Backoff(path) => {
                    let Some(id) = self.tree.find(&path) else {
                        self.events.push(LimiterEvent::BackoffIgnored {
                            node: path,
                            reason: BackoffIgnoredReason::NoSuchNode,
                        });
                        continue;
                    };
                    let n = self.tree.node_mut(id);
                    match &n.cfg.backoff {
                        None => self.events.push(LimiterEvent::BackoffIgnored {
                            node: path,
                            reason: BackoffIgnoredReason::NotConfigured,
                        }),
                        Some(cfg) => {
                            if let Some(until) =
                                n.backoff.start(cfg, seq, now, next_seq, &mut self.rng)
                            {
                                self.events
                                    .push(LimiterEvent::NodeBackedOff { node: path, until });
                            }
                        }
                    }
                }
            }
        }
    }

    /// True if an idle dynamic node can be removed now. The removal takes its subtree, so no
    /// node of the subtree can have an active backoff or a breaker that is not done.
    fn node_expired(&self, n: &Node, now: Instant) -> bool {
        n.dynamic
            && n.waiting == 0
            && n.in_flight == 0
            && n.last_used + ms(n.cfg.idle_ttl_ms) <= now
            && !self.subtree_held(n, now)
    }

    /// True if a node of the subtree has an active backoff, or a breaker that is open, or
    /// half-open with a probe in flight, or if a dynamic node below has not been idle for its
    /// own idle time.
    fn subtree_held(&self, n: &Node, now: Instant) -> bool {
        let breaker_held = n.breaker.as_ref().is_some_and(|b| match b.state {
            BreakerState::Closed => false,
            BreakerState::Open { until } => until > now,
            BreakerState::HalfOpen { probe } => probe.is_some(),
        });
        // A dynamic node below waits for its own idle time too.
        !n.backoff.eligible(now)
            || breaker_held
            || n.children.iter().any(|c| {
                let c = self.tree.node(*c);
                (c.dynamic && c.last_used + ms(c.cfg.idle_ttl_ms) > now)
                    || self.subtree_held(c, now)
            })
    }

    /// Removes the idle dynamic nodes and the idle limits made from templates.
    fn collect(&mut self, now: Instant) {
        let mut expired: Vec<(usize, NodeId)> = self
            .tree
            .nodes()
            .filter(|n| self.node_expired(n, now))
            .map(|n| (n.path.as_str().len(), n.id))
            .collect();
        expired.sort();
        for (_, id) in expired {
            if self.tree.get(id).is_some() {
                self.tree.remove(id);
            }
        }

        let idle: Vec<String> = self
            .limits
            .iter()
            .filter(|(_, l)| {
                l.template.is_some()
                    && l.in_flight == 0
                    && l.last_used + ms(l.cfg.idle_ttl_ms) <= now
            })
            .map(|(k, _)| k.clone())
            .collect();
        if idle.is_empty() {
            return;
        }
        let mut used = HashSet::new();
        for w in self.waiters.values() {
            used.extend(self.limits_of(w.node, &w.limits));
        }
        for k in idle {
            if !used.contains(&k) {
                self.limits.remove(&k);
            }
        }
    }

    /// The earliest time after `now` when a request can become ready, or when an idle node or
    /// limit can be removed.
    fn next_wake(&self, now: Instant) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut at = |t: Instant| {
            if t > now {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
        };
        for w in self.waiters.values() {
            match w.not_before {
                Some(t) if t > now => at(t),
                _ => {
                    for k in self.limits_of(w.node, &w.limits) {
                        if let Some(t) = self.limits.get(&k).and_then(|l| l.tokens_at(w.cost)) {
                            at(t);
                        }
                    }
                }
            }
        }
        for n in self.tree.nodes() {
            if n.dynamic && n.waiting == 0 && n.in_flight == 0 {
                at(n.last_used + ms(n.cfg.idle_ttl_ms));
            }
            if let Some(t) = n.backoff.active(now) {
                at(t);
            }
            if let Some(t) = n.breaker.as_ref().and_then(|b| b.open_until()) {
                at(t);
            }
        }
        for l in self.limits.values() {
            if l.template.is_some() && l.in_flight == 0 {
                at(l.last_used + ms(l.cfg.idle_ttl_ms));
            }
            if let Some(t) = l.next_increase() {
                at(t);
            }
        }
        next
    }

    pub fn set_deadline(
        &mut self,
        path: &NodePath,
        deadline: Option<Instant>,
        now: Instant,
    ) -> Result<(), AcquireError> {
        if self.tree.configs_on_path(path).is_none() {
            return Err(AcquireError::UnknownNode(path.clone()));
        }
        let id = self.tree.make(path, now);
        self.tree.node_mut(id).deadline = deadline;
        for n in self.tree.path_to(id) {
            self.tree.node_mut(n).last_used = now;
        }
        Ok(())
    }

    pub fn remove(&mut self, path: &NodePath) -> Result<(), AcquireError> {
        let id = self
            .tree
            .find(path)
            .ok_or_else(|| AcquireError::UnknownNode(path.clone()))?;
        if !self.tree.node(id).dynamic {
            return Err(AcquireError::NotDynamic(path.clone()));
        }
        self.remove_node(id);
        Ok(())
    }

    /// Removes a node and its subtree. Its waiting requests get `AcquireError::NodeRemoved`.
    /// Permits in flight stay valid.
    pub fn remove_node(&mut self, id: NodeId) {
        let waiting = self.tree.node(id).waiting;
        if let Some(parent) = self.tree.node(id).parent {
            for n in self.tree.path_to(parent) {
                let n = self.tree.node_mut(n);
                n.waiting = n.waiting.saturating_sub(waiting);
            }
        }
        for node in self.tree.remove(id) {
            for w in node.queue {
                if let Some(w) = self.waiters.remove(&w) {
                    self.return_budgets(&w.budgets);
                    let _ = w.tx.send(Err(AcquireError::NodeRemoved(node.path.clone())));
                }
            }
        }
    }

    /// Closes the limiter. Each waiting request gets `AcquireError::Closed`, and each later
    /// request too.
    pub fn close(&mut self, now: Instant) {
        self.closed = true;
        let ids: Vec<WaiterId> = self.waiters.keys().copied().collect();
        for id in ids {
            self.fail(id, AcquireError::Closed, now);
        }
    }

    /// Fails the limiter, because `Limiter::follow` got a configuration that is not valid.
    /// Each waiting request gets `AcquireError::ConfigInvalid`, and each later request too.
    pub fn fail_config(&mut self, error: ConfigError, now: Instant) {
        let ids: Vec<WaiterId> = self.waiters.keys().copied().collect();
        for id in ids {
            self.fail(id, AcquireError::ConfigInvalid(error.clone()), now);
        }
        self.events.push(LimiterEvent::ConfigInvalid {
            error: error.clone(),
        });
        self.failed = Some(error);
    }

    /// Fails a waiting request with an error.
    fn fail(&mut self, id: WaiterId, error: AcquireError, now: Instant) {
        if let Some(w) = self.waiters.remove(&id) {
            self.unqueue(id, w.node, now);
            self.return_budgets(&w.budgets);
            let _ = w.tx.send(Err(error));
        }
    }

    /// Applies a new configuration that is valid (design section 10.2). It keeps the state of
    /// each node and each limit that is in both configurations.
    pub fn reconfigure(&mut self, config: LimiterConfig, now: Instant) {
        self.advance_limits(now);
        self.config = config;

        // The limits, by key. A limit made from a template takes the template that matches now.
        let keys: Vec<String> = self.limits.keys().cloned().collect();
        for key in keys {
            let resolved = match self.config.limits.get(&key) {
                Some(c) => Some((c.clone(), None)),
                None => self
                    .template_for(&key)
                    .map(|(p, c)| (c.clone(), Some(p.clone()))),
            };
            match resolved {
                Some((cfg, template)) => {
                    if let Some(l) = self.limits.get_mut(&key) {
                        l.reconfigure(cfg, template, now);
                    }
                }
                None => {
                    if let Some(l) = self.limits.remove(&key)
                        && l.in_flight > 0
                    {
                        self.draining.insert(key, l);
                    }
                }
            }
        }
        let fixed: Vec<String> = self.config.limits.keys().cloned().collect();
        for key in fixed {
            self.ensure_limit(&key, now);
        }

        // The nodes, by path.
        let root = self.config.root.clone();
        self.sync_node(self.tree.root, &root, now);

        // A waiting request whose limit is gone, or whose cost is now above a burst, fails.
        let ids: Vec<WaiterId> = self.waiters.keys().copied().collect();
        for id in ids {
            let w = &self.waiters[&id];
            let (cost, keys) = (w.cost, self.limits_of(w.node, &w.limits));
            let mut error = None;
            for key in keys {
                if !self.ensure_limit(&key, now) {
                    error = Some(AcquireError::UnknownLimit(LimitKey::new(key)));
                    break;
                }
                if let Some(burst) = self.limits[&key].burst()
                    && f64::from(cost) > burst
                {
                    error = Some(AcquireError::CostTooHigh {
                        limit: LimitKey::new(key),
                        cost,
                        burst,
                    });
                    break;
                }
            }
            if let Some(e) = error {
                self.fail(id, e, now);
            }
        }
        self.events.push(LimiterEvent::ConfigApplied);
    }

    /// Applies the configuration of one node, then of its children.
    fn sync_node(&mut self, id: NodeId, cfg: &NodeConfig, now: Instant) {
        let next_seq = self.tree.next_seq;
        let n = self.tree.node_mut(id);
        let policy_changed = n.cfg.policy != cfg.policy;
        n.breaker = match (n.breaker.take(), &cfg.breaker) {
            (_, None) => None,
            (Some(b), Some(_)) => Some(b),
            (None, Some(_)) => Some(Breaker::new(next_seq)),
        };
        // Fill the time before the change at the old rate.
        if let (Some(b), Some(old)) = (&mut n.budget, &n.cfg.retry_budget) {
            b.refill(old, now);
        }
        n.budget = match (n.budget.take(), &cfg.retry_budget) {
            (_, None) => None,
            (Some(mut b), Some(c)) => {
                b.tokens = b.tokens.min(c.max);
                Some(b)
            }
            (None, Some(c)) => Some(RetryBudget::new(c, now)),
        };
        n.cfg = cfg.clone();
        if policy_changed {
            n.vtime = 0;
        }
        // A leaf that is no longer a leaf fails its waiting requests.
        let stale: Vec<WaiterId> = if is_leaf(cfg) {
            Vec::new()
        } else {
            n.queue.iter().copied().collect()
        };
        let path = n.path.clone();
        let children = n.children.clone();
        for w in stale {
            self.fail(w, AcquireError::NotALeaf(path.clone()), now);
        }

        let mut kept = Vec::new();
        for child_cfg in &cfg.children {
            let existing = children
                .iter()
                .copied()
                .find(|c| self.tree.node(*c).name == child_cfg.name);
            let c = match existing {
                Some(c) => {
                    self.tree.node_mut(c).dynamic = false;
                    self.sync_node(c, child_cfg, now);
                    c
                }
                None => self
                    .tree
                    .add(Some(id), child_cfg.name.clone(), child_cfg, false, now),
            };
            kept.push(c);
        }
        for c in children {
            if kept.contains(&c) {
                continue;
            }
            match (&cfg.dynamic, self.tree.node(c).dynamic) {
                (Some(template), true) => {
                    let template = (**template).clone();
                    self.sync_node(c, &template, now);
                    kept.push(c);
                }
                _ => self.remove_node(c),
            }
        }
        if policy_changed {
            for &c in &kept {
                self.tree.node_mut(c).pass = 0;
            }
        }
        self.tree.node_mut(id).children = kept;
    }

    pub fn snapshot(&mut self, now: Instant) -> Snapshot {
        self.advance_limits(now);
        self.tick_breakers(now);
        let ids: Vec<NodeId> = self.tree.nodes().map(|n| n.id).collect();
        for id in ids {
            let n = self.tree.node_mut(id);
            if let (Some(b), Some(cfg)) = (&mut n.budget, &n.cfg.retry_budget) {
                b.refill(cfg, now);
            }
        }
        let mut nodes: Vec<NodeSnapshot> = self
            .tree
            .nodes()
            .map(|n| NodeSnapshot {
                path: n.path.clone(),
                waiting: n.waiting,
                in_flight: n.in_flight,
                grants: n.grants,
                deadline: n.deadline,
                breaker: n.breaker.as_ref().map(|b| match b.state {
                    BreakerState::Closed => BreakerSnapshot::Closed,
                    BreakerState::Open { until } => BreakerSnapshot::Open { until },
                    BreakerState::HalfOpen { probe } => BreakerSnapshot::HalfOpen {
                        probe_in_flight: probe.is_some(),
                    },
                }),
                backoff_until: n.backoff.active(now),
                retry_budget: n.budget.as_ref().map(|b| b.tokens),
            })
            .collect();
        nodes.sort_by(|a, b| a.path.cmp(&b.path));
        let limits = self
            .limits
            .iter()
            .map(|(k, l)| LimitSnapshot {
                key: LimitKey::new(k.clone()),
                rate: l.bucket.as_ref().map(|b| b.rate),
                tokens: l.bucket.as_ref().map(|b| b.tokens),
                concurrency: l.concurrency.as_ref().map(|c| c.limit()),
                in_flight: l.in_flight,
            })
            .collect();
        Snapshot { nodes, limits }
    }
}
