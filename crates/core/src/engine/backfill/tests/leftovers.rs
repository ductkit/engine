//! The leftovers phase (D4, D5). Each test runs a first pass, changes the world, and
//! runs the sweep that falls due one `sweep_interval` after the first pass started.

use crate::engine::worker::{WorkContext, WorkReport, Worker, WorkerDeps};
use crate::ports::notify::{Notification, NotificationSink, Source};
use crate::ports::target::TableRef;

use super::*;

use EntityType::{Invoice, InvoiceLineItem};

/// When the sweep starts: the first pass started at `t(1000)`, and the default sweep
/// interval is a day.
const SWEEP: i64 = 1000 + 86_400;

/// Runs a first pass to idle, then moves the clock to when the sweep is due.
async fn first_pass(w: &World, bf: &mut Backfiller) {
    w.run(bf, 50).await;
    w.advance_to(t(SWEEP));
}

fn row_key(key: &EntityKey) -> RowKey {
    RowKey {
        account: key.account.clone(),
        id: key.id.clone(),
    }
}

/// An invoice with its line items embedded.
fn invoice(w: &World, id: &str, lines: &[&str]) {
    let data: Vec<_> = lines
        .iter()
        .map(|line| json!({"id": line, "invoice": id}))
        .collect();
    w.stripe.put(
        &Scope::Platform,
        Invoice,
        json!({"id": id, "lines": {"data": data, "has_more": false}}),
    );
}

fn line(id: &str) -> EntityKey {
    key(InvoiceLineItem, id)
}

/// Marks `key`'s row deleted at `at`, as a `confirmed` or provisional delete would.
pub(super) async fn mark_row_deleted(w: &World, key: &EntityKey, at: Timestamp, confirmed: bool) {
    let op = RowOp::MarkDeleted {
        table: TableRef::from(&w.settings.mappings[&key.kind]),
        key: row_key(key),
        deleted_at: at,
        fetched_at: at,
        generation: Generation(1),
        confirmed,
    };
    let batch = ApplyBatch {
        deadline: t(1_000_000_000),
        ops: vec![op],
    };
    w.target.apply(&batch).await.unwrap();
}

/// Retrieves of `id` made so far.
fn retrieves(w: &World, kind: EntityType, id: &str) -> usize {
    let request = format!("retrieve {} {id}", kind.as_str());
    w.stripe
        .requests()
        .iter()
        .filter(|r| **r == request)
        .count()
}

/// Whether the target was given a delete op.
fn deleted_any(w: &World) -> bool {
    w.seen
        .lock()
        .unwrap()
        .ops
        .iter()
        .any(|op| matches!(op, RowOp::MarkDeleted { .. }))
}

/// The ops the target was given for `key`'s row.
fn ops_on(w: &World, key: &EntityKey) -> usize {
    let table = w.settings.mappings[&key.kind].table.clone();
    w.seen
        .lock()
        .unwrap()
        .ops
        .iter()
        .filter(|op| op_table(op) == table)
        .filter(|op| match op {
            RowOp::Upsert { key: k, .. }
            | RowOp::MarkDeleted { key: k, .. }
            | RowOp::Restamp { key: k, .. } => *k == row_key(key),
        })
        .count()
}

/// The `after` of every scan of `table` made by the pass started at `pass`.
fn scans_after(w: &World, table: &str, pass: Timestamp) -> Vec<Option<RowKey>> {
    w.seen
        .lock()
        .unwrap()
        .scans
        .iter()
        .filter(|s| s.table.table == table && s.fetched_before == Some(pass))
        .map(|s| s.after.clone())
        .collect()
}

/// A notification worker on the world's notifications, store, target and gate.
fn worker(w: &World) -> Worker {
    let clock: Arc<dyn Clock> = Arc::new(w.clock.clone());
    Worker::new(WorkerDeps {
        stripe: Arc::new(w.stripe.clone()),
        source: Arc::new(w.notes.clone()),
        sink: Arc::new(w.notes.clone()),
        target: Arc::new(w.target.clone()),
        observers: Observers::new(PipelineId("p".into()), clock.clone(), vec![]),
        clock,
        platform: platform(),
        lease: None,
        stop: None,
        units: Some(w.units.clone()),
    })
}

async fn work(w: &World, worker: &mut Worker) -> WorkReport {
    let ctx = WorkContext {
        settings: &w.settings,
        halted: &w.halted,
        generations: &w.generations,
        wait: Duration::ZERO,
    };
    worker
        .work_once(Some(World::permit()), &ctx)
        .await
        .unwrap()
        .expect("a permit was given")
}

/// Runs one step of `bf` in a task, under this world's context.
fn spawn_step(
    w: &World,
    mut bf: Backfiller,
) -> tokio::task::JoinHandle<Result<Option<PassReport>, PortError>> {
    let (settings, halted, generations) =
        (w.settings.clone(), w.halted.clone(), w.generations.clone());
    tokio::spawn(async move {
        let ctx = PassContext {
            settings: &settings,
            halted: &halted,
            generations: &generations,
        };
        bf.step(Some(World::permit()), &ctx).await
    })
}

