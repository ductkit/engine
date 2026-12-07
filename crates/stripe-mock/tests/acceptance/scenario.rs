//! The faulty run the consumers face, and the driver that steps it.
//!
//! Everything runs on the virtual clock from a fixed seed, and the test drives the consumers
//! itself (step the mock, then let each drain its webhooks and poll), one request at a time:
//! so the mock draws the same faults for the same requests, and two runs end with the same
//! counts. The one real-time fault, the rate limit, is a storm forced just before a
//! consumer's first request, shorter than the `Retry-After` the client waits: it refuses
//! exactly that request, once, in every run.

use std::time::Duration;

use ductkit_stripe_mock::{
    ApiVersion, Config, CustomerChange, DestinationConfig, Distribution, FaultKind, Flow,
    InvoiceOutcome, LateTail, MockStripe, ObjectKey, ObjectType, PayloadFormat, Rates, SimTime,
    StaleRead, TruthState, thin_event_types,
};

use crate::careful::Careful;
use crate::client::{Client, Scope};
use crate::hooks::{Hooks, SECRET, fails_first};
use crate::naive::Naive;

pub const SEED: u64 = 7;
const SEC: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
/// The consumers' tick: they act once per ten simulated minutes.
const TICK: Duration = Duration::from_secs(600);
/// Six simulated hours.
const TICKS: usize = 36;
/// The tick before which the resurrections are scripted.
const SCRIPT_AT: usize = 18;
/// How many platform customers the script updates and then deletes.
const SCRIPTED: usize = 6;
/// The storm forced before a consumer's first request: shorter than the `Retry-After: 1`
/// the client then waits, so its retry always passes and the storm refuses exactly one
/// request; long enough that the request always arrives inside it.
const STORM: Duration = Duration::from_millis(800);

/// What a run varies.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub version: ApiVersion,
    pub silent_changes: bool,
    pub stale_reads: bool,
    /// Whether the naive consumer runs too.
    pub naive: bool,
}

/// A finished run: settled, every consumer caught up with what settle delivered.
pub struct Run {
    pub m: MockStripe,
    pub client: Client,
    pub scopes: Vec<Scope>,
    pub naive: Option<Naive>,
    pub careful: Careful,
    /// The simulated time the backfills ran at: the clock's start.
    pub start: SimTime,
    /// The platform customers updated with a failing event, then deleted.
    pub scripted: Vec<ObjectKey>,
    /// The invoice changed (silently, with silent changes on) after the careful consumer's
    /// last hint about it.
    pub silent: ObjectKey,
}

/// The generator's hourly rates per scope: every flow, deletes included.
fn rates() -> Rates {
    Rates {
        create_customer: 6.0,
        update_customer: 4.0,
        delete_customer: 0.8,
        create_product: 1.5,
        update_product: 0.8,
        archive_product: 0.4,
        delete_product: 0.4,
        create_price: 2.0,
        update_price: 0.8,
        archive_price: 0.4,
        start_subscription: 2.0,
        cancel_subscription: 1.0,
        update_subscription: 0.8,
        one_off_invoice: 1.5,
        update_invoice: 0.8,
        create_invoice_item: 1.0,
        delete_invoice_item: 0.4,
        one_off_payment: 2.0,
        refund: 0.8,
        detach_payment_method: 0.4,
        checkout: 1.0,
        ..Rates::default()
    }
}

fn destination(name: &str, url: String, payload: PayloadFormat) -> DestinationConfig {
    let thin = payload == PayloadFormat::Thin;
    DestinationConfig {
        name: name.to_string(),
        url,
        payload,
        enabled_events: if thin {
            thin_event_types()
        } else {
            vec!["*".to_string()]
        },
        secret: SECRET.to_string(),
        api_version: None,
        connect: !thin,
        events_from: if thin {
            vec!["@self".to_string(), "@accounts".to_string()]
        } else {
            Vec::new()
        },
    }
}

