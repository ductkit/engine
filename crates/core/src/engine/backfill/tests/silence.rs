use super::*;
use crate::ports::notify::NotificationSink;

const HOUR: u64 = 3600;

/// Webhooks the only source (or `poll_v1` too), a threshold of an hour, and both
/// types done at `t(500)`.
async fn world(poll_v1: bool) -> World {
    let w = World::build(&[Customer, Product], false, |s| {
        s.stripe.sources.webhooks = true;
        s.stripe.sources.poll_v1 = poll_v1;
        s.thresholds.receiver_silence_backfill_after = S(HOUR);
    })
    .await;
    for kind in [Customer, Product] {
        let done = PassDone {
            generation: Generation(1),
            reason: PassReason::Generation,
            started_at: t(500),
            completed_at: t(501),
            rows: 0,
            leftovers: 0,
            children_unseen: false,
        };
        w.put(keys::pass_done(&Scope::Platform, kind), &done).await;
    }
    if poll_v1 {
        let record = CursorRecord {
            created: None,
            polled_at: t(0),
        };
        w.put(
            keys::event_cursor(&Scope::Platform, EventStream::V1),
            &record,
        )
        .await;
    }
    w
}

/// The listed types of the passes started by the steps up to idle.
async fn started(w: &World, bf: &mut Backfiller) -> Vec<EntityType> {
    let reports = w.run(bf, 50).await;
    reports
        .iter()
        .filter(|r| r.did == Did::Started)
        .filter_map(|r| r.kind)
        .collect()
}

#[tokio::test]
async fn a_silent_receiver_backfills_when_nothing_polls() {
    let w = world(false).await;
    let mut bf = w.backfiller();
    // The first check only starts the watch.
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Idle);
    let watching = w.state().await.silence.unwrap();
    assert_eq!(watching.watch_from, t(1000));
    assert_eq!(watching.detected_at, None);

    // Heartbeats every minute for two hours, then none.
    for minute in 0..=120 {
        w.notes.heartbeat("r", t(1000 + 60 * minute)).await.unwrap();
    }
    let last = t(1000 + 60 * 120);
    w.advance_to(last + chrono::TimeDelta::minutes(30));
    assert_eq!(
        w.step(&mut bf).await.unwrap().did,
        Did::Idle,
        "not long enough"
    );
    assert_eq!(w.state().await.silence.unwrap().detected_at, None);

    w.advance_to(last + chrono::TimeDelta::minutes(61));
    let detected = w.now();
    assert_eq!(started(&w, &mut bf).await, vec![Customer, Product]);
    let state = w.state().await;
    assert_eq!(state.silence.unwrap().detected_at, Some(detected));
    for kind in [Customer, Product] {
        assert_eq!(state.done[&kind].reason, PassReason::Silence);
    }

    // Still silent, but not for another hour.
    w.clock.advance(S(HOUR / 2));
    assert_eq!(started(&w, &mut bf).await, Vec::<EntityType>::new());
    w.advance_to(detected + chrono::TimeDelta::minutes(61));
    assert_eq!(started(&w, &mut bf).await, vec![Customer, Product]);
}

#[tokio::test]
async fn silence_is_ignored_while_a_poller_is_on() {
    let w = world(true).await;
    let mut bf = w.backfiller();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Idle);
    w.advance_to(t(1000 + 3 * HOUR as i64));
    assert_eq!(started(&w, &mut bf).await, Vec::<EntityType>::new());
    assert_eq!(w.state().await.silence, None);
    assert_eq!(w.notes.faults().calls(), 0, "the history was never read");
}