/// A `StripeApi` over a `FakeStripe` that answers `Invalid` to every retrieve of one ID.
struct RefusesOne {
    inner: FakeStripe,
    id: String,
}

#[async_trait]
impl StripeApi for RefusesOne {
    async fn account(&self) -> Result<AccountId, PortError> {
        self.inner.account().await
    }

    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        if req.id == self.id {
            return Err(PortError::new(PortErrorKind::Invalid, "no such object"));
        }
        self.inner.retrieve(req).await
    }

    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        self.inner.list(req).await
    }

    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        self.inner.events(req).await
    }
}

/// A `StripeApi` over a `FakeStripe` that answers every list of one type with an error.
struct RefusesList {
    inner: FakeStripe,
    kind: EntityType,
    error: PortErrorKind,
}

#[async_trait]
impl StripeApi for RefusesList {
    async fn account(&self) -> Result<AccountId, PortError> {
        self.inner.account().await
    }

    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        self.inner.retrieve(req).await
    }

    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        if req.kind == self.kind {
            return Err(PortError::new(self.error, "refused"));
        }
        self.inner.list(req).await
    }

    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        self.inner.events(req).await
    }
}

/// An invoice whose line items are not all embedded: they are listed per invoice.
fn invoice_paged(w: &World, id: &str) {
    w.stripe.put(
        &Scope::Platform,
        Invoice,
        json!({"id": id, "lines": {"data": [], "has_more": true}}),
    );
}

#[tokio::test]
async fn a_child_list_not_permitted_for_a_listed_leftover_is_the_child_types_error() {
    let w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoice(&w, "in_1", &["il_1"]);
    let stripe = Arc::new(RefusesList {
        inner: w.stripe.clone(),
        kind: InvoiceLineItem,
        error: PortErrorKind::NotPermitted,
    });
    let mut bf = w.backfiller_on(stripe);
    first_pass(&w, &mut bf).await;

    invoice_paged(&w, "in_1");
    w.stripe.hide_from_lists("in_1");
    for did in [Did::Started, Did::Listed] {
        assert_eq!(w.step(&mut bf).await.unwrap().did, did);
        w.clock.advance(S(1));
    }
    let report = w.step(&mut bf).await.unwrap();
    let kinds: Vec<(EntityType, PortErrorKind)> = report
        .type_errors
        .iter()
        .map(|(k, e)| (*k, e.kind))
        .collect();
    assert_eq!(kinds, [(InvoiceLineItem, PortErrorKind::NotPermitted)]);
    assert!(w.row(&line("il_1")).is_some());
    assert!(!deleted_any(&w));
}

#[tokio::test]
async fn a_child_list_refused_in_a_list_page_marks_no_child_row() {
    let w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoice(&w, "in_1", &["il_1a"]);
    invoice(&w, "in_2", &["il_2a", "il_2b"]);
    let stripe = Arc::new(RefusesList {
        inner: w.stripe.clone(),
        kind: InvoiceLineItem,
        error: PortErrorKind::Invalid,
    });
    let mut bf = w.backfiller_on(stripe);
    first_pass(&w, &mut bf).await;

    // `in_1`'s line items must be listed, and the list is refused; `il_2b` is gone.
    invoice_paged(&w, "in_1");
    invoice(&w, "in_2", &["il_2a"]);
    w.run(&mut bf, 20).await;

    for kept in ["il_1a", "il_2a", "il_2b"] {
        assert_eq!(w.row(&line(kept)).unwrap().deleted_at, None, "{kept}");
    }
    assert!(!deleted_any(&w));
    let records = w.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].key, key(Invoice, "in_1"));
    completed_both(&w, t(SWEEP)).await;
    children_unseen(&w, true).await;
}

#[tokio::test]
async fn a_live_entity_the_list_left_out_keeps_its_row_and_children() {
    let w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoice(&w, "in_1", &["il_1", "il_2"]);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    w.stripe.hide_from_lists("in_1");
    let reports = w.run(&mut bf, 20).await;
    assert!(dids(&reports).contains(&Did::Leftovers), "{reports:?}");

    for key in [key(Invoice, "in_1"), line("il_1"), line("il_2")] {
        let row = w.row(&key).expect("the row is kept");
        assert!(row.fetched_at > t(SWEEP), "{}: {}", key.id, row.fetched_at);
    }
    assert!(w.records().await.is_empty(), "nothing is handed over");
    assert!(!deleted_any(&w), "the target saw no delete op");
    let done = &w.state().await.done[&Invoice];
    assert_eq!(
        (done.reason, done.started_at),
        (PassReason::Sweep, t(SWEEP))
    );
    assert_eq!(done.leftovers, 1);
}