/// The config: the platform and two connected accounts, a day of history, the rates, and
/// every listed fault but `timeout` (it holds a response for seconds of real time).
pub fn config(o: Options) -> Config {
    let mut c = Config::new(SEED, o.version);
    c.silent_changes = o.silent_changes;
    c.accounts.initial = 2;
    c.history.duration = Duration::from_secs(86_400);
    c.rates = rates();
    c.events.visibility_lag = Some(Distribution::Lognormal {
        median_ms: 200,
        p99_ms: 5_000,
        max_ms: 10_000,
    });
    c.events.late_tail = Some(LateTail {
        probability: 0.05,
        min: 30 * SEC,
        max: 10 * MINUTE,
    });
    c.events.same_second_shuffle = true;
    c.webhooks.retry_schedule = vec![30 * MINUTE];
    c.webhooks.faults.duplicate_probability = 0.05;
    c.webhooks.faults.reorder_window = 5 * SEC;
    if o.stale_reads {
        c.api.faults.stale_read = StaleRead {
            probability: 0.2,
            max_lag: 10 * MINUTE,
        };
    }
    c.api.faults.pagination_writes = 0.2;
    c.api.faults.errors.p500 = 0.01;
    c
}

/// Runs the scenario: backfill, six simulated hours in ten-minute ticks with the scripted
/// resurrections in the middle and a scripted silent change at the end, then `settle` and
/// a last tick for what it delivered.
pub async fn run(o: Options) -> Run {
    let naive_hooks = if o.naive {
        Some(Hooks::start(true).await)
    } else {
        None
    };
    let careful_hooks = Hooks::start(true).await;
    let mut c = config(o);
    if let Some(h) = &naive_hooks {
        c.destinations
            .push(destination("snapshot", h.url(), PayloadFormat::Snapshot));
    }
    c.destinations.push(destination(
        "thin",
        careful_hooks.url(),
        PayloadFormat::Thin,
    ));
    let m = MockStripe::start(c).await.expect("the mock starts");
    let client = Client::new(&m);
    let scopes = Scope::all(&m);
    let platform = m.platform();
    let start = m.now();
    let mut naive = naive_hooks.map(Naive::new);
    let mut careful = Careful::new(careful_hooks);

    if let Some(n) = &mut naive {
        m.force_rate_limit(STORM);
        n.backfill(&client, &scopes).await;
    }
    m.force_rate_limit(STORM);
    careful.backfill(&client, &scopes).await;

    let mut scripted = Vec::new();
    for tick in 0..TICKS {
        if tick == SCRIPT_AT {
            scripted = script_resurrections(&m, o.version).await;
        }
        m.step(TICK).await.expect("the clock steps");
        if let Some(n) = &mut naive {
            n.tick(&client, &scopes, &platform).await;
        }
        careful.tick(&client).await;
    }
    let silent = script_silent_lag(&m).await;
    if let Some(n) = &mut naive {
        n.tick(&client, &scopes, &platform).await;
    }
    careful.tick(&client).await;

    m.settle().await.expect("the mock settles");
    let report = m.last_settle().expect("settle ran");
    assert_eq!(
        report.abandoned, 0,
        "settle gave deliveries up: the endpoints must be alive and accept a retry"
    );
    if let Some(n) = &mut naive {
        n.tick(&client, &scopes, &platform).await;
    }
    careful.tick(&client).await;
    let storms = m
        .fault_log()
        .iter()
        .filter(|r| r.kind == FaultKind::RateLimit)
        .count();
    assert_eq!(storms, 1 + usize::from(o.naive), "one 429 per storm");
    Run {
        m,
        client,
        scopes,
        naive,
        careful,
        start,
        scripted,
        silent,
    }
}

/// The snapshot event the last write to `id` emitted of type `ty`.
fn last_event(m: &MockStripe, id: &str, ty: &str) -> String {
    m.event_timeline()
        .into_iter()
        .rev()
        .find(|e| e.ty == ty && e.object.as_ref().is_some_and(|k| k.id == id))
        .unwrap_or_else(|| panic!("no {ty} for {id}"))
        .id
}

