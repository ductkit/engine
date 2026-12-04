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
use crate::engine::worker::{FetchedRow, Step, TombstoneChange, plan_sighting};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityKey, EntityType};
use crate::ports::notify::{Notification, Source};
use crate::ports::observer::{Event, EventKind, Work};
use crate::ports::stripe::ListRequest;
use crate::ports::target::RowOp;
use crate::rules::delete::Tombstone;
use crate::state::passes::Phase;
use crate::state::tombstones::Tombstones;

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
                    if tombstone == TombstoneChange::Revoke {
                        revived.push(item.row.key.clone());
                    }
                    let children = planned.iter().skip(1);
                    revived.extend(
                        children
                            .filter(|(_, op)| matches!(op, RowOp::Upsert { revive: true, .. }))
                            .map(|(key, _)| key.clone()),
                    );
                    ops.extend(planned);
                }
                Ok(_) => {}
            }
        }

        // Step 4: the write (rule 8: not while the target's clock is off).
        let mut outcomes = Vec::new();
        if !ops.is_empty() {
            self.writer.permit(permit)?;
            report.skew = self.writer.check_skew(now, settings).await?;
            let refs: Vec<&RowOp> = ops.iter().map(|(_, op)| op).collect();
            let applied = self.writer.apply(&refs, permit).await?;
            report.last_apply = applied.last_apply;
            report.rows_written = applied.outcomes.iter().flatten().count();
            if !applied.refused.is_empty() {
                // Nothing is saved: the page is repeated.
                for (i, e) in applied.refused {
                    report.type_error(ops[i].0.kind, e);
                }
                return Ok(report);
            }
            outcomes = applied.outcomes;
        }

        // Step 5: the tombstones of revived rows and children, in one fenced write.
        if !revived.is_empty() {
            let store = Tombstones {
                store: &*self.deps.store,
            };
            self.bounded("tombstone write", store.revoke(permit.token, &revived))
                .await?;
        }

        // Step 6: the observers. IDs follow the pass and the unit, so a repeat sends
        // the same ones.
        let rows = record.rows + report.rows_written as u64;
        let observers = &self.deps.observers;
        let work = Work::Page {
            pass: record.started_at,
            unit: record.unit,
        };
        let mut events = Vec::new();
        for ((key, op), outcome) in ops.iter().zip(outcomes) {
            let (
                Some(outcome),
                RowOp::Upsert {
                    fetched_at,
                    generation,
                    ..
                },
            ) = (outcome, op)
            else {
                continue;
            };
            let event = EventKind::EntityWritten {
                key: key.clone(),
                fetched_at: *fetched_at,
                outcome,
                generation: *generation,
            };
            events.push(observers.event(Event::entity_event_id(key, &work, "written"), event));
        }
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

        // Step 7: what could not be written goes to the worker (D16).
        if !handed.is_empty() {
            let notes: Vec<Notification> = handed
                .into_iter()
                .map(|key| Notification {
                    key,
                    source: Source::Leftover,
                    observed_at: now,
                    delete_seen: false,
                })
                .collect();
            self.bounded("handover publish", self.deps.sink.publish(&notes))
                .await?;
            report.handed_over = notes.len();
        }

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
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        let store = Tombstones {
            store: &*self.deps.store,
        };
        let found = self.bounded("tombstone read", store.get(&keys)).await?;
        Ok(keys
            .into_iter()
            .zip(found)
            .filter_map(|(key, tombstone)| Some((key, tombstone?)))
            .collect())
    }
}