#[tokio::test]
async fn a_leftover_that_is_gone_is_handed_to_the_worker() {
    let w = World::new(&[Customer]).await;
    w.customers(2);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    w.stripe
        .delete(&Scope::Platform, Customer, "cus_000", false);
    w.run(&mut bf, 20).await;
    assert!(
        w.row(&cus(0)).unwrap().deleted_at.is_none(),
        "the pass marks nothing itself"
    );
    assert_eq!(retrieves(&w, Customer, "cus_000"), 1);
    let records = w.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].key, cus(0));
    assert!(!records[0].delete_seen);
    assert_eq!(w.state().await.done[&Customer].leftovers, 1);

    // The worker applies rule 4 with its recheck.
    let mut worker = worker(&w);
    w.clock.advance(w.settings.schedule.refetch_wait);
    let report = work(&w, &mut worker).await;
    assert_eq!(report.rechecks, 1);
    assert!(w.row(&cus(0)).is_some());
    w.clock.advance(w.settings.schedule.delete_recheck_after);
    let report = work(&w, &mut worker).await;
    assert_eq!(report.acked, 1);
    let row = w.row(&cus(0)).unwrap();
    assert_eq!(
        (row.deleted_at, row.delete_confirmed),
        (Some(w.now()), false)
    );
    assert!(w.row(&cus(1)).is_some());
}

#[tokio::test]
async fn a_row_with_a_confirmed_delete_is_not_a_leftover() {
    let w = World::build(&[Customer], true, |_| {}).await;
    w.customers(1);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    mark_row_deleted(&w, &cus(0), t(1500), true).await;
    w.stripe.delete(&Scope::Platform, Customer, "cus_000", true);
    w.run(&mut bf, 20).await;

    // Stage 4b D5: the scan leaves out a row with a confirmed delete, so the sweep neither
    // retrieves nor restamps it.
    let row = w.row(&cus(0)).unwrap();
    assert_eq!(
        (row.generation, row.fetched_at, row.deleted_at),
        (Generation(1), t(1500), Some(t(1500)))
    );
    assert!(row.delete_confirmed);
    assert_eq!(retrieves(&w, Customer, "cus_000"), 0);
    assert!(w.records().await.is_empty());
    assert_eq!(w.state().await.done[&Customer].leftovers, 0);
}

#[tokio::test]
async fn a_deleted_leftover_that_is_still_gone_is_restamped() {
    let w = World::build(&[Customer], true, |_| {}).await;
    w.customers(1);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    mark_row_deleted(&w, &cus(0), t(1500), false).await;
    w.stripe
        .delete(&Scope::Platform, Customer, "cus_000", false);
    w.run(&mut bf, 20).await;

    assert_eq!(retrieves(&w, Customer, "cus_000"), 1);
    let row = w.row(&cus(0)).unwrap();
    assert_eq!(
        (row.generation, row.fetched_at, row.deleted_at),
        (Generation(1), t(SWEEP), Some(t(1500)))
    );
    assert!(!row.delete_confirmed, "still provisional");
    assert!(w.records().await.is_empty(), "never handed to the worker");

    // It is no longer a leftover of this sweep: the same scan does not find it.
    let scan = LeftoverScan {
        table: TableRef::from(&w.settings.mappings[&Customer]),
        below_generation: Some(Generation(1)),
        fetched_before: Some(t(SWEEP)),
        after: None,
        limit: 100,
    };
    let page = w.target.scan_leftovers(&scan).await.unwrap();
    assert!(page.rows.is_empty(), "{page:?}");
}

#[tokio::test]
async fn a_deleted_leftover_that_is_live_again_is_revived() {
    let w = World::build(&[Customer], true, |_| {}).await;
    w.customers(1);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    mark_row_deleted(&w, &cus(0), t(1500), false).await;
    w.stripe.hide_from_lists("cus_000");
    w.run(&mut bf, 20).await;

    assert_eq!(retrieves(&w, Customer, "cus_000"), 1);
    let row = w.row(&cus(0)).unwrap();
    assert_eq!(row.deleted_at, None);
    assert!(row.fetched_at > t(SWEEP));
    assert!(w.records().await.is_empty());
}