/// Updates `SCRIPTED` live platform customers until each one's latest `customer.updated`
/// is an event the endpoint fails first, then deletes them a minute later. The failed
/// update is retried 30 minutes after its first attempt, long after the delete was
/// delivered: a consumer that applies event bodies puts the customer back. Random activity
/// almost never puts an update and a delete this close; choosing the events makes the pair
/// independent of the seed. Returns the customers.
async fn script_resurrections(m: &MockStripe, v: ApiVersion) -> Vec<ObjectKey> {
    let platform = m.platform();
    let keys: Vec<ObjectKey> = m
        .state(v)
        .into_iter()
        .filter(|(k, s)| {
            k.scope == platform && k.ty == ObjectType::Customer && matches!(s, TruthState::Live(_))
        })
        .map(|(k, _)| k)
        .take(SCRIPTED)
        .collect();
    assert_eq!(keys.len(), SCRIPTED, "not enough live platform customers");
    for k in &keys {
        let failing = (0..40).any(|i| {
            let change = CustomerChange {
                name: Some(Some(format!("Scripted {i}"))),
                ..CustomerChange::default()
            };
            m.run(
                &platform,
                Flow::UpdateCustomer {
                    id: k.id.clone(),
                    change,
                },
            )
            .expect("the update runs");
            fails_first(&last_event(m, &k.id, "customer.updated"))
        });
        assert!(failing, "no failing customer.updated for {} in 40", k.id);
    }
    m.step(MINUTE).await.expect("the clock steps");
    for k in &keys {
        m.run(&platform, Flow::DeleteCustomer { id: k.id.clone() })
            .expect("the delete runs");
    }
    // A delete whose own first attempt fails is retried after the update's retry, and
    // removes the customer again: at least one must go through at once.
    assert!(
        keys.iter()
            .any(|k| !fails_first(&last_event(m, &k.id, "customer.deleted"))),
        "every scripted delete fails its first attempt"
    );
    keys
}

/// A paid one-off invoice whose thin events all reach the careful consumer at their first
/// attempt within a second, so that it fetches the invoice before its
/// `webhooks_delivered_at` is set, five seconds later: silently, unless silent changes are
/// off. So the run ends with one known change after the consumer's last hint for the
/// object. Reordering and duplicates are paused for these deliveries (a later attempt would
/// be one more hint), and the invoice is made again until no thin event of it is one the
/// endpoint fails first. Returns the invoice. The caller lets the consumers tick next.
async fn script_silent_lag(m: &MockStripe) -> ObjectKey {
    let platform = m.platform();
    let created = |flow: Flow, ty: ObjectType| -> ObjectKey {
        m.run(&platform, flow)
            .expect("the flow runs")
            .created
            .into_iter()
            .find(|k| k.ty == ty)
            .unwrap_or_else(|| panic!("no {ty:?} created"))
    };
    let customer = created(
        Flow::CreateCustomer {
            email: Some("silent@example.com".to_string()),
            name: Some("Silent".to_string()),
        },
        ObjectType::Customer,
    )
    .id;
    let product = created(
        Flow::CreateProduct {
            name: "Silent".to_string(),
        },
        ObjectType::Product,
    )
    .id;
    let price = created(
        Flow::CreatePrice {
            product,
            unit_amount: 1_500,
            currency: "usd".to_string(),
            recurring: None,
        },
        ObjectType::Price,
    )
    .id;
    let mut saved = None;
    m.update_faults(|f| {
        saved = Some(f.clone());
        f.webhooks.reorder_window = Duration::ZERO;
        f.webhooks.duplicate_probability = 0.0;
    })
    .expect("valid fault settings");
    let saved = saved.expect("the settings were read");
    let invoice = (0..400)
        .map(|_| {
            created(
                Flow::OneOffInvoice {
                    customer: customer.clone(),
                    lines: vec![(price.clone(), 1)],
                    outcome: Some(InvoiceOutcome::Paid),
                },
                ObjectType::Invoice,
            )
        })
        .find(|key| {
            m.event_timeline()
                .iter()
                .filter(|e| e.object.as_ref() == Some(key))
                .filter_map(|e| e.thin_id.as_deref())
                .all(|id| !fails_first(id))
        })
        .expect("an invoice none of whose thin events fails first, in 400");
    m.step(SEC).await.expect("the clock steps");
    m.update_faults(|f| *f = saved)
        .expect("valid fault settings");
    invoice
}
