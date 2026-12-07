//! Pagination writes (spec 10): a list request carrying a cursor (`starting_after` or
//! `ending_before`) may first run one flow of the listed type, so that the list changes
//! between two pages. The one fault that changes the truth: the flow is an ordinary one.
//!
//! - **Draw.** Per request, by its ticket: `Faults::fires` under the name `pagination_write`
//!   at `api.pagination_writes`. A first page (no cursor) draws nothing and never writes;
//!   neither do the events APIs and the destination views, which do not call this.
//! - **Write.** `World::pagination_write(scope, listed type)`, under the handler's lock, before
//!   the page (and any stale view) is computed, whatever the page's answer turns out to be.
//!   The world picks the flow and its parameters from its own stream
//!   `"{scope}/pagination_write"` with its own count of generated values, which no generator
//!   lane draws from, so the generator's draws do not move. Object IDs come from per-type
//!   streams every flow shares, and run numbers are global: a write that creates objects
//!   gives later objects of those types, and later runs, other IDs and numbers. So with this
//!   fault on, the truth depends on the consumer's request sequence (spec 12.2); the same
//!   seed and request sequence make the same writes.
//! - **Listed type.** A list's own type; for a sub-list of a type's children the parent
//!   (`/v1/invoices/{id}/lines`: Invoice), for one selected by a filter the type itself
//!   (`/v1/customers/{id}/payment_methods`: PaymentMethod; `/v1/charges/{id}/refunds`:
//!   Refund).
//! - **Nothing to run.** The world answers `None` for a type with no flow (accounts, an
//!   invoice's payments), with nothing to change, or while activity is off: nothing is
//!   written and nothing recorded.
//! - **Effects.** The flow emits its events and queues its tasks as any flow; the events are
//!   matched to webhook destinations at the next world lock, and the wall-mode driver is
//!   woken. Each run is recorded with the request's `Request-Id`, the flow and its run.

use ductkit_stripe_world::{AccountId, ObjectType, SubList, TypeDescriptor, World, descriptor};

use crate::faults::{FaultKind, RequestFaults};
use crate::handle::Shared;

/// The fault's draw name.
const FAULT: &str = "pagination_write";

/// The type a write on the sub-list `sub` of `d`'s type is of: the parent for a list of its
/// children, the type itself for a list its filter selects.
pub(crate) fn sublist_type(d: &TypeDescriptor, sub: &SubList) -> ObjectType {
    match sub.by {
        None => sub.parent,
        Some(_) => d.ty,
    }
}

/// Runs one flow of `ty` in `scope` if the request's draw fires; records it.
pub(crate) fn apply(
    shared: &Shared,
    world: &mut World,
    scope: &AccountId,
    ty: ObjectType,
    request: &RequestFaults,
) {
    let faults = &shared.faults;
    let p = faults.state().config.api.pagination_writes;
    if !faults.fires(FAULT, p, &request.ticket) {
        return;
    }
    let Some(run) = world.pagination_write(scope, ty) else {
        return;
    };
    faults.record(
        world.now(),
        FaultKind::PaginationWrite,
        &request.request_id,
        format!(
            "ran {} (run {}) in {} before the page of {}",
            run.flow,
            run.run,
            scope.as_str(),
            descriptor(ty).object
        ),
    );
    shared.wake.notify_one();
}