#[tokio::test]
async fn a_provisionally_deleted_leftover_is_settled_by_its_retrieve() {
    let w = World::build(&[Customer], true, |_| {}).await;
    w.customers(3);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    for i in 0..3 {
        mark_row_deleted(&w, &cus(i), t(1500), false).await;
    }
    // Live again, gone with a stub, gone without one.
    w.stripe.hide_from_lists("cus_000");
    w.stripe.delete(&Scope::Platform, Customer, "cus_001", true);
    w.stripe
        .delete(&Scope::Platform, Customer, "cus_002", false);
    w.run(&mut bf, 20).await;

    for i in 0..3 {
        assert_eq!(retrieves(&w, Customer, &format!("cus_{i:03}")), 1, "{i}");
    }
    let restored = w.row(&cus(0)).unwrap();
    assert_eq!(restored.deleted_at, None);
    assert!(restored.fetched_at > t(SWEEP));
    let confirmed = w.row(&cus(1)).unwrap();
    assert_eq!(
        (confirmed.deleted_at, confirmed.delete_confirmed),
        (Some(t(1500)), true)
    );
    let restamped = w.row(&cus(2)).unwrap();
    assert_eq!(
        (restamped.deleted_at, restamped.delete_confirmed),
        (Some(t(1500)), false)
    );
    assert!(restamped.fetched_at >= t(SWEEP));
    assert!(w.records().await.is_empty(), "nothing is handed over");
    let done = &w.state().await.done[&Customer];
    assert_eq!((done.started_at, done.leftovers), (t(SWEEP), 3));
    assert!(!done.children_unseen);
}

#[tokio::test]
async fn a_confirmed_row_costs_a_pass_nothing() {
    let mut w = World::build(&[Customer], true, |_| {}).await;
    w.customers(2);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    mark_row_deleted(&w, &cus(0), t(1500), true).await;
    w.stripe.delete(&Scope::Platform, Customer, "cus_000", true);
    let before = w.row(&cus(0)).unwrap();
    let ops = ops_on(&w, &cus(0));
    // A new generation: every row is below it.
    w.generations.insert(Customer, Generation(2));
    w.run(&mut bf, 20).await;

    assert_eq!(retrieves(&w, Customer, "cus_000"), 0);
    assert_eq!(ops_on(&w, &cus(0)), ops, "no op for it");
    assert_eq!(w.row(&cus(0)).unwrap(), before);
    assert_eq!(w.row(&cus(1)).unwrap().generation, Generation(2));
    let state = w.state().await;
    assert!(state.passes.is_empty(), "the pass completed");
    let done = &state.done[&Customer];
    assert_eq!(
        (done.generation, done.reason, done.leftovers),
        (Generation(2), PassReason::Generation, 0)
    );
}

#[tokio::test]
async fn a_child_page_repeated_after_a_failed_save_marks_the_same_rows() {
    let w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoice(&w, "in_1", &["il_1a", "il_1b", "il_1c"]);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    invoice(&w, "in_1", &["il_1a"]);
    for did in [Did::Started, Did::Listed, Did::Leftovers] {
        assert_eq!(w.step(&mut bf).await.unwrap().did, did);
        w.clock.advance(S(1));
    }
    let gone = [line("il_1b"), line("il_1c")];

    // The line items' unit marks its rows, then its save fails.
    let (writes, events) = (w.writes.calls(), w.events().len());
    w.writes.fail_next(1, unavailable());
    assert_eq!(
        w.step(&mut bf).await.unwrap_err().kind,
        PortErrorKind::Unavailable
    );
    assert_eq!(
        w.writes.calls() - writes,
        1,
        "the save is its one datastore write"
    );
    // Marked at the time of the child page; fetched at the pass's start.
    let marked = gone.clone().map(|key| w.row(&key).unwrap());
    for row in &marked {
        assert_eq!(
            (row.deleted_at, row.fetched_at, row.delete_confirmed),
            (Some(t(SWEEP + 3)), t(SWEEP), false)
        );
    }
    let first: Vec<Event> = w.events()[events..].to_vec();
    assert_eq!(first.len(), 2, "{first:?}");
    assert!(first.iter().all(|e| matches!(
        e.kind,
        EventKind::EntityWritten {
            outcome: RowOutcome::Deleted,
            ..
        }
    )));

    // The repeat: the marked rows are no longer leftovers, so it gives them no op and
    // sends no event, and they stay as the first attempt marked them, its `deleted_at`
    // included.
    w.clock.advance(S(1));
    let (writes, events) = (w.writes.calls(), w.events().len());
    let ops = gone.clone().map(|key| ops_on(&w, &key));
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_written), (Did::Leftovers, 0));
    assert_eq!(
        w.writes.calls() - writes,
        1,
        "the save is its one datastore write"
    );
    assert_eq!(
        gone.clone().map(|key| ops_on(&w, &key)),
        ops,
        "no op for them"
    );
    let again = &w.events()[events..];
    assert!(
        !again
            .iter()
            .any(|e| matches!(e.kind, EventKind::EntityWritten { .. })),
        "{again:?}"
    );
    assert_eq!(gone.clone().map(|key| w.row(&key).unwrap()), marked);
    w.run(&mut bf, 20).await;

    assert_eq!(gone.map(|key| w.row(&key).unwrap()), marked);
    assert_eq!(w.row(&line("il_1a")).unwrap().deleted_at, None);
    completed_both(&w, t(SWEEP)).await;
    children_unseen(&w, false).await;
}

