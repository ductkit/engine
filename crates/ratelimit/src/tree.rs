//! The nodes, the paths and the dynamic nodes (design sections 3 and 4).

use std::collections::{HashMap, VecDeque};

use tokio::time::Instant;

use crate::config::NodeConfig;
use crate::recovery::{Backoff, Breaker, RetryBudget};

/// The path of a node: names from the root, joined with `/`. The root has the empty path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodePath(String);

impl NodePath {
    pub fn new(s: impl Into<String>) -> Self {
        NodePath(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for NodePath {
    fn from(s: &str) -> Self {
        NodePath(s.to_owned())
    }
}

impl From<String> for NodePath {
    fn from(s: String) -> Self {
        NodePath(s)
    }
}

impl From<&NodePath> for NodePath {
    fn from(s: &NodePath) -> Self {
        s.clone()
    }
}

impl std::fmt::Display for NodePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl NodePath {
    /// The names of the path, or `None` if a name is empty. The root has no names.
    pub(crate) fn names(&self) -> Option<Vec<&str>> {
        if self.0.is_empty() {
            return Some(Vec::new());
        }
        let names: Vec<&str> = self.0.split('/').collect();
        if names.iter().any(|n| n.is_empty()) {
            None
        } else {
            Some(names)
        }
    }
}

pub(crate) type NodeId = u64;
pub(crate) type WaiterId = u64;

/// One node of the scheduling tree.
#[derive(Debug)]
pub(crate) struct Node {
    pub id: NodeId,
    pub path: NodePath,
    pub name: String,
    pub parent: Option<NodeId>,
    pub cfg: NodeConfig,
    /// The caller made this node from a template. Only such a node is removed when idle.
    pub dynamic: bool,
    /// The static children in the order of the configuration, then the dynamic children in the
    /// order in which they were made.
    pub children: Vec<NodeId>,

    // The scheduling state of this node as a child of its parent.
    /// The `pass` of stride scheduling.
    pub pass: u128,
    /// The node is eligible and has, in its subtree, a waiting request whose `not_before` has
    /// passed.
    pub backlogged: bool,
    /// When the oldest waiting request of the subtree started to wait. For the default deadline.
    /// The driver calculates it again before each choice.
    pub wait_since: Option<Instant>,
    pub deadline: Option<Instant>,

    // The scheduling state of this node as a parent.
    /// The virtual time of stride scheduling.
    pub vtime: u128,

    /// The waiting requests of a leaf, in the order in which they arrived.
    pub queue: VecDeque<WaiterId>,
    /// The waiting requests in the subtree.
    pub waiting: usize,
    /// The permits in flight in the subtree.
    pub in_flight: usize,
    /// The grants through this node.
    pub grants: u64,
    pub last_used: Instant,

    pub breaker: Option<Breaker>,
    pub backoff: Backoff,
    pub budget: Option<RetryBudget>,
}

/// A node with no children and no template. Only a leaf has waiting requests.
pub(crate) fn is_leaf(cfg: &NodeConfig) -> bool {
    cfg.children.is_empty() && cfg.dynamic.is_none()
}

/// The nodes. A node id is never used again after its node is removed.
#[derive(Debug)]
pub(crate) struct Tree {
    nodes: HashMap<NodeId, Node>,
    by_path: HashMap<NodePath, NodeId>,
    pub root: NodeId,
    next_id: NodeId,
    /// The number of the next grant. A new breaker ignores the outcomes of older grants.
    pub next_seq: u64,
}

impl Tree {
    pub fn new(root: &NodeConfig, now: Instant) -> Tree {
        let mut tree = Tree {
            nodes: HashMap::new(),
            by_path: HashMap::new(),
            root: 0,
            next_id: 0,
            next_seq: 0,
        };
        tree.root = tree.add(None, String::new(), root, false, now);
        tree
    }

    /// Adds a node and its static children.
    pub fn add(
        &mut self,
        parent: Option<NodeId>,
        name: String,
        cfg: &NodeConfig,
        dynamic: bool,
        now: Instant,
    ) -> NodeId {
        let id = self.next_id;
        self.next_id += 1;
        let (path, pass) = match parent {
            None => (NodePath::new(""), 0),
            Some(p) => {
                let parent = self.node(p);
                let path = if parent.path.as_str().is_empty() {
                    name.clone()
                } else {
                    format!("{}/{}", parent.path, name)
                };
                (NodePath::new(path), parent.vtime)
            }
        };
        self.nodes.insert(
            id,
            Node {
                id,
                path: path.clone(),
                name,
                parent,
                cfg: cfg.clone(),
                dynamic,
                children: Vec::new(),
                pass,
                backlogged: false,
                wait_since: None,
                deadline: None,
                vtime: 0,
                queue: VecDeque::new(),
                waiting: 0,
                in_flight: 0,
                grants: 0,
                last_used: now,
                breaker: cfg.breaker.as_ref().map(|_| Breaker::new(self.next_seq)),
                backoff: Backoff::default(),
                budget: cfg.retry_budget.as_ref().map(|b| RetryBudget::new(b, now)),
            },
        );
        self.by_path.insert(path, id);
        if let Some(p) = parent {
            self.node_mut(p).children.push(id);
        }
        for child in &cfg.children {
            self.add(Some(id), child.name.clone(), child, false, now);
        }
        id
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[&id]
    }

    pub fn node_mut(&mut self, id: NodeId) -> &mut Node {
        self.nodes.get_mut(&id).expect("the node exists")
    }

    pub fn get(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(&id)
    }

    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.nodes.get_mut(&id)
    }

    pub fn find(&self, path: &NodePath) -> Option<NodeId> {
        self.by_path.get(path).copied()
    }

    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// The ids from the root to this node.
    pub fn path_to(&self, id: NodeId) -> Vec<NodeId> {
        let mut ids = vec![id];
        let mut cur = id;
        while let Some(p) = self.node(cur).parent {
            ids.push(p);
            cur = p;
        }
        ids.reverse();
        ids
    }

    fn child_named(&self, parent: NodeId, name: &str) -> Option<NodeId> {
        self.node(parent)
            .children
            .iter()
            .copied()
            .find(|c| self.node(*c).name == name)
    }

    /// The configurations of the nodes from the root to the node at `path`, also for the nodes
    /// that do not exist yet but that a template can make. `None` if no template can make it.
    pub fn configs_on_path(&self, path: &NodePath) -> Option<Vec<&NodeConfig>> {
        let names = path.names()?;
        let mut cur = Some(self.root);
        let mut cfg = &self.node(self.root).cfg;
        let mut cfgs = vec![cfg];
        for name in names {
            match cur.and_then(|c| self.child_named(c, name)) {
                Some(child) => {
                    cur = Some(child);
                    cfg = &self.node(child).cfg;
                }
                None => {
                    cur = None;
                    cfg = match cfg.children.iter().find(|c| c.name == name) {
                        Some(c) => c,
                        None => cfg.dynamic.as_deref()?,
                    };
                }
            }
            cfgs.push(cfg);
        }
        Some(cfgs)
    }

    /// The ids of the nodes on `path` that exist, from the root.
    pub fn existing_on_path(&self, path: &NodePath) -> Vec<NodeId> {
        let mut ids = vec![self.root];
        let mut cur = self.root;
        for name in path.names().unwrap_or_default() {
            match self.child_named(cur, name) {
                Some(c) => {
                    ids.push(c);
                    cur = c;
                }
                None => break,
            }
        }
        ids
    }

    /// The node at `path`. Makes it, and the nodes above it, from the templates if they do not
    /// exist. Call `configs_on_path` first: this function expects a path that it can make.
    pub fn make(&mut self, path: &NodePath, now: Instant) -> NodeId {
        let names = path.names().expect("a valid path");
        let mut cur = self.root;
        for name in names {
            cur = match self.child_named(cur, name) {
                Some(c) => c,
                None => {
                    let template = self.node(cur).cfg.dynamic.clone().expect("a template");
                    self.add(Some(cur), name.to_owned(), &template, true, now)
                }
            };
        }
        cur
    }

    /// Removes a node and its subtree. Returns the removed nodes.
    pub fn remove(&mut self, id: NodeId) -> Vec<Node> {
        if let Some(p) = self.node(id).parent {
            self.node_mut(p).children.retain(|c| *c != id);
        }
        let mut removed = Vec::new();
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if let Some(node) = self.nodes.remove(&cur) {
                self.by_path.remove(&node.path);
                stack.extend(node.children.iter().copied());
                removed.push(node);
            }
        }
        removed
    }
}
