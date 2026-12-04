//! One page of leftovers (D1): rows of a covered table the pass did not touch, with a
//! generation below the type's or a fetch from before the pass started. The tables are
//! taken in order: the listed type, then each covered child type in `EntityType` order.
//!
//! A listed type's leftovers are retrieved (D4): a live one is written like a page row,
//! with its children; any other is handed to the notification worker, which applies
//! rule 4 with its recheck. A child type's leftovers are removed without a retrieve
//! (D5): their parent was listed or retrieved in this pass with its whole child list. A
//! row with a confirmed tombstone is restamped either way.
//!
//! Unlike a list page, a page of leftovers is found by a scan that its own target write
//! changes: a written, restamped or removed row is no longer a leftover, so a repeat
//! after a failure past the write does not see it again. A child type's page therefore
//! writes the revocable tombstones of the rows it removes before it removes them, an
//! exception to the order of effects (rule 6) for this unit only: a tombstone dated at
//! the pass start beside a row not yet removed is harmless, and the repeat scans and
//! removes the row again. The listed type's page keeps the usual order (write, then
//! revoke): revoking first would leave a soft-deleted row without the tombstone that
//! lets a later sighting revive it, should the write fail. The `EntityWritten` events of
//! a leftovers unit that fails after its target write are not sent on the repeat.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;

use tokio::sync::Semaphore;

use super::{Backfiller, Did, Group, LEFTOVER_PAGE, PassContext, PassReport, fails_the_step};
use crate::engine::lease_keeper::Permit;
use crate::engine::worker::fetch::fetch_entity_by_type;
use crate::engine::worker::plan::delete_op;
use crate::engine::worker::{Fetch, Step, plan_sighting};
use crate::engine::{APPLY_BATCH, join_all};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityKey, EntityType, Generation};
use crate::ports::observer::Work;
use crate::ports::target::{LeftoverPage, LeftoverScan, RowKey, RowOp, RowOutcome, TableRef};
use crate::registry;
use crate::rules::delete::Tombstone;
use crate::settings::Settings;
use crate::state::passes::{PassRecord, Phase};
use crate::state::tombstones::Tombstones;

type Fetched = Result<Fetch, PortError>;

// A child type's page of leftovers is one table of at most `LEFTOVER_PAGE` rows, so it is
// one apply batch: a refusal refuses all of its ops, and none is applied.
const _: () = assert!(LEFTOVER_PAGE as usize <= APPLY_BATCH);

impl Backfiller {
    /// One page of leftovers of the pass of `kind`, which is in its leftovers phase. A
    /// child type no longer covered is skipped; with no table left the pass completes.
    pub(super) async fn leftovers(
        &mut self,
        kind: EntityType,
        group: &Group,
        permit: Permit,
        ctx: &PassContext<'_>,
    ) -> Result<PassReport, PortError> {
        let mut record = self.state.passes[&kind].clone();
        // Child types now halted or unmapped are no longer covered: their rows are left
        // as they are.
        record
            .covers
            .retain(|covered, _| group.contains_key(covered));
        let Phase::Leftovers { kind: at, after } = record.phase.clone() else {
            unreachable!("a page of leftovers is taken in the leftovers phase");
        };
        let table = if at == kind || record.covers.contains_key(&at) {
            Some(at)
        } else {
            next_table(kind, &record.covers, at)
        };
        let after = if table == Some(at) { after } else { None };
        let Some(table) = table.filter(|t| *t == kind || !record.children_unseen) else {
            return self.complete(kind, group, permit.token).await;
        };
        if table == kind {
            self.listed_leftovers(kind, record, after, permit, ctx)
                .await
        } else {
            self.child_leftovers(kind, table, record, after, permit, ctx.settings)
                .await
        }
    }