#[tokio::test]
async fn child_rows_whose_child_or_parent_is_gone_are_marked_deleted() {
    let w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoice(&w, "in_1", &["il_1a", "il_1b", "il_1c"]);
    invoice(&w, "in_2", &["il_2a", "il_2b"]);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    invoice(&w, "in_1", &["il_1a", "il_1c"]);
    w.stripe.delete(&Scope::Platform, Invoice, "in_2", true);
    w.run(&mut bf, 20).await;

    // Marked at the time of the child page (the fourth step), fetched at the pass's
    // start.
    for gone in ["il_1b", "il_2a", "il_2b"] {
        let row = w.row(&line(gone)).unwrap();
        assert_eq!(
            (row.deleted_at, row.fetched_at, row.delete_confirmed),
            (Some(t(SWEEP + 3)), t(SWEEP), false),
            "{gone}"
        );
    }
    for kept in ["il_1a", "il_1c"] {
        let row = w.row(&line(kept)).unwrap();
        assert!(row.fetched_at > t(SWEEP), "{kept}");
        assert_eq!(row.deleted_at, None, "{kept}");
    }
    // The deleted invoice itself goes through the worker.
    assert!(w.row(&key(Invoice, "in_2")).is_some());
    let records = w.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].key, key(Invoice, "in_2"));
    assert_eq!(w.state().await.done[&InvoiceLineItem].started_at, t(SWEEP));
}

#[tokio::test]
async fn a_parent_without_its_embedded_list_has_its_children_listed() {
    let w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoice(&w, "in_1", &["il_1", "il_2"]);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    // The invoice now comes without `lines`; its line items are only on their list.
    w.stripe
        .put(&Scope::Platform, Invoice, json!({"id": "in_1"}));
    for id in ["il_1", "il_2"] {
        w.stripe.put(
            &Scope::Platform,
            InvoiceLineItem,
            json!({"id": id, "invoice": "in_1"}),
        );
    }
    w.run(&mut bf, 20).await;

    for kept in ["il_1", "il_2"] {
        let row = w.row(&line(kept)).expect("kept");
        assert!(row.fetched_at > t(SWEEP), "{kept}: {}", row.fetched_at);
        assert_eq!(row.deleted_at, None, "{kept}");
    }
    assert!(!deleted_any(&w));
    assert!(
        w.stripe
            .requests()
            .contains(&"list invoice_line_item".to_string())
    );
    completed_both(&w, t(SWEEP)).await;
}

/// 150 invoices with one line item each: two list pages.
fn invoices(w: &World) {
    for i in 0..150 {
        invoice(w, &format!("in_{i:03}"), &[&format!("il_{i:03}")]);
    }
}

#[tokio::test]
async fn a_child_type_halted_during_the_pass_keeps_its_rows() {
    let mut w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoices(&w);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;
    let line_done = w.state().await.done[&InvoiceLineItem].clone();

    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    w.clock.advance(S(1));
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Listed);
    w.clock.advance(S(1));
    w.halted.insert(InvoiceLineItem);
    w.run(&mut bf, 20).await;

    for i in 0..150 {
        assert!(w.row(&line(&format!("il_{i:03}"))).is_some(), "il_{i:03}");
    }
    assert!(!deleted_any(&w));
    let state = w.state().await;
    assert_eq!(state.done[&InvoiceLineItem], line_done);
    let done = &state.done[&Invoice];
    assert_eq!(
        (done.reason, done.started_at),
        (PassReason::Sweep, t(SWEEP))
    );
}

#[tokio::test]
async fn a_child_mapping_change_during_the_pass_marks_nothing() {
    let mut w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoices(&w);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    w.clock.advance(S(1));
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Listed);
    w.clock.advance(S(1));
    w.generations.insert(InvoiceLineItem, Generation(2));
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!(report.did, Did::Started, "the pass restarts");
    w.clock.advance(S(1));
    w.run(&mut bf, 20).await;

    for i in 0..150 {
        let row = w.row(&line(&format!("il_{i:03}"))).expect("kept");
        assert_eq!(row.generation, Generation(2));
    }
    assert!(!deleted_any(&w));
    let done = &w.state().await.done[&InvoiceLineItem];
    assert_eq!(
        (done.generation, done.reason),
        (Generation(2), PassReason::Generation)
    );
}

#[tokio::test]
async fn a_row_the_worker_wrote_during_the_pass_is_not_a_leftover() {
    let w = World::new(&[Customer]).await;
    w.customers(2);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    w.stripe.hide_from_lists("cus_000");
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    w.clock.advance(S(3));
    let note = Notification {
        key: cus(0),
        source: Source::Webhook,
        observed_at: t(SWEEP),
        delete_seen: false,
    };
    w.notes.publish(&[note]).await.unwrap();
    let mut worker = worker(&w);
    assert_eq!(work(&w, &mut worker).await.acked, 1);
    assert_eq!(retrieves(&w, Customer, "cus_000"), 1);
    w.clock.advance(S(1));
    w.run(&mut bf, 20).await;

    assert_eq!(retrieves(&w, Customer, "cus_000"), 1, "only the worker's");
    let done = &w.state().await.done[&Customer];
    assert_eq!((done.started_at, done.leftovers), (t(SWEEP), 0));
}

