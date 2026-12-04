//! Control commands, through the `Rig`'s control channel.

use super::*;
use crate::ids::{EntityKey, Seq};
use crate::ports::notify::ParkItem;
use crate::state::passes::Demand;

use EntityType::InvoiceLineItem;

fn key(kind: EntityType, id: &str) -> EntityKey {
    EntityKey {
        account: platform(),
        kind,
        id: id.into(),
    }
}

fn pause(reason: &str) -> Command {
    Command::Pause {
        reason: reason.into(),
    }
}

fn clear(id: &str) -> Command {
    Command::ClearError {
        error_id: Some(id.into()),
    }
}

/// How many of the session's loops run, by the status snapshot.
fn loops_running(engine: &Instance) -> usize {
    let loops = [
        TaskName::PollerV1,
        TaskName::PollerV2,
        TaskName::Worker,
        TaskName::Backfiller,
    ];
    let tasks = engine.status.snapshot().tasks;
    tasks
        .iter()
        .filter(|t| loops.contains(&t.task) && t.running)
        .count()
}

/// Whether another holder could take the lease now.
fn lease_free(rig: &Rig) -> bool {
    ready(rig.lock.acquire(&pipeline(), "other", S(30)))
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn pause_stops_work_and_resume_continues() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    // Sent directly, so the state is seen the moment the reply comes.
    assert_eq!(engine.control.send(pause("maintenance")).await, Ok(()));
    assert_eq!(loops_running(&engine), 0, "stopped before the reply");
    rig.notify(Customer, "cus_1");
    rig.idle(S(60)).await;
    assert!(rig.row(Customer, "cus_1").is_none(), "no work while paused");
    assert!(!lease_free(&rig), "the lease is still held");
    let paused = rig.state().paused.expect("the pause is saved");
    assert_eq!(paused.reason, "maintenance");

    assert_eq!(engine.control.send(Command::Resume).await, Ok(()));
    assert_eq!(loops_running(&engine), 4, "started before the reply");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert_eq!(rig.state().paused, None);
    let kinds = rig.kinds();
    let paused_at = kinds
        .iter()
        .position(|k| {
            *k == EventKind::Paused {
                reason: "maintenance".into(),
            }
        })
        .expect("Paused");
    let resumed_at = kinds
        .iter()
        .position(|k| *k == EventKind::Resumed)
        .expect("Resumed");
    assert!(paused_at < resumed_at);
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_pause_is_answered_once_the_unit_under_way_has_finished() {
    let rig = Rig::live(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    rig.target.faults().hold();
    let calls = rig.target.faults().calls();
    rig.notify(Customer, "cus_1");
    rig.until("a unit reaches the target", || {
        rig.target.faults().calls() > calls
    })
    .await;

    let control = engine.control.clone();
    let reply = tokio::spawn(async move { control.send(pause("ops")).await });
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert!(!reply.is_finished(), "the loops are still stopping");
    rig.target.faults().release();
    assert_eq!(finish(&rig.clock, reply, S(60)).await, Ok(()));
    assert!(rig.row(Customer, "cus_1").is_some(), "the unit finished");
    assert_eq!(loops_running(&engine), 0);
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_pause_survives_a_restart() {
    let rig = Rig::new(&[Customer]);
    let first = rig.start();
    rig.polling().await;
    assert_eq!(rig.command(&first, pause("ops")).await, Ok(()));
    first.shutdown(&rig).await;

    rig.notify(Customer, "cus_1");
    let requests = rig.stripe.requests().len();
    let second = rig.start();
    rig.until("the second session", || {
        rig.count(|k| matches!(k, EventKind::LeaseAcquired { .. })) == 2
    })
    .await;
    rig.idle(S(60)).await;
    assert_eq!(rig.stripe.requests().len(), requests, "no Stripe request");
    assert!(rig.row(Customer, "cus_1").is_none());
    assert_eq!(second.status.snapshot().state, RunState::Paused);

    assert_eq!(rig.command(&second, Command::Resume).await, Ok(()));
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    second.shutdown(&rig).await;
}

#[tokio::test]
async fn clearing_an_error_resumes_a_halted_pipeline() {
    let rig = Rig::new(&[Customer]);
    let stripe = rig.rigged(None);
    let engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    // The fault happens once: by the time it is cleared, it is fixed.
    stripe
        .events
        .fail_next(1, PortError::new(PortErrorKind::Unauthorized, "bad key"));
    rig.until("halted", || rig.halted()).await;
    rig.notify(Customer, "cus_1");
    rig.idle(S(30)).await;
    assert!(rig.row(Customer, "cus_1").is_none());

    let id = "poller_v1/unauthorized";
    assert_eq!(rig.command(&engine, clear(id)).await, Ok(()));
    assert!(rig.state().errors.is_empty());
    assert!(rig.kinds().contains(&EventKind::ErrorCleared {
        error_id: id.into()
    }));
    // The failure counts were reset too (ruling 6).
    let poller = engine
        .status
        .snapshot()
        .tasks
        .into_iter()
        .find(|t| t.task == TaskName::PollerV1)
        .unwrap();
    assert_eq!((poller.restarts, poller.consecutive_failures), (0, 0));
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn clearing_an_unknown_error_is_refused() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    assert_eq!(
        rig.command(&engine, clear("nope")).await,
        Err("no such error: nope".into())
    );
    assert_eq!(
        rig.count(|k| matches!(k, EventKind::ErrorCleared { .. })),
        0
    );
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn clearing_a_type_error_drains_its_backlog() {
    let rig = Rig::new(&[Customer, Invoice]);
    let stripe = rig.rigged(Some(Customer));
    let engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.notify(Customer, "cus_2");
    rig.until("the error", || {
        rig.has_error("worker/customer/not_permitted")
    })
    .await;
    rig.idle(S(30)).await;
    assert_eq!(rig.pending(), 2, "the backlog waits");

    stripe.deny(None);
    let all = Command::ClearError { error_id: None };
    assert_eq!(rig.command(&engine, all).await, Ok(()));
    rig.until("the backlog drains", || rig.pending() == 0).await;
    assert!(rig.row(Customer, "cus_1").is_some());
    assert!(rig.row(Customer, "cus_2").is_some());
    assert!(rig.state().errors.is_empty());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn resync_fetches_the_entity_again() {
    let rig = Rig::live(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    // Changed in Stripe without an event.
    rig.stripe.put(
        &Scope::Platform,
        Customer,
        json!({ "id": "cus_1", "object": "customer" }),
    );
    rig.idle(S(30)).await;
    assert!(rig.row(Customer, "cus_1").is_none());

    let resync = Command::Resync {
        key: key(Customer, "cus_1"),
    };
    assert_eq!(rig.command(&engine, resync).await, Ok(()));
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn resync_of_a_line_item_is_refused() {
    let rig = Rig::new(&[Invoice, InvoiceLineItem]);
    let engine = rig.start();
    rig.polling().await;
    let line = Command::Resync {
        key: key(InvoiceLineItem, "il_1"),
    };
    assert_eq!(
        rig.command(&engine, line).await,
        Err("resync its parent".into())
    );
    let unmapped = Command::Resync {
        key: key(Customer, "cus_1"),
    };
    assert_eq!(
        rig.command(&engine, unmapped).await,
        Err("customer is not mapped".into())
    );
    assert_eq!(rig.pending(), 0, "nothing published");
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn retry_parked_processes_parked_entities() {
    let rig = Rig::live(&[Customer]);
    rig.stripe.put(
        &Scope::Platform,
        Customer,
        json!({ "id": "cus_1", "object": "customer" }),
    );
    let note = Notification {
        key: key(Customer, "cus_1"),
        source: Source::Webhook,
        observed_at: rig.clock.now(),
        delete_seen: false,
    };
    ready(rig.notes.publish(&[note])).unwrap();
    let parked = ParkItem {
        key: key(Customer, "cus_1"),
        seq: Seq(1),
        error: "gave up".into(),
    };
    ready(rig.notes.park(FencingToken(0), &[parked])).unwrap();

    let engine = rig.start();
    rig.polling().await;
    rig.idle(S(30)).await;
    assert!(rig.row(Customer, "cus_1").is_none(), "parked: not retried");

    assert_eq!(rig.command(&engine, Command::RetryParked).await, Ok(()));
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    let stats = ready(rig.notes.stats()).unwrap();
    assert_eq!((stats.pending, stats.parked), (0, 0));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn commands_on_standby_are_refused() {
    let rig = Rig::new(&[Customer]);
    let a = rig.start();
    rig.polling().await;
    let b = rig.start_on(Arc::new(rig.stripe.clone()), "b");
    let standby = Err("standby: this instance does not hold the lease".to_string());
    assert_eq!(rig.command(&b, pause("ops")).await, standby);
    assert_eq!(rig.command(&b, Command::RetryParked).await, standby);
    assert_eq!(rig.state().paused, None);

    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    b.shutdown(&rig).await;
    a.shutdown(&rig).await;
}

#[tokio::test]
async fn a_failed_save_is_reported_and_changes_nothing() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    rig.state_writes
        .fail_next(1, PortError::new(PortErrorKind::Unavailable, "store down"));
    let reply = rig.command(&engine, pause("ops")).await;
    assert!(reply.unwrap_err().contains("store down"));
    assert_eq!(rig.state().paused, None);
    assert_eq!(engine.status.snapshot().paused, None);
    assert_eq!(rig.count(|k| matches!(k, EventKind::Paused { .. })), 0);

    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn the_shutdown_command_ends_run() {
    let rig = Rig::new(&[Customer]);
    let a = rig.start();
    rig.polling().await;
    let b = rig.start_on(Arc::new(rig.stripe.clone()), "b");
    assert_eq!(rig.command(&b, Command::Shutdown).await, Ok(()), "standby");
    finish(&rig.clock, b.task, S(60)).await;

    assert_eq!(rig.command(&a, Command::Shutdown).await, Ok(()));
    finish(&rig.clock, a.task, S(60)).await;
    let next = ready(rig.lock.acquire(&pipeline(), "next", S(30)))
        .unwrap()
        .expect("the lease was released");
    assert!(next.previous_released_cleanly);
}

/// The demand record in the rig's store.
fn demand(rig: &Rig) -> Option<Demand> {
    let key = keys::demand(&Scope::Platform);
    let bytes = ready(rig.store.get(&[key])).unwrap().remove(0)?;
    Some(serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn a_backfill_command_starts_a_pass_for_that_type() {
    let rig = Rig::new(&[Customer, Invoice, InvoiceLineItem]);
    let engine = rig.start();
    rig.until("the first passes", || {
        last_pass(&engine, Customer).is_some() && last_pass(&engine, Invoice).is_some()
    })
    .await;
    let customer = last_pass(&engine, Customer);
    let lists = rig.lists().len();
    // A demand counts when it is later than the start of the last pass.
    rig.idle(S(1)).await;

    let backfill = Command::Backfill {
        kind: Some(InvoiceLineItem),
    };
    assert_eq!(rig.command(&engine, backfill).await, Ok(()));
    let asked = demand(&rig).expect("the demand is saved before the answer");
    assert_eq!(
        asked.backfill.keys().copied().collect::<Vec<_>>(),
        [Invoice]
    );
    rig.until("the invoice pass", || {
        last_pass(&engine, Invoice).is_some_and(|d| d.reason == PassReason::Backfill)
    })
    .await;
    let line_items = last_pass(&engine, InvoiceLineItem).unwrap();
    assert_eq!(
        line_items.reason,
        PassReason::Backfill,
        "covered by the pass"
    );
    rig.idle(S(30)).await;
    assert_eq!(rig.lists()[lists..], ["list invoice"]);
    assert_eq!(last_pass(&engine, Customer), customer, "not listed again");
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_backfill_command_for_an_unmapped_type_is_refused() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    let backfill = Command::Backfill {
        kind: Some(Invoice),
    };
    assert_eq!(
        rig.command(&engine, backfill).await,
        Err("invoice is not mapped".into())
    );
    assert_eq!(demand(&rig), None);
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn backfill_and_sweep_commands_are_refused_on_standby() {
    let rig = Rig::new(&[Customer]);
    let a = rig.start();
    rig.polling().await;
    let b = rig.start_on(Arc::new(rig.stripe.clone()), "b");
    let standby = Err("standby: this instance does not hold the lease".to_string());
    for command in [
        Command::Backfill { kind: None },
        Command::Backfill {
            kind: Some(Customer),
        },
        Command::SweepNow,
    ] {
        assert_eq!(rig.command(&b, command).await, standby);
    }
    assert_eq!(demand(&rig), None);
    b.shutdown(&rig).await;
    a.shutdown(&rig).await;
}

#[tokio::test]
async fn sweep_now_sweeps_every_type() {
    let rig = Rig::new(&[Customer, Invoice]);
    let engine = rig.start();
    rig.until("the first passes", || {
        last_pass(&engine, Customer).is_some() && last_pass(&engine, Invoice).is_some()
    })
    .await;
    rig.idle(S(1)).await;
    assert_eq!(rig.command(&engine, Command::SweepNow).await, Ok(()));
    rig.until("the sweeps", || {
        [Customer, Invoice]
            .iter()
            .all(|kind| last_pass(&engine, *kind).is_some_and(|d| d.reason == PassReason::Sweep))
    })
    .await;
    for kind in [Customer, Invoice] {
        let account = platform();
        assert_eq!(
            rig.count(
                |k| matches!(k, EventKind::SweepStarted { kind: k, account: a } if *k == kind && *a == account)
            ),
            1,
            "{kind:?}"
        );
        assert_eq!(
            rig.count(|k| matches!(k, EventKind::SweepCompleted { kind: k, .. } if *k == kind)),
            1,
            "{kind:?}"
        );
    }
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn clearing_a_child_types_error_backfills_its_parent() {
    let rig = Rig::new(&[Invoice, InvoiceLineItem]);
    rig.passes_done();
    let id = "worker/invoice_line_item/not_permitted";
    rig.store_type_error(id, InvoiceLineItem, rig.clock.now());
    let engine = rig.start();
    rig.polling().await;
    rig.idle(S(1)).await;
    assert_eq!(rig.command(&engine, clear(id)).await, Ok(()));
    let asked = demand(&rig).expect("the demand is saved");
    assert_eq!(
        asked.backfill.keys().copied().collect::<Vec<_>>(),
        [Invoice]
    );
    rig.until("the invoice pass", || {
        last_pass(&engine, Invoice).is_some_and(|d| d.reason == PassReason::Backfill)
    })
    .await;
    assert_eq!(
        last_pass(&engine, InvoiceLineItem).map(|d| d.reason),
        Some(PassReason::Backfill)
    );
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn clearing_a_fresh_error_of_a_listed_type_backfills_nothing() {
    let rig = Rig::new(&[Customer]);
    rig.passes_done();
    let id = "worker/customer/not_permitted";
    rig.store_type_error(id, Customer, rig.clock.now());
    let engine = rig.start();
    rig.polling().await;
    rig.idle(S(1)).await;
    assert_eq!(rig.command(&engine, clear(id)).await, Ok(()));
    rig.idle(S(60)).await;
    assert_eq!(demand(&rig), None);
    assert!(rig.lists().is_empty(), "{:?}", rig.stripe.requests());
    assert_eq!(
        last_pass(&engine, Customer).map(|d| d.reason),
        Some(PassReason::Generation)
    );
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn clearing_an_old_error_of_a_listed_type_backfills_it() {
    let rig = Rig::new(&[Customer]);
    rig.passes_done();
    let offline = rig.settings.thresholds.offline_backfill_after;
    let id = "worker/customer/not_permitted";
    rig.store_type_error(id, Customer, rig.clock.now() - offline - S(1));
    let engine = rig.start();
    rig.polling().await;
    rig.idle(S(1)).await;
    assert_eq!(rig.command(&engine, clear(id)).await, Ok(()));
    let asked = demand(&rig).expect("the demand is saved");
    assert_eq!(
        asked.backfill.keys().copied().collect::<Vec<_>>(),
        [Customer]
    );
    rig.until("the customer pass", || {
        last_pass(&engine, Customer).is_some_and(|d| d.reason == PassReason::Backfill)
    })
    .await;
    engine.shutdown(&rig).await;
}
