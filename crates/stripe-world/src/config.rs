//! The world's configuration.

use crate::id::AccountId;
use crate::time::SimTime;

#[derive(Clone, Debug)]
pub struct WorldConfig {
    pub seed: u64,
    /// The simulated clock's start.
    pub start: SimTime,
    /// Whether silent writes stay silent (spec 8.2); off, each does what its `when_off` says.
    pub silent_changes: bool,
    pub platform_account: AccountId,
    pub nested_list_page_size: usize,
}
