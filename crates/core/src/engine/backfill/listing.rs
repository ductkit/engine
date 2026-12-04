//! One list page of a pass: list the type, fetch each item's children, then under the
//! unit gate read tombstones, plan, write, revoke, tell the observers, hand over what
//! cannot be written, and save the cursor.

use std::collections::HashMap;

use super::{
    Backfiller, Did, Group, LIST_PAGE_LIMIT, PassContext, PassReport, SCOPE, fails_the_step,
};
use crate::engine::lease_keeper::Permit;
use crate::engine::throttle::stamped;
use crate::engine::worker::fetch::children_of;
use crate::engine::worker::{FetchedRow, Step, plan_sighting};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityKey, EntityType};
use crate::ports::observer::{Event, EventKind, Work};
use crate::ports::stripe::ListRequest;
use crate::ports::target::RowOp;
use crate::rules::delete::Tombstone;
use crate::state::passes::Phase;

/// A listed entity with the children fetched under it.
struct Item {
    row: FetchedRow,
    children: Vec<FetchedRow>,
}

impl Backfiller {
    /// One page of the pass of `kind`, which is in its listing phase.
    pub(super) async fn list_page(
        &mut self,
        kind: EntityType,
        group: &Group,
        permit: Permit,
        ctx: &PassContext<'_>,
    ) -> Result<PassReport, PortError> {
        let settings = ctx.settings;
        let mut report = PassReport::new(Did::Listed, Some(kind));
        let mut record = self.state.passes[&kind].clone();
        // Step 1: child types now halted or unmapped are no longer covered.
        record
            .covers
            .retain(|covered, _| group.contains_key(covered));
        let Phase::Listing { cursor } = record.phase.clone() else {
            unreachable!("a list page is taken in the listing phase");
        };

        // Step 2: the page and the children of its items, without the gate.
        let before = self.deps.clock.now();
        let (page, stamp) = stamped(self.deps.stripe.list(&ListRequest {
            scope: SCOPE,
            kind,
            parent_id: None,
            cursor: cursor.clone(),
            limit: LIST_PAGE_LIMIT,
            api_version: settings.mappings[&kind].api_version.clone(),
        }))
        .await;
        let page = match page {
            Ok(page) => page,
            Err(e) if fails_the_step(&e) => return Err(e),
            Err(e) if e.kind == PortErrorKind::Invalid && cursor.is_some() && !record.restarted => {
                // D12: the cursor's object was deleted; the listing starts over once,
                // in the same pass.
                record.phase = Phase::Listing { cursor: None };
                record.restarted = true;
                record.unit += 1;
                self.save(permit.token, kind, record).await?;
                return Ok(report);
            }
            Err(e) if e.kind == PortErrorKind::Invalid && cursor.is_some() => {
                // A second refused cursor: the pass is dropped, so that once the type
                // error is cleared a new pass starts from the first page instead of
                // resuming at the same cursor.
                self.drop_pass(permit.token, kind).await?;
                report.type_error(kind, e);
                return Ok(report);
            }
            Err(e) => {
                report.type_error(kind, e);
                return Ok(report);
            }
        };
        let fetched_at = stamp.unwrap_or(before);
        if page.next_cursor.is_some() && page.next_cursor == cursor {
            return Err(PortError::new(
                PortErrorKind::Unavailable,
                format!("the {} list did not advance", kind.as_str()),
            ));
        }
        let children: Vec<EntityType> = record
            .covers
            .keys()
            .copied()
            .filter(|covered| *covered != kind)
            .collect();
        let mut items = Vec::new();
        let mut handed: Vec<EntityKey> = Vec::new();
        'items: for object in page.items {
            let Some(id) = object["id"].as_str().map(str::to_string) else {
                let e = PortError::new(
                    PortErrorKind::Invalid,
                    format!("a {} in the list has no string id", kind.as_str()),
                );
                report.type_error(kind, e);
                return Ok(report);
            };
            let key = EntityKey {
                account: self.deps.platform.clone(),
                kind,
                id,
            };
            let mut rows = Vec::new();
            for &child in &children {
                let found = children_of(
                    &*self.deps.stripe,
                    &*self.deps.clock,
                    &SCOPE,
                    &key,
                    &object,
                    fetched_at,
                    child,
                    settings,
                )
                .await;
                match found {
                    Ok(found) => rows.extend(found),
                    // D16: the parent was deleted meanwhile; the worker sorts it out.
                    Err(e) if e.kind == PortErrorKind::Invalid => {
                        handed.push(key);
                        continue 'items;
                    }
                    Err(e) if fails_the_step(&e) => return Err(e),
                    Err(e) => {
                        report.type_error(child, e);
                        return Ok(report);
                    }
                }
            }
            items.push(Item {
                row: FetchedRow {
                    key,
                    object,
                    fetched_at,
                },
                children: rows,
            });
        }

