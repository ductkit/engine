//! Removing deleted rows (`schedule.remove_deleted_rows_after`): the one way a row
//! leaves the target. A delete only marks its row; when the setting is on, a step of
//! the backfiller removes the rows that have been deleted for longer than the setting,
//! before it chooses a pass: once per `REMOVE_DELETED_EVERY` from each start of the
//! backfill loop, or again at once after a full batch.

use std::time::Duration;

use chrono::TimeDelta;

use super::{Backfiller, Did, PassContext, PassReport, later};
use crate::engine::lease_keeper::Permit;
use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::{PortError, PortErrorKind};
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
    /// next removal is due an hour on, or at once if a table gave a full batch and no
    /// call failed. `None` when no call was made.
    ///
    /// The removal is optional, so a failing call neither fails the step nor is a type
    /// error: it is reported in `removal_errors`, the other types go on, and the removal
    /// is tried again an hour later. A `Fenced` call is not a failure of the removal but
    /// the loss of the lease: it fails the step, as does any fenced write, and the
    /// removal stays due. The clock-skew check and a lapsed permit still fail the step,
    /// as before any target write.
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
                    report.removed_from.push(kind);
                    full |= n >= REMOVE_DELETED_LIMIT;
                }
                // Not an error of the removal: this instance lost its lease.
                Err(e) if e.kind == PortErrorKind::Fenced => return Err(e),
                Err(e) => report.removal_errors.push((kind, e)),
            }
        }
        // A failed call waits the hour, so that pass work goes on meanwhile.
        let again_at_once = full && report.removal_errors.is_empty();
        self.remove_due = (!again_at_once).then(|| later(now, REMOVE_DELETED_EVERY));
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
