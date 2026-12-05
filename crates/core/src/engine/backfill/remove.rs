//! Removing deleted rows (`schedule.remove_deleted_rows_after`): the one way a row
//! leaves the target. A delete only marks its row; when the setting is on, a step of
//! the backfiller removes the rows that have been deleted for longer than the setting,
//! before it chooses a pass, at most once per `REMOVE_DELETED_EVERY` per session.

use std::time::Duration;

use chrono::TimeDelta;

use super::{Backfiller, Did, PassContext, PassReport, fails_the_step, later};
use crate::engine::lease_keeper::Permit;
use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::PortError;
use crate::ids::EntityType;
use crate::ports::target::{RemoveDeleted, TableRef};
use crate::time::Timestamp;

/// How often the removal runs, unless a table gave a full batch.
pub const REMOVE_DELETED_EVERY: Duration = Duration::from_secs(3600);
/// Rows removed per table per removal.
pub const REMOVE_DELETED_LIMIT: u32 = 1000;

impl Backfiller {
    /// When the setting is on and the removal is due: one `Target::remove_deleted` call
    /// of at most `REMOVE_DELETED_LIMIT` rows for each mapped type that is not halted, in
    /// `EntityType` order, each under a fresh permit and bounded by `CALL_TIMEOUT`. The
    /// next removal is due an hour on, or at once if a table gave a full batch. `None`
    /// when no call was made.
    ///
    /// A permanent error is its type's error and the other types go on; any other error
    /// fails the step, and the removal stays due.
    pub(super) async fn remove_deleted(
        &mut self,
        permit: Permit,
        ctx: &PassContext<'_>,
    ) -> Result<Option<PassReport>, PortError> {
        let Some(after) = ctx.settings.schedule.remove_deleted_rows_after else {
            return Ok(None);
        };
        let now = self.deps.clock.now();
        if self.remove_due.is_some_and(|due| now < due) {
            return Ok(None);
        }
        let kinds: Vec<EntityType> = ctx
            .settings
            .mappings
            .keys()
            .filter(|kind| !ctx.halted.contains(kind))
            .copied()
            .collect();
        if kinds.is_empty() {
            self.remove_due = Some(later(now, REMOVE_DELETED_EVERY));
            return Ok(None);
        }
        let mut report = PassReport::new(Did::Removed, None);
        // Rule 8: no target write while the target's clock is off.
        report.skew = self.writer.check_skew(now, ctx.settings).await?;
        let deleted_before = earlier(now, after);
        let mut full = false;
        for kind in kinds {
            let batch = RemoveDeleted {
                deadline: self.writer.permit(permit)?.deadline,
                table: TableRef::from(&ctx.settings.mappings[&kind]),
                deleted_before,
                limit: REMOVE_DELETED_LIMIT,
            };
            let removed = bounded(
                &*self.deps.clock,
                CALL_TIMEOUT,
                "target removal",
                self.deps.target.remove_deleted(&batch),
            )
            .await;
            match removed {
                Ok(n) => {
                    report.rows_removed += n as usize;
                    full |= n >= REMOVE_DELETED_LIMIT;
                }
                Err(e) if fails_the_step(&e) => return Err(e),
                Err(e) => report.type_error(kind, e),
            }
        }
        self.remove_due = (!full).then(|| later(now, REMOVE_DELETED_EVERY));
        Ok(Some(report))
    }
}

/// `at - d`, saturating at the start of time.
fn earlier(at: Timestamp, d: Duration) -> Timestamp {
    TimeDelta::from_std(d)
        .ok()
        .and_then(|d| at.checked_sub_signed(d))
        .unwrap_or(Timestamp::MIN_UTC)
}