    /// A page of the listed type's leftovers (D4).
    async fn listed_leftovers(
        &mut self,
        kind: EntityType,
        mut record: PassRecord,
        after: Option<RowKey>,
        permit: Permit,
        ctx: &PassContext<'_>,
    ) -> Result<PassReport, PortError> {
        let settings = ctx.settings;
        let mut report = PassReport::new(Did::Leftovers, Some(kind));

        // Step 1: the page and its tombstones, without the gate.
        let page = self.scan(kind, &record, after, permit, settings).await?;
        let keys = self.entity_keys(kind, &page);
        let first = self.read_tombstones(keys.clone()).await?;

        // Steps 2 and 3: the rows without a confirmed tombstone are retrieved, without
        // the gate, with the children still covered.
        let to_fetch: Vec<EntityKey> = keys
            .iter()
            .filter(|key| !matches!(first.get(key), Some(Tombstone::Confirmed { .. })))
            .cloned()
            .collect();
        let skip: BTreeSet<EntityType> = registry::children(kind)
            .into_iter()
            .filter(|child| !record.covers.contains_key(child))
            .collect();
        let results = self.fetch_all(&to_fetch, settings, &skip).await;
        let errors = || results.iter().filter_map(|r| r.as_ref().err());
        if let Some((_, e)) = errors().find(|(_, e)| fails_the_step(e)) {
            return Err(e.clone());
        }
        // A list of children not permitted is the child type's error (as in a list page).
        if let Some((failed, e)) = errors().find(|(_, e)| e.kind == PortErrorKind::NotPermitted) {
            report.type_error(*failed, e.clone());
            return Ok(report);
        }
        let results = results.into_iter().map(|r| r.map_err(|(_, e)| e));
        let mut fetched: HashMap<EntityKey, Fetched> = to_fetch.into_iter().zip(results).collect();

        // Step 4: the gate, until the save; the tombstones again, with the children's.
        let _gate = self.deps.units.clone().lock_owned().await;
        let now = self.deps.clock.now();
        let children = fetched.values().flat_map(|fetched| match fetched {
            Ok(Fetch::Live { children, .. }) => children.as_slice(),
            _ => &[],
        });
        let tombstones = self
            .read_tombstones(
                keys.iter()
                    .cloned()
                    .chain(children.map(|c| c.key.clone()))
                    .collect(),
            )
            .await?;

        // Steps 5 and 6: write what is live; hand over the rest.
        let mut ops: Vec<(EntityKey, RowOp)> = Vec::new();
        let mut revived: Vec<EntityKey> = Vec::new();
        let mut handed: Vec<EntityKey> = Vec::new();
        // Parents handed over for any reason but being gone: their children were not
        // written, so no child row of this pass can be judged a leftover.
        let mut unseen = false;
        for (row, key) in page.rows.iter().zip(&keys) {
            let tombstone = tombstones.get(key).copied();
            let restamp = (key.clone(), restamp(settings, kind, &row.key, &record));
            let fetch = fetched.remove(key);
            let Some(fetch) =
                fetch.filter(|_| !matches!(tombstone, Some(Tombstone::Confirmed { .. })))
            else {
                // Rule 4: a confirmed delete is final, whatever a retrieve says.
                ops.push(restamp);
                continue;
            };
            match fetch {
                Ok(Fetch::Live {
                    row: live,
                    children,
                }) => {
                    let planned = plan_sighting(
                        &live,
                        &children,
                        tombstone,
                        &tombstones,
                        settings,
                        ctx.generations,
                    );
                    match planned {
                        // D16: a value that does not fit its column; the worker parks it.
                        Err(_) => {
                            handed.push(key.clone());
                            unseen = true;
                        }
                        Ok(Step::Write {
                            ops: planned,
                            tombstone,
                        }) => {
                            revived.extend(super::revived(&planned, &tombstone));
                            ops.extend(planned);
                        }
                        // A revocable tombstone no older than the retrieve: the worker
                        // removed the row since.
                        Ok(_) => {}
                    }
                }
                // Not live: the worker applies rule 4 with its recheck, and it is D5's
                // evidence about the children. A soft-deleted row is restamped so it
                // stops being a leftover.
                Ok(Fetch::DeletedStub { .. } | Fetch::NotFound { .. }) => {
                    handed.push(key.clone());
                    if row.deleted {
                        ops.push(restamp);
                    }
                }
                // A permanent error says nothing about the children. The row is not
                // restamped: it stays a leftover, so a repeat of this unit after a
                // failed save retrieves it again and sets the flag again.
                Err(_) => {
                    unseen = true;
                    handed.push(key.clone());
                }
            }
        }

        // Step 7: write, revoke, observers, handover, save. Refused ops: what the
        // applied ones need is finished, nothing is saved, and the unit is repeated.
        let written = self.write(&ops, permit, now, settings, &mut report).await?;
        let outcomes = written.outcomes;
        if written.refused {
            self.finish_refused(
                permit.token,
                &ops,
                &outcomes,
                &revived,
                &work(&record),
                record.started_at,
                &record.covers,
            )
            .await?;
            return Ok(report);
        }
        self.revoke(permit.token, &revived).await?;
        self.tell_written(&ops, &outcomes, &record).await?;
        record.children_unseen |= unseen;
        self.hand_over(handed, now, &mut report).await?;
        self.save_page(kind, kind, record, &page, permit).await?;
        Ok(report)
    }