#[tokio::test]
async fn a_leftover_scan_resumes_after_its_saved_key() {
    let w = World::new(&[Customer]).await;
    w.customers(250);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    for i in 0..250 {
        w.stripe.hide_from_lists(&format!("cus_{i:03}"));
    }
    for did in [Did::Started, Did::Listed, Did::Leftovers] {
        assert_eq!(w.step(&mut bf).await.unwrap().did, did);
        w.clock.advance(S(1));
    }
    // The second leftover unit writes its rows, then its save fails.
    w.writes.fail_next(1, unavailable());
    assert_eq!(
        w.step(&mut bf).await.unwrap_err().kind,
        PortErrorKind::Unavailable
    );
    w.clock.advance(S(1));
    w.run(&mut bf, 20).await;

    let first_last = Some(row_key(&cus(99)));
    assert_eq!(
        scans_after(&w, "customer", t(SWEEP)),
        [None, first_last.clone(), first_last]
    );
    for i in 0..250 {
        assert!(w.row(&cus(i)).unwrap().fetched_at > t(SWEEP), "cus_{i:03}");
    }
    // The rows of the unit whose save failed were written: the repeat no longer
    // finds them, so they are not counted.
    let done = &w.state().await.done[&Customer];
    assert_eq!((done.started_at, done.leftovers), (t(SWEEP), 150));
}

#[tokio::test]
async fn a_leftover_that_cannot_be_fetched_is_handed_to_the_worker() {
    let w = World::new(&[Customer]).await;
    w.customers(3);
    let stripe = Arc::new(RefusesOne {
        inner: w.stripe.clone(),
        id: "cus_001".into(),
    });
    let mut bf = w.backfiller_on(stripe);
    first_pass(&w, &mut bf).await;

    w.stripe.hide_from_lists("cus_001");
    let reports = w.run(&mut bf, 20).await;
    assert!(reports.iter().all(|r| r.type_errors.is_empty()));

    let records = w.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].key, cus(1));
    assert!(!records[0].delete_seen);
    assert!(w.row(&cus(1)).is_some());
    let state = w.state().await;
    assert!(state.passes.is_empty(), "the pass completed");
    assert_eq!(state.done[&Customer].started_at, t(SWEEP));
}

#[tokio::test]
async fn a_leftover_page_fetches_before_it_waits_for_the_gate() {
    let w = World::new(&[Customer]).await;
    w.customers(1);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    w.stripe.hide_from_lists("cus_000");
    for did in [Did::Started, Did::Listed] {
        assert_eq!(w.step(&mut bf).await.unwrap().did, did);
        w.clock.advance(S(1));
    }
    let unit = w.state().await.passes[&Customer].unit;
    let gate = w.units.clone().lock_owned().await;
    let task = spawn_step(&w, bf);
    settle().await;
    assert!(!task.is_finished());
    assert_eq!(
        retrieves(&w, Customer, "cus_000"),
        1,
        "fetched without the gate"
    );
    assert!(
        w.row(&cus(0)).unwrap().fetched_at < t(SWEEP),
        "nothing written"
    );
    assert_eq!(
        w.state().await.passes[&Customer].unit,
        unit,
        "nothing saved"
    );

    drop(gate);
    let report = task.await.unwrap().unwrap().unwrap();
    assert_eq!((report.did, report.rows_written), (Did::Leftovers, 1));
    assert!(w.row(&cus(0)).unwrap().fetched_at > t(SWEEP));
}

#[tokio::test]
async fn a_child_leftover_page_scans_under_the_gate() {
    let w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoice(&w, "in_1", &["il_1", "il_2"]);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    invoice(&w, "in_1", &["il_1"]);
    for did in [Did::Started, Did::Listed, Did::Leftovers] {
        assert_eq!(w.step(&mut bf).await.unwrap().did, did);
        w.clock.advance(S(1));
    }
    let gate = w.units.clone().lock_owned().await;
    let task = spawn_step(&w, bf);
    settle().await;
    assert!(!task.is_finished());
    assert!(
        scans_after(&w, "invoice_line_item", t(SWEEP)).is_empty(),
        "no scan without the gate"
    );
    assert!(w.row(&line("il_2")).is_some());

    drop(gate);
    let report = task.await.unwrap().unwrap().unwrap();
    assert_eq!((report.did, report.rows_written), (Did::Leftovers, 1));
    assert!(w.row(&line("il_2")).unwrap().deleted_at.is_some());
    assert!(w.row(&line("il_1")).unwrap().deleted_at.is_none());
}

