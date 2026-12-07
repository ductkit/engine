//! The faulty run the consumers face, and the driver that steps it.
//!
//! Everything runs on the virtual clock from a fixed seed, and the test drives the consumers
//! itself (step the mock, then let each drain its webhooks and poll), one request at a time:
//! so the mock draws the same faults for the same requests, and two runs end with the same
//! counts. The one real-time fault, the rate limit, would break that: how many requests a
//! storm refuses depends on how fast the machine is, and every refused request takes a
//! fault ticket, shifting the draws of the scope's later requests. So the run forces its
//! storm last, when every request that matters has been made, as a storm that never ends,
//! and sends exactly one request into it (`rate_limit_last`): one 429, whatever the
//! machine's speed, and no real-time sleep.

use std::time::Duration;

use ductkit_stripe_mock::{
    ApiVersion, Config, CustomerChange, DestinationConfig, Distribution, FaultKind, Flow, Interval,
    InvoiceOutcome, LateTail, MockStripe, ObjectKey, ObjectType, PayloadFormat, Rates, Recurring,
    SimTime, StaleRead, TruthState, thin_event_types,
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
/// The daily subscription scripted at the start renews this far into the run: in its last
/// hour, so its renewal is still a draft when the run settles (settle freezes the
/// collection an hour later), and early enough that a first-failing hint of the draft is
/// retried (30 minutes later) before the run's last tick.
const RENEWS_INTO_RUN: Duration = Duration::from_secs(5 * 3600 + 300);
/// The first tick before which the scripted draft's customer may be renamed: inside the
/// draft hour. It is renamed at the first such tick at which the careful consumer holds the
/// draft (its own hint may come later than the renewal), or after the last tick.
const RENAME_AT: usize = 34;

/// What a run varies.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub version: ApiVersion,
    pub silent_changes: bool,
    pub stale_reads: bool,
    /// Whether the naive consumer runs too.
    pub naive: bool,
    /// Whether the careful consumer re-lists everything after settle (its rule 5).
    pub relist: bool,
}

/// A finished run: settled, every consumer caught up with what settle delivered.
pub struct Run {
    pub m: MockStripe,
    pub client: Client,
    pub scopes: Vec<Scope>,
    pub naive: Option<Naive>,
    pub careful: Careful,
    /// The careful consumer's copy after settle and its last tick, before any re-list.
    pub before_relist: crate::compare::Target,
    /// The careful consumer's `last_read` then.
    pub read_before_relist: std::collections::BTreeMap<ObjectKey, String>,
    /// Whether it re-listed.
    pub careful_relisted: bool,
    /// The simulated time the backfills ran at: the clock's start.
    pub start: SimTime,
    /// The platform customers updated with a failing event, then deleted.
    pub scripted: Vec<ObjectKey>,
    /// The invoice changed (silently, with silent changes on) after the careful consumer's
    /// last hint about it.
    pub silent: ObjectKey,
    /// The scripted renewal draft whose customer was renamed during its draft hour: its body
    /// changed with no invoice event (it shows its customer's current name and email).
    pub renamed_draft: ObjectKey,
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

/// Runs the scenario: a scripted daily subscription, backfill, a pause with the world frozen
/// (so the subscription renews in the run's last hour), six simulated hours in ten-minute
/// ticks with the scripted resurrections in the middle, a rename of the renewal draft's
/// customer during its draft hour and a scripted silent change at the end, then `settle`
/// and a last tick for what it delivered.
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
    let mut careful = Careful::new(careful_hooks, platform.clone());

    let (draft_customer, draft_subscription) = script_daily_subscription(&m);
    if let Some(n) = &mut naive {
        n.backfill(&client, &scopes).await;
    }
    careful.backfill(&client, &scopes).await;
    pause_until_renewal(&m, &draft_subscription).await;