    /// A page of a child type's leftovers (D5), all of it under the gate, so the worker
    /// cannot write a row between the scan and its removal.
    async fn child_leftovers(
        &mut self,
        kind: EntityType,
        table: EntityType,
        record: PassRecord,
        after: Option<RowKey>,
        permit: Permit,
        settings: &Settings,
    ) -> Result<PassReport, PortError> {
        let mut report = PassReport::new(Did::Leftovers, Some(kind));
        let generation = record.covers[&table];
        let _gate = self.deps.units.clone().lock_owned().await;
        let now = self.deps.clock.now();
        let page = self.scan(table, &record, after, permit, settings).await?;
        let keys = self.entity_keys(table, &page);
        let tombstones = self.read_tombstones(keys.clone()).await?;

        let started_at = record.started_at;
        let ops: Vec<(EntityKey, RowOp)> = page
            .rows
            .iter()
            .zip(&keys)
            .map(|(row, key)| {
                let op = match tombstones.get(key) {
                    Some(Tombstone::Confirmed { .. }) => {
                        restamp(settings, table, &row.key, &record)
                    }
                    _ => delete_op(key, started_at, settings, generation),
                };
                (key.clone(), op)
            })
            .collect();
        // A revocable tombstone for each row about to be removed, never moved back,
        // written before the removal (see the module doc).
        let removed: Vec<(EntityKey, Tombstone)> = ops
            .iter()
            .filter(|(_, op)| !matches!(op, RowOp::Restamp { .. }))
            .map(|(key, _)| {
                let at = match tombstones.get(key) {
                    Some(Tombstone::Revocable { at }) => (*at).max(started_at),
                    _ => started_at,
                };
                (key.clone(), Tombstone::Revocable { at })
            })
            .collect();
        if !removed.is_empty() {
            let store = Tombstones {
                store: &*self.deps.store,
            };
            self.bounded("tombstone write", store.put(permit.token, &removed))
                .await?;
        }

        let written = self.write(&ops, permit, now, settings, &mut report).await?;
        let outcomes = written.outcomes;
        if written.refused {
            self.finish_refused(
                permit.token,
                &ops,
                &outcomes,
                &[],
                &work(&record),
                record.started_at,
                &record.covers,
            )
            .await?;
            return Ok(report);
        }
        self.tell_written(&ops, &outcomes, &record).await?;
        self.save_page(kind, table, record, &page, permit).await?;
        Ok(report)
    }