/// Invoices whose `total` goes into a `BigInt` column: a non-number cannot be projected.
async fn totals_world() -> World {
    World::build(&[Invoice, InvoiceLineItem], true, |s| {
        s.mappings
            .get_mut(&Invoice)
            .unwrap()
            .columns
            .push(ColumnMap {
                path: "total".into(),
                column: "total".into(),
                ty: ColumnType::BigInt,
            });
    })
    .await
}

/// An invoice with its line items embedded and a `total`.
fn invoice_with_total(w: &World, id: &str, lines: &[&str], total: serde_json::Value) {
    let data: Vec<_> = lines
        .iter()
        .map(|line| json!({"id": line, "invoice": id}))
        .collect();
    w.stripe.put(
        &Scope::Platform,
        Invoice,
        json!({"id": id, "total": total, "lines": {"data": data, "has_more": false}}),
    );
}

/// The pass completed with `done` records for both types, started at `at`.
async fn completed_both(w: &World, at: Timestamp) {
    let state = w.state().await;
    assert!(state.passes.is_empty(), "the pass completed");
    for kind in [Invoice, InvoiceLineItem] {
        assert_eq!(state.done[&kind].started_at, at, "{kind:?}");
    }
}

/// The last pass of both types settled child leftovers (`false`) or did not (`true`).
async fn children_unseen(w: &World, unseen: bool) {
    let state = w.state().await;
    for kind in [Invoice, InvoiceLineItem] {
        assert_eq!(state.done[&kind].children_unseen, unseen, "{kind:?}");
    }
}

#[tokio::test]
async fn children_of_a_parent_that_could_not_be_projected_are_not_marked() {
    let w = totals_world().await;
    invoice_with_total(&w, "in_1", &["il_1a", "il_1b"], json!(5));
    invoice_with_total(&w, "in_2", &["il_2a", "il_2b"], json!(7));
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    invoice_with_total(&w, "in_1", &["il_1a", "il_1b"], json!("lots"));
    invoice_with_total(&w, "in_2", &["il_2a"], json!(7));
    w.run(&mut bf, 20).await;

    for kept in ["il_1a", "il_1b", "il_2a", "il_2b"] {
        assert_eq!(w.row(&line(kept)).unwrap().deleted_at, None, "{kept}");
    }
    assert!(!deleted_any(&w), "no child is marked deleted in this pass");
    let records = w.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].key, key(Invoice, "in_1"));
    completed_both(&w, t(SWEEP)).await;
    children_unseen(&w, true).await;

    // With the projection problem gone, the next sweep marks the line item gone from its
    // invoice deleted.
    invoice_with_total(&w, "in_1", &["il_1a", "il_1b"], json!(5));
    let next = SWEEP + 86_400;
    w.advance_to(t(next));
    w.run(&mut bf, 20).await;
    let row = w.row(&line("il_2b")).unwrap();
    assert_eq!(
        (row.deleted_at, row.fetched_at, row.delete_confirmed),
        (Some(t(next + 3)), t(next), false)
    );
    for kept in ["il_1a", "il_1b", "il_2a"] {
        assert!(w.row(&line(kept)).is_some(), "{kept}");
    }
    completed_both(&w, t(next)).await;
    children_unseen(&w, false).await;
}

#[tokio::test]
async fn a_deleted_leftover_live_again_that_cannot_be_projected_is_handed_to_the_worker() {
    let w = totals_world().await;
    invoice_with_total(&w, "in_1", &["il_1a"], json!(5));
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    let in_1 = key(Invoice, "in_1");
    mark_row_deleted(&w, &in_1, t(1500), false).await;
    let before = w.row(&in_1).unwrap();
    invoice_with_total(&w, "in_1", &["il_1a"], json!("lots"));
    w.stripe.hide_from_lists("in_1");
    w.run(&mut bf, 20).await;

    // D16: it cannot be written, so the worker parks it, deleted or not.
    assert_eq!(retrieves(&w, Invoice, "in_1"), 1);
    assert_eq!(w.row(&in_1).unwrap(), before, "the row is unchanged");
    let records = w.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].key, in_1);
    assert!(!deleted_any(&w));
    completed_both(&w, t(SWEEP)).await;
    children_unseen(&w, true).await;
}

#[tokio::test]
async fn children_of_a_parent_that_could_not_be_retrieved_are_not_marked() {
    let w = World::new(&[Invoice, InvoiceLineItem]).await;
    invoice(&w, "in_1", &["il_1a", "il_1b"]);
    let stripe = Arc::new(RefusesOne {
        inner: w.stripe.clone(),
        id: "in_1".into(),
    });
    let mut bf = w.backfiller_on(stripe);
    first_pass(&w, &mut bf).await;

    w.stripe.hide_from_lists("in_1");
    w.run(&mut bf, 20).await;

    for kept in ["il_1a", "il_1b"] {
        assert_eq!(w.row(&line(kept)).unwrap().deleted_at, None, "{kept}");
    }
    assert!(!deleted_any(&w));
    let records = w.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].key, key(Invoice, "in_1"));
    completed_both(&w, t(SWEEP)).await;
}

