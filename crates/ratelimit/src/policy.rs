//! The policies: `priority`, `weighted` (stride scheduling) and `deadline` (design section 4).

use std::time::Duration;

use tokio::time::Instant;

use crate::config::Policy;
use crate::tree::{Node, NodeId, Tree};

/// The large constant of stride scheduling, so that the integer division stays exact enough.
pub(crate) const STRIDE: u128 = 1 << 32;

/// The increase of the `pass` of a child for one grant.
pub(crate) fn stride(cost: u32, weight: u32) -> u128 {
    u128::from(cost.max(1)) * STRIDE / u128::from(weight.max(1))
}

/// Chooses one ready child. `ready` holds the ready children, in the order of the children.
pub(crate) fn choose<T: Copy>(
    tree: &Tree,
    parent: &Node,
    ready: &[(NodeId, T)],
) -> Option<(NodeId, T)> {
    match parent.cfg.policy {
        Policy::Priority => ready.first().copied(),
        Policy::Weighted => ready
            .iter()
            .copied()
            .min_by_key(|(c, _)| tree.node(*c).pass),
        Policy::Deadline => {
            let default = Duration::from_millis(parent.cfg.default_deadline_ms);
            ready
                .iter()
                .copied()
                .min_by_key(|(c, _)| deadline(tree.node(*c), default))
        }
    }
}

/// The deadline of a child of a `deadline` node: its own deadline, or else the time when it
/// started to wait plus the default deadline. A ready child always waits, so it has one of them.
fn deadline(child: &Node, default: Duration) -> Option<Instant> {
    child
        .deadline
        .or_else(|| child.wait_since.map(|t| t + default))
}
