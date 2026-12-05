//! One page of leftovers (D1): rows of a covered table the pass did not touch, with a
//! generation below the type's or a fetch from before the pass started. The tables are
//! taken in order: the listed type, then each covered child type in `EntityType` order.
//!
//! The scan leaves out rows with a confirmed delete, so they cost a pass nothing; a
//! leftover marked deleted is provisionally deleted (stage 4b D5).
//!
//! A listed type's leftovers are retrieved (D4). A live one is written like a page row,
//! with its children; the target decides whether that restores a deleted row. One that
//! cannot be projected is handed to the worker, which parks it (D16). A live row that is
//! not live in Stripe is handed to the notification worker, which applies rule 4 with
//! its recheck (stage 4b D7). A provisionally deleted row is settled here instead
//! (stage 4b D6): a deleted stub confirms its delete, "not found" restamps it, and a
//! failed retrieve leaves it as it is. A child type's leftovers each get one provisional
//! mark dated at the time of its page, with the pass's start as its fetch time, without a
//! retrieve (D5; stage 4b D8): their parent was listed or retrieved in this pass with its
//! whole child list.
//!
//! Every unit keeps the usual order of effects (rule 6). A page of leftovers is found by
//! a scan that its own target write changes: a written, restamped or marked row is no
//! longer a leftover, so a repeat after a failure past the write does not see it again,
//! and the `EntityWritten` events of a unit that fails after its target write are not
//! sent on the repeat.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;

use tokio::sync::Semaphore;

use super::{Backfiller, Did, Group, LEFTOVER_PAGE, PassContext, PassReport, fails_the_step};
use crate::engine::lease_keeper::Permit;
use crate::engine::worker::fetch::fetch_entity_by_type;
use crate::engine::worker::plan::delete_op;
use crate::engine::worker::{Fetch, plan_sighting};
use crate::engine::{APPLY_BATCH, join_all};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityKey, EntityType, Generation};
use crate::ports::observer::Work;
use crate::ports::target::{LeftoverPage, LeftoverScan, RowKey, RowOp, RowOutcome, TableRef};
use crate::registry;
use crate::settings::Settings;
use crate::state::passes::{PassRecord, Phase};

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

        // Step 1: the page, without the gate.
        let page = self.scan(kind, &record, after, permit, settings).await?;
        let keys = self.entity_keys(kind, &page);

        // Step 2: every row is retrieved, without the gate, with the children still
        // covered.
        let skip: BTreeSet<EntityType> = registry::children(kind)
            .into_iter()
            .filter(|child| !record.covers.contains_key(child))
            .collect();
        let results = self.fetch_all(&keys, settings, &skip).await;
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
        let fetched: Vec<Fetched> = results.collect();

        // Step 3: the gate, until the save.
        let _gate = self.deps.units.clone().lock_owned().await;
        let now = self.deps.clock.now();

        // Step 4: plan each row; a live row not live in Stripe is handed over.
        let generation = record.covers[&kind];
        let mut ops: Vec<(EntityKey, RowOp)> = Vec::new();
        let mut handed: Vec<EntityKey> = Vec::new();
        // Parents not written for any reason but being gone: their children were not
        // written, so no child row of this pass can be judged a leftover.
        let mut unseen = false;
        for ((row, key), fetch) in page.rows.iter().zip(&keys).zip(fetched) {
            match fetch {
                Ok(Fetch::Live {
                    row: live,
                    children,
                }) => {
                    // The target decides whether the row, or a child, is restored.
                    match plan_sighting(&live, &children, settings, ctx.generations) {
                        // D16: a value that does not fit its column; the worker parks it,
                        // whether or not the row is deleted.
                        Err(_) => {
                            handed.push(key.clone());
                            unseen = true;
                        }
                        Ok(planned) => ops.extend(planned),
                    }
                }
                // A provisional delete is confirmed by a stub.
                Ok(Fetch::DeletedStub { fetched_at }) if row.deleted => {
                    ops.push((
                        key.clone(),
                        delete_op(key, fetched_at, fetched_at, true, settings, generation),
                    ));
                }
                // A provisional delete that is still not found stays provisional; the
                // restamp stops it being a leftover.
                Ok(Fetch::NotFound { .. }) if row.deleted => {
                    ops.push((key.clone(), restamp(settings, kind, &row.key, &record)));
                }
                // A live row not live in Stripe: the worker applies rule 4 with its
                // recheck, and it is D5's evidence about the children.
                Ok(Fetch::DeletedStub { .. } | Fetch::NotFound { .. }) => {
                    handed.push(key.clone());
                }
                // A permanent error says nothing about the children. The row is not
                // restamped: it stays a leftover, so a repeat of this unit after a
                // failed save retrieves it again and sets the flag again. A live row
                // goes to the worker; a provisionally deleted one is left as it is,
                // never handed over (stage 4b D6).
                Err(_) => {
                    if !row.deleted {
                        handed.push(key.clone());
                    }
                    unseen = true;
                }
            }
        }

        // Step 5: write, observers, handover, save. Refused ops: what the
        // applied ones need is finished, nothing is saved, and the unit is repeated.
        let written = self.write(&ops, permit, now, settings, &mut report).await?;
        let outcomes = written.outcomes;
        if written.refused {
            self.finish_refused(&ops, &outcomes, &work(&record)).await?;
            return Ok(report);
        }
        self.tell_written(&ops, &outcomes, &record).await?;
        record.children_unseen |= unseen;
        self.hand_over(handed, now, &mut report).await?;
        self.save_page(kind, kind, record, &page, permit).await?;
        Ok(report)
    }

    /// A page of a child type's leftovers (D5), all of it under the gate, so the worker
    /// cannot write a row between the scan and its mark.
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
        // One provisional mark per row, live or provisionally deleted (stage 4b D8). It is
        // dated now, so a row is never older as deleted than it has been marked, and a
        // pass that started long ago cannot make it due for removal at once; its fetch
        // time is the pass's start, the evidence. The target leaves an earlier mark's
        // date alone, so a repeated unit keeps the first.
        let ops: Vec<(EntityKey, RowOp)> = self
            .entity_keys(table, &page)
            .into_iter()
            .map(|key| {
                let started = record.started_at;
                let op = delete_op(&key, now, started, false, settings, generation);
                (key, op)
            })
            .collect();

        let written = self.write(&ops, permit, now, settings, &mut report).await?;
        let outcomes = written.outcomes;
        if written.refused {
            self.finish_refused(&ops, &outcomes, &work(&record)).await?;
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
        let events = self.written_events(ops, outcomes, &work(record));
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