        // Step 3: the gate, until the save; then the tombstones and the plan.
        let _gate = self.deps.units.clone().lock_owned().await;
        let now = self.deps.clock.now();
        let tombstones = self.tombstones(&items).await?;
        let mut ops: Vec<(EntityKey, RowOp)> = Vec::new();
        let mut revived: Vec<EntityKey> = Vec::new();
        for item in &items {
            let planned = plan_sighting(
                &item.row,
                &item.children,
                tombstones.get(&item.row.key).copied(),
                &tombstones,
                settings,
                ctx.generations,
            );
            match planned {
                // D16: a value that does not fit its column; the worker parks it.
                Err(_) => handed.push(item.row.key.clone()),
                Ok(Step::Write {
                    ops: planned,
                    tombstone,
                }) => {
                    revived.extend(super::revived(&planned, &tombstone));
                    ops.extend(planned);
                }
                Ok(_) => {}
            }
        }

        // Step 4: the write. IDs of events follow the pass and the unit, so a repeat
        // sends the same ones. Refused ops: what the applied ones need is finished,
        // nothing is saved, and the page is repeated.
        let work = Work::Page {
            pass: record.started_at,
            unit: record.unit,
        };
        let written = self.write(&ops, permit, now, settings, &mut report).await?;
        let outcomes = written.outcomes;
        if written.refused {
            self.finish_refused(
                permit.token,
                &ops,
                &outcomes,
                &revived,
                &work,
                now,
                &record.covers,
            )
            .await?;
            return Ok(report);
        }

        // Step 5: the tombstones of revived rows and children, in one fenced write.
        self.revoke(permit.token, &revived).await?;

        // Step 6: the observers.
        let rows = record.rows + report.rows_written as u64;
        let observers = &self.deps.observers;
        let mut events = self.written_events(&ops, &outcomes, &work, now, &record.covers);
        if !record.reason.is_sweep() {
            let tag = format!("progress{}", record.unit);
            let id = Event::pass_event_id(&self.deps.platform, kind, record.started_at, &tag);
            let event = EventKind::BackfillProgressed {
                kind,
                account: self.deps.platform.clone(),
                rows,
            };
            events.push(observers.event(id, event));
        }
        observers.deliver(events).await?;

        // Step 7: what could not be written goes to the worker (D16). Its children were
        // not written: their absence from this pass proves nothing.
        record.children_unseen |= !handed.is_empty();
        self.hand_over(handed, now, &mut report).await?;

        // Step 8: the progress.
        record.phase = match page.next_cursor {
            Some(next) => Phase::Listing { cursor: Some(next) },
            None => Phase::Leftovers { kind, after: None },
        };
        record.unit += 1;
        record.rows = rows;
        self.save(permit.token, kind, record).await?;
        Ok(report)
    }

    /// The tombstones of every item and child, in one read.
    async fn tombstones(&self, items: &[Item]) -> Result<HashMap<EntityKey, Tombstone>, PortError> {
        let keys: Vec<EntityKey> = items
            .iter()
            .flat_map(|item| std::iter::once(&item.row).chain(&item.children))
            .map(|row| row.key.clone())
            .collect();
        self.read_tombstones(keys).await
    }
}