    let mut scripted = Vec::new();
    let mut renamed_draft = None;
    for tick in 0..TICKS {
        if tick == SCRIPT_AT {
            scripted = script_resurrections(&m, o.version).await;
        }
        if tick >= RENAME_AT && renamed_draft.is_none() {
            renamed_draft = script_draft_rename(&m, &careful, &draft_customer, &draft_subscription);
        }
        m.step(TICK).await.expect("the clock steps");
        if let Some(n) = &mut naive {
            n.tick(&client, &scopes, &platform, m.now()).await;
        }
        careful.tick(&client).await;
    }
    if renamed_draft.is_none() {
        renamed_draft = script_draft_rename(&m, &careful, &draft_customer, &draft_subscription);
    }
    let silent = script_silent_lag(&m).await;
    if let Some(n) = &mut naive {
        n.tick(&client, &scopes, &platform, m.now()).await;
    }
    careful.tick(&client).await;

    m.settle().await.expect("the mock settles");
    let report = m.last_settle().expect("settle ran");
    assert_eq!(
        report.abandoned, 0,
        "settle gave deliveries up: the endpoints must be alive and accept a retry"
    );
    if let Some(n) = &mut naive {
        n.tick(&client, &scopes, &platform, m.now()).await;
    }
    careful.tick(&client).await;
    let before_relist = careful.target.clone();
    let read_before_relist = careful.last_read.clone();
    if o.relist {
        careful.relist(&client, &scopes).await;
    }
    rate_limit_last(&m, &client).await;
    Run {
        m,
        client,
        scopes,
        naive,
        careful,
        before_relist,
        read_before_relist,
        careful_relisted: o.relist,
        start,
        scripted,
        silent,
        renamed_draft: renamed_draft
            .expect("the careful consumer held the scripted draft before the run's end"),
    }
}