    /// One page of `table`'s leftovers of the pass, from the row after `after`.
    async fn scan(
        &self,
        table: EntityType,
        record: &PassRecord,
        after: Option<RowKey>,
        permit: Permit,
        settings: &Settings,
    ) -> Result<LeftoverPage, PortError> {
        // A fresh permit for the token before each target call.
        self.writer.permit(permit)?;
        let scan = LeftoverScan {
            table: TableRef::from(&settings.mappings[&table]),
            below_generation: Some(record.covers[&table]),
            fetched_before: Some(record.started_at),
            after,
            limit: LEFTOVER_PAGE,
        };
        self.bounded("leftover scan", self.deps.target.scan_leftovers(&scan))
            .await
    }

    fn entity_keys(&self, table: EntityType, page: &LeftoverPage) -> Vec<EntityKey> {
        page.rows
            .iter()
            .map(|row| EntityKey {
                account: row.key.account.clone(),
                kind: table,
                id: row.key.id.clone(),
            })
            .collect()
    }

    /// Retrieves each of `keys` with its children not in `skip`, at most
    /// `limits.worker_concurrency` at once. Results in the order of `keys`.
    async fn fetch_all(
        &self,
        keys: &[EntityKey],
        settings: &Settings,
        skip: &BTreeSet<EntityType>,
    ) -> Vec<Result<Fetch, (EntityType, PortError)>> {
        let permits = Semaphore::new(settings.limits.worker_concurrency.max(1) as usize);
        let fetches = keys
            .iter()
            .map(|key| {
                let permits = &permits;
                Box::pin(async move {
                    let _permit = permits.acquire().await.expect("the semaphore stays open");
                    fetch_entity_by_type(
                        &*self.deps.stripe,
                        &*self.deps.clock,
                        &self.deps.platform,
                        key,
                        settings,
                        skip,
                    )
                    .await
                }) as Pin<Box<dyn Future<Output = _> + Send + '_>>
            })
            .collect();
        join_all(fetches).await
    }

    /// The `EntityWritten` events of the unit, to the observers.
    async fn tell_written(
        &self,
        ops: &[(EntityKey, RowOp)],
        outcomes: &[Option<RowOutcome>],
        record: &PassRecord,
    ) -> Result<(), PortError> {
        let events = self.written_events(
            ops,
            outcomes,
            &work(record),
            record.started_at,
            &record.covers,
        );
        self.deps.observers.deliver(events).await
    }

    /// Saves the unit: the rows it scanned, and the phase past the page, on to the next
    /// table, or done.
    async fn save_page(
        &mut self,
        kind: EntityType,
        table: EntityType,
        mut record: PassRecord,
        page: &LeftoverPage,
        permit: Permit,
    ) -> Result<(), PortError> {
        record.unit += 1;
        record.leftovers += page.rows.len() as u64;
        record.phase = match &page.next {
            Some(next) => Phase::Leftovers {
                kind: table,
                after: Some(next.clone()),
            },
            None => {
                match next_table(kind, &record.covers, table).filter(|_| !record.children_unseen) {
                    Some(next) => Phase::Leftovers {
                        kind: next,
                        after: None,
                    },
                    None => Phase::Done,
                }
            }
        };
        self.save(permit.token, kind, record).await
    }
}

/// The unit of the pass that `record` is at, for event IDs.
fn work(record: &PassRecord) -> Work {
    Work::Page {
        pass: record.started_at,
        unit: record.unit,
    }
}

/// The table after `table` in the walk: the first covered child type after it in
/// `EntityType` order, or the first one at all after the listed type.
fn next_table(
    kind: EntityType,
    covers: &BTreeMap<EntityType, Generation>,
    table: EntityType,
) -> Option<EntityType> {
    covers
        .keys()
        .copied()
        .filter(|child| *child != kind)
        .find(|child| table == kind || *child > table)
}

/// The op that marks a row of `table` as settled by the pass without changing what it
/// holds: the pass's start and the type's generation.
fn restamp(settings: &Settings, table: EntityType, key: &RowKey, record: &PassRecord) -> RowOp {
    RowOp::Restamp {
        table: TableRef::from(&settings.mappings[&table]),
        key: key.clone(),
        fetched_at: record.started_at,
        generation: record.covers[&table],
    }
}