#[tokio::test]
async fn a_repeated_unit_keeps_the_children_of_a_parent_that_could_not_be_retrieved() {
    let w = World::build(&[Invoice, InvoiceLineItem], true, |_| {}).await;
    invoice(&w, "in_1", &["il_1a", "il_1b"]);
    let stripe = Arc::new(RefusesOne {
        inner: w.stripe.clone(),
        id: "in_1".into(),
    });
    let mut bf = w.backfiller_on(stripe);
    first_pass(&w, &mut bf).await;

    mark_row_deleted(&w, &key(Invoice, "in_1"), t(1500), false).await;
    w.stripe.hide_from_lists("in_1");
    for did in [Did::Started, Did::Listed] {
        assert_eq!(w.step(&mut bf).await.unwrap().did, did);
        w.clock.advance(S(1));
    }
    // The invoice table's unit cannot retrieve the provisionally deleted `in_1`: it
    // leaves it as it is and sets `children_unseen`; then its save fails.
    w.writes.fail_next(1, unavailable());
    assert_eq!(
        w.step(&mut bf).await.unwrap_err().kind,
        PortErrorKind::Unavailable
    );
    w.clock.advance(S(1));
    w.run(&mut bf, 20).await;

    for kept in ["il_1a", "il_1b"] {
        assert_eq!(w.row(&line(kept)).unwrap().deleted_at, None, "{kept}");
    }
    assert!(!deleted_any(&w));
    let parent = w.row(&key(Invoice, "in_1")).unwrap();
    assert_eq!(
        (parent.deleted_at, parent.fetched_at),
        (Some(t(1500)), t(1500)),
        "left as it is"
    );
    assert!(w.records().await.is_empty(), "never handed to the worker");
    completed_both(&w, t(SWEEP)).await;
    children_unseen(&w, true).await;
}

#[tokio::test]
async fn a_revived_leftover_whose_save_fails_stays_live() {
    let w = World::build(&[Customer], true, |_| {}).await;
    w.customers(1);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    mark_row_deleted(&w, &cus(0), t(1500), false).await;
    w.stripe.hide_from_lists("cus_000");
    for did in [Did::Started, Did::Listed] {
        assert_eq!(w.step(&mut bf).await.unwrap().did, did);
        w.clock.advance(S(1));
    }
    // The unit's one datastore write: the save.
    w.fail_write_after(0);
    assert_eq!(
        w.step(&mut bf).await.unwrap_err().kind,
        PortErrorKind::Unavailable
    );
    w.clock.advance(S(1));
    w.run(&mut bf, 20).await;

    let row = w.row(&cus(0)).unwrap();
    assert_eq!(row.deleted_at, None);
    assert!(row.fetched_at > t(SWEEP));
    assert_eq!(w.state().await.done[&Customer].started_at, t(SWEEP));
}

#[tokio::test]
async fn a_child_row_marked_by_a_long_pass_is_not_removed_before_its_period() {
    const HOUR: u64 = 3600;
    let w = World::build(&[Invoice, InvoiceLineItem], true, |s| {
        s.schedule.remove_deleted_rows_after = Some(S(HOUR));
    })
    .await;
    invoice(&w, "in_1", &["il_1a", "il_1b"]);
    let mut bf = w.backfiller();
    first_pass(&w, &mut bf).await;

    invoice(&w, "in_1", &["il_1a"]);
    // The removal falls due first; the sweep starts a second later.
    for did in [Did::Removed, Did::Started, Did::Listed, Did::Leftovers] {
        assert_eq!(w.step(&mut bf).await.unwrap().did, did);
        w.clock.advance(S(1));
    }
    let start = t(SWEEP + 1);
    assert_eq!(w.state().await.passes[&Invoice].started_at, start);
    // The pass started two hours before its child page: the removal falls due first.
    w.clock.advance(S(2 * HOUR));
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Removed);
    w.clock.advance(S(1));
    let page = w.now();
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_written), (Did::Leftovers, 1));
    let marked = w.row(&line("il_1b")).unwrap();
    assert_eq!(
        (
            marked.deleted_at,
            marked.fetched_at,
            marked.delete_confirmed
        ),
        (Some(page), start, false),
        "deleted at the time of the child page, fetched at the pass's start"
    );

    // The next removal, an hour after the last: the row has been deleted for less than
    // the period, so it stays.
    w.clock.advance(S(HOUR - 1));
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 0));
    assert_eq!(w.row(&line("il_1b")).unwrap(), marked);
    assert!(w.row(&line("il_1a")).is_some());
}