/// A platform customer with a daily subscription, started at the run's start. Returns the
/// customer and the subscription.
fn script_daily_subscription(m: &MockStripe) -> (String, String) {
    let platform = m.platform();
    let created = |flow: Flow, ty: ObjectType| -> String {
        m.run(&platform, flow)
            .expect("the flow runs")
            .created
            .into_iter()
            .find(|k| k.ty == ty)
            .unwrap_or_else(|| panic!("no {ty:?} created"))
            .id
    };
    let customer = created(
        Flow::CreateCustomer {
            email: Some("draft@example.com".to_string()),
            name: Some("Draft".to_string()),
        },
        ObjectType::Customer,
    );
    let product = created(
        Flow::CreateProduct {
            name: "Daily".to_string(),
        },
        ObjectType::Product,
    );
    let price = created(
        Flow::CreatePrice {
            product,
            unit_amount: 700,
            currency: "usd".to_string(),
            recurring: Some(Recurring {
                interval: Interval::Day,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    );
    let subscription = created(
        Flow::StartSubscription {
            customer: customer.clone(),
            items: vec![(price, 1)],
            fail: Some(false),
        },
        ObjectType::Subscription,
    );
    (customer, subscription)
}

/// Moves the clock on with the world frozen (settled, then stepped, which keeps the
/// generator off and scheduled work frozen; then resumed), so the daily subscription renews
/// `RENEWS_INTO_RUN` after the run continues. Deliveries go on meanwhile. The settle itself
/// moves the clock some minutes, so the step is measured from the period's end.
async fn pause_until_renewal(m: &MockStripe, subscription: &str) {
    m.settle().await.expect("the mock settles");
    let key = ObjectKey {
        scope: m.platform(),
        ty: ObjectType::Subscription,
        id: subscription.to_string(),
    };
    let Some(TruthState::Live(sub)) = m.object(ApiVersion::Endive, &key) else {
        panic!("the scripted subscription is live");
    };
    let end = sub["items"]["data"][0]["current_period_end"]
        .as_i64()
        .expect("a period end");
    let wait = end - m.now().unix_seconds() - RENEWS_INTO_RUN.as_secs() as i64;
    m.step(Duration::from_secs(
        wait.try_into().expect("the renewal is ahead"),
    ))
    .await
    .expect("the clock steps");
    m.resume().await.expect("the mock resumes");
}

/// Renames the customer of the scripted daily subscription while its renewal is a draft,
/// if the careful consumer holds that draft. Returns the draft if it renamed.
fn script_draft_rename(
    m: &MockStripe,
    careful: &Careful,
    customer: &str,
    subscription: &str,
) -> Option<ObjectKey> {
    let draft = m
        .state(ApiVersion::Endive)
        .into_iter()
        .find(|(k, s)| {
            k.ty == ObjectType::Invoice
                && matches!(s, TruthState::Live(x)
                    if x["status"] == "draft"
                        && x["parent"]["subscription_details"]["subscription"] == subscription)
        })
        .map(|(k, _)| k)
        .expect("the scripted subscription's renewal is a draft");
    if !careful.target.contains_key(&draft) {
        return None;
    }
    m.run(
        &m.platform(),
        Flow::UpdateCustomer {
            id: customer.to_string(),
            change: CustomerChange {
                name: Some(Some("Draft Renamed".to_string())),
                email: Some(Some("renamed@example.com".to_string())),
                ..CustomerChange::default()
            },
        },
    )
    .expect("the customer is renamed");
    Some(draft)
}

/// Forces a storm that never ends and sends one request into it: a 429 with
/// `Retry-After: 1` and `Stripe-Should-Retry: true`, logged once. After it every request
/// is refused, so it comes after the run's last request. (The client's wait on a 429 is
/// shown by `hazards::the_client_waits_out_a_rate_limit`.)
async fn rate_limit_last(m: &MockStripe, client: &Client) {
    m.force_rate_limit(Duration::MAX);
    let r = client.get_once("/v1/customers?limit=1", None).await;
    assert_eq!(r.status, 429, "{}", r.body);
    assert_eq!(r.retry_after.as_deref(), Some("1"));
    assert!(r.should_retry);
    let storms = m
        .fault_log()
        .iter()
        .filter(|r| r.kind == FaultKind::RateLimit)
        .count();
    assert_eq!(storms, 1, "one 429, the last request's");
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
/// object. Reordering and duplicates are paused for these deliveries and its price's (a
/// later attempt would be one more hint), and the price and the invoice are each made again
/// until no thin event of it is one the endpoint fails first. Returns the invoice. The caller lets the consumers tick next.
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
    let mut saved = None;
    m.update_faults(|f| {
        saved = Some(f.clone());
        f.webhooks.reorder_window = Duration::ZERO;
        f.webhooks.duplicate_probability = 0.0;
    })
    .expect("valid fault settings");
    let saved = saved.expect("the settings were read");
    let no_thin_event_fails_first = |key: &ObjectKey| {
        m.event_timeline()
            .iter()
            .filter(|e| e.object.as_ref() == Some(key))
            .filter_map(|e| e.thin_id.as_deref())
            .all(|id| !fails_first(id))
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
    // The invoice embeds its price (acacia's lines): a later hint for the price would make
    // the consumer fetch the invoice again, after the silent change. So the price's events
    // are delivered with the invoice's, at once.
    let price = (0..400)
        .map(|_| {
            created(
                Flow::CreatePrice {
                    product: product.clone(),
                    unit_amount: 1_500,
                    currency: "usd".to_string(),
                    recurring: None,
                },
                ObjectType::Price,
            )
        })
        .find(|key| no_thin_event_fails_first(key))
        .expect("a price none of whose thin events fails first, in 400")
        .id;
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
        .find(|key| no_thin_event_fails_first(key))
        .expect("an invoice none of whose thin events fails first, in 400");
    m.step(SEC).await.expect("the clock steps");
    m.update_faults(|f| *f = saved)
        .expect("valid fault settings");
    invoice
}
