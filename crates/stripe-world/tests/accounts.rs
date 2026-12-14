//! Connect as scopes (spec 5.2, 8.5): each connected account is a scope with its own
//! objects, events, generator and tasks; its account object lives in the platform's scope,
//! announced by the `account.application.*` event of its own scope; a disconnect drops its
//! generator and tasks and keeps its objects.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::schema_fields;
use ductkit_stripe_schema::validator::validate_schema;
use ductkit_stripe_world::testing::{Account, pending_tasks, state, streams};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, Announced, ChangeKind, ExpandTree, Flow, FlowError, Found,
    HistoryConfig, Interval, ObjectKey, ObjectType, Origin, Presence, Rates, Recurring, SimTime,
    Subject, World, WorldConfig, field_presence, render, render_application,
    render_platform_account,
};
use serde_json::{Value, json};

const START: SimTime = SimTime(1_767_225_600_000);
const DAY: Duration = Duration::from_secs(24 * 3600);

fn platform() -> AccountId {
    AccountId::parse("acct_1234567890abcdef").unwrap()
}

fn accounts(initial: u32, connect_rate: f64, disconnect_rate: f64) -> AccountsConfig {
    AccountsConfig {
        platform_account: platform(),
        initial,
        connect_rate,
        disconnect_rate,
    }
}

fn config(accounts: AccountsConfig, rates: Rates) -> WorldConfig {
    WorldConfig {
        seed: 7,
        start: START,
        silent_changes: true,
        accounts,
        nested_list_page_size: 10,
        rates,
        history: None,
    }
}

fn world() -> World {
    World::new(config(accounts(0, 0.0, 0.0), Rates::default()))
}

/// Customers, products and prices in every scope.
fn busy_rates() -> Rates {
    Rates {
        create_customer: 10.0,
        update_customer: 4.0,
        create_product: 2.0,
        create_price: 3.0,
        ..Rates::default()
    }
}

/// The ID of the object of type `ty` that `flow`, run in `scope`, created.
fn created(w: &mut World, scope: &AccountId, flow: Flow, ty: ObjectType) -> String {
    let run = w.run(scope, flow).expect("the flow runs");
    run.created
        .into_iter()
        .find(|k| k.ty == ty)
        .expect("the flow created the object")
        .id
}

/// A paid monthly subscription in `scope`, started now; its ID.
fn subscription(w: &mut World, scope: &AccountId) -> String {
    let product = created(
        w,
        scope,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    let price = created(
        w,
        scope,
        Flow::CreatePrice {
            product,
            unit_amount: 1000,
            currency: "usd".into(),
            recurring: Some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    );
    let customer = created(
        w,
        scope,
        Flow::CreateCustomer {
            email: None,
            name: Some("Sub".into()),
        },
        ObjectType::Customer,
    );
    created(
        w,
        scope,
        Flow::StartSubscription {
            customer,
            items: vec![(price, 1)],
            fail: Some(false),
        },
        ObjectType::Subscription,
    )
}

fn account_key(id: &AccountId) -> ObjectKey {
    ObjectKey {
        scope: platform(),
        ty: ObjectType::Account,
        id: id.as_str().to_owned(),
    }
}

#[test]
fn connecting_writes_the_account_in_the_platform_scope_and_announces_it_in_its_own() {
    let mut w = world();
    let acct = w.connect_account();
    assert_ne!(acct, platform());
    assert_eq!(w.scopes(), [(platform(), true), (acct.clone(), true)]);

    let entries = w.entries(0..w.truth_len());
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    assert_eq!(e.key, account_key(&acct));
    assert_eq!(e.kind, ChangeKind::Created);
    assert_eq!(e.announced, Announced::ScopeEvent);
    assert_eq!(e.cause.flow, "connect_account");
    assert_eq!(e.cause.origin, Origin::Request);
    let a = state::<Account>(e).expect("an account entry holds an account");
    assert_eq!(a.id, acct.as_str());
    assert_eq!(a.created, START);

    let events = w.events();
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev.ty, "account.application.authorized");
    assert_eq!(
        ev.scope, acct,
        "the event is in the connected account's scope"
    );
    assert_eq!(ev.subject, Subject::Application);
    assert_eq!(ev.write_seq, None);
    assert_eq!((ev.before_seq, ev.seq), (0, 1));
    assert!(!ev.thin && ev.thin_id.is_none(), "snapshot only (D.7)");

    // The step is the platform's (the account object is), and its range holds the write
    // the scope event announces.
    let step = &w.steps()[0];
    assert_eq!(
        (
            step.flow,
            step.step,
            &step.scope,
            step.before_seq,
            step.last_seq
        ),
        ("connect_account", 1, &platform(), 0, 1)
    );
}

#[test]
fn disconnecting_deletes_the_account_keeps_its_objects_and_drops_its_tasks() {
    let mut w = world();
    let acct = w.connect_account();
    let other = w.connect_account();
    subscription(&mut w, &acct);
    let kept = subscription(&mut w, &other);
    assert!(pending_tasks(&w) > 0);
    let live_before: BTreeMap<ObjectKey, u64> = w
        .keys()
        .filter(|k| k.scope == acct)
        .map(|k| (k.clone(), w.latest(k).unwrap().version))
        .collect();
    assert!(!live_before.is_empty());

    w.disconnect_account(&acct).unwrap();
    assert_eq!(
        w.scopes(),
        [
            (platform(), true),
            (acct.clone(), false),
            (other.clone(), true)
        ]
    );
    let last = w.entries(w.truth_len() - 1..w.truth_len())[0].clone();
    assert_eq!(last.key, account_key(&acct));
    assert_eq!(last.kind, ChangeKind::Deleted);
    assert_eq!(last.announced, Announced::ScopeEvent);
    let ev = w.events().last().unwrap();
    assert_eq!(ev.ty, "account.application.deauthorized");
    assert_eq!(ev.scope, acct);
    assert_eq!(ev.subject, Subject::Application);
    assert!(!ev.thin);
    let events_at_disconnect = w.events().len();

    // A month on: the other account renews, the disconnected one does nothing.
    w.advance_to(START.plus(40 * DAY)).unwrap();
    assert!(
        w.steps()
            .iter()
            .any(|s| s.scope == other && s.flow == "renew_subscription"),
        "the other account's subscription {kept} renews"
    );
    assert!(
        w.events()[events_at_disconnect..]
            .iter()
            .all(|e| e.scope != acct),
        "nothing is emitted in a disconnected scope"
    );
    let after: BTreeMap<ObjectKey, u64> = w
        .keys()
        .filter(|k| k.scope == acct)
        .map(|k| (k.clone(), w.latest(k).unwrap().version))
        .collect();
    assert_eq!(
        after, live_before,
        "the account's objects stay as they were"
    );
}

#[test]
fn disconnect_refuses_the_platform_an_unknown_and_a_disconnected_account_before_writing() {
    let mut w = world();
    let acct = w.connect_account();
    w.disconnect_account(&acct).unwrap();
    let before = (w.truth_len(), w.events().len(), w.steps().len());
    assert!(matches!(
        w.disconnect_account(&platform()),
        Err(FlowError::Refused(_))
    ));
    let unknown = AccountId::parse("acct_0000000000000000").unwrap();
    assert_eq!(
        w.disconnect_account(&unknown),
        Err(FlowError::UnknownScope(unknown.clone()))
    );
    assert_eq!(
        w.disconnect_account(&acct),
        Err(FlowError::Disconnected(acct.clone()))
    );
    assert_eq!((w.truth_len(), w.events().len(), w.steps().len()), before);
}

#[test]
fn flows_in_a_disconnected_scope_and_account_flows_outside_the_platform_are_refused() {
    let mut w = world();
    let acct = w.connect_account();
    let other = w.connect_account();
    w.disconnect_account(&acct).unwrap();
    let before = w.truth_len();
    let customer = || Flow::CreateCustomer {
        email: None,
        name: None,
    };
    assert_eq!(
        w.run(&acct, customer()),
        Err(FlowError::Disconnected(acct.clone()))
    );
    assert!(matches!(
        w.run(&other, Flow::ConnectAccount),
        Err(FlowError::Refused(_))
    ));
    assert!(matches!(
        w.run(&other, Flow::DisconnectAccount { id: other.clone() }),
        Err(FlowError::Refused(_))
    ));
    assert_eq!(w.truth_len(), before);
    // A pagination write in a disconnected scope does nothing.
    assert_eq!(w.pagination_write(&acct, ObjectType::Customer), None);
}

#[test]
fn reconnecting_is_a_new_account() {
    let mut w = world();
    let first = w.connect_account();
    w.disconnect_account(&first).unwrap();
    let second = w.connect_account();
    assert_ne!(first, second);
    assert_ne!(second, platform());
    assert_eq!(
        w.scopes(),
        [(platform(), true), (first, false), (second, true)]
    );
}

#[test]
fn initial_accounts_connect_at_the_start_of_history_in_order_and_replay() {
    let c = || WorldConfig {
        history: Some(HistoryConfig {
            duration: 2 * DAY,
            scale: 1.0,
        }),
        ..config(accounts(3, 0.0, 0.0), busy_rates())
    };
    let w = World::new(c());
    let began = START.minus(2 * DAY);
    let connected: Vec<AccountId> = w.scopes()[1..].iter().map(|(a, _)| a.clone()).collect();
    assert_eq!(connected.len(), 3);
    // The first three steps connect them, in scope order, at the clock's first time, before
    // any other activity.
    let first: Vec<(&str, SimTime)> = w
        .entries(0..3)
        .iter()
        .map(|e| (e.cause.flow, e.at))
        .collect();
    assert_eq!(first, [("connect_account", began); 3]);
    let ids: Vec<&str> = w.entries(0..3).iter().map(|e| e.key.id.as_str()).collect();
    assert_eq!(
        ids,
        connected.iter().map(AccountId::as_str).collect::<Vec<_>>()
    );
    assert!(w.entries(3..w.truth_len()).iter().all(|e| e.at > began));
    // Every connected account's generator ran during history.
    for a in &connected {
        assert!(
            w.keys()
                .any(|k| k.scope == *a && k.ty == ObjectType::Customer),
            "{a:?} created no customer"
        );
    }
    let again = World::new(c());
    assert_eq!(again.scopes(), w.scopes());
    assert_eq!(again.truth_len(), w.truth_len());
}

#[test]
fn each_account_draws_from_streams_prefixed_by_its_id() {
    let mut w = World::new(config(accounts(2, 0.5, 0.0), busy_rates()));
    w.advance_to(START.plus(DAY)).unwrap();
    let scopes: Vec<AccountId> = w.scopes().into_iter().map(|(a, _)| a).collect();
    assert!(scopes.len() >= 3);
    let names = streams(&w);
    for name in &names {
        assert!(
            scopes
                .iter()
                .any(|s| name.starts_with(&format!("{}/", s.as_str()))),
            "{name} is prefixed by no scope"
        );
    }
    for s in &scopes {
        for lane in ["generate/create_customer", "ids/customer"] {
            let name = format!("{}/{lane}", s.as_str());
            assert!(names.contains(&name), "no stream {name}");
        }
    }
    // The connect lane is the platform's.
    let p = platform();
    assert!(names.contains(&format!("{}/generate/connect_account", p.as_str())));
    assert!(
        !scopes[1..]
            .iter()
            .any(|s| names.contains(&format!("{}/generate/connect_account", s.as_str())))
    );
}

#[test]
fn connect_and_disconnect_rates_connect_and_disconnect_accounts() {
    let mut w = World::new(config(accounts(1, 2.0, 1.0), busy_rates()));
    w.advance_to(START.plus(3 * DAY)).unwrap();
    let scopes = w.scopes();
    assert!(scopes.iter().filter(|(_, c)| *c).count() >= 2);
    assert!(
        scopes.iter().any(|(_, c)| !c),
        "no account was disconnected"
    );
    let flows: BTreeSet<&str> = w.steps().iter().map(|s| s.flow).collect();
    assert!(flows.contains("connect_account") && flows.contains("disconnect_account"));
    // A disconnected account's scope is quiet from its disconnect on.
    for (a, connected) in &scopes {
        if *connected {
            continue;
        }
        let gone = w
            .entries(0..w.truth_len())
            .iter()
            .rfind(|e| e.key == account_key(a))
            .unwrap()
            .clone();
        assert_eq!(gone.kind, ChangeKind::Deleted);
        assert!(
            w.entries(gone.seq..w.truth_len())
                .iter()
                .all(|e| e.key.scope != *a),
            "{a:?} wrote after its disconnect"
        );
    }
}

/// With activity off, no scope's generator or scheduled task runs; on resume, the work that
/// fell due runs in due order, and work due at one instant runs scope by scope: the
/// platform, then the accounts in connection order.
#[test]
fn activity_off_freezes_every_scope_and_resume_runs_scopes_in_order() {
    let mut w = world();
    let a = w.connect_account();
    let b = w.connect_account();
    // Started in the order b, platform, a, all at the same instant.
    for scope in [&b, &platform(), &a] {
        subscription(&mut w, scope);
    }
    w.set_activity(false);
    w.advance_to(START.plus(40 * DAY)).unwrap();
    assert!(
        w.steps().iter().all(|s| s.flow != "renew_subscription"),
        "a renewal ran while activity was off"
    );
    let n = w.steps().len();
    w.set_activity(true);
    let renewals: Vec<AccountId> = w.steps()[n..]
        .iter()
        .filter(|s| s.flow == "renew_subscription")
        .map(|s| s.scope.clone())
        .collect();
    assert_eq!(renewals, [platform(), a, b]);

    // Generators freeze too.
    let mut w = World::new(config(accounts(2, 0.0, 0.0), busy_rates()));
    w.advance_to(START.plus(DAY)).unwrap();
    w.set_activity(false);
    let len = w.truth_len();
    w.advance_to(START.plus(2 * DAY)).unwrap();
    assert_eq!(w.truth_len(), len);
    w.set_activity(true);
    w.advance_to(START.plus(3 * DAY)).unwrap();
    for (s, _) in w.scopes() {
        assert!(
            w.entries(len..w.truth_len())
                .iter()
                .any(|e| e.key.scope == s),
            "{s:?} did not resume"
        );
    }
}

#[test]
fn ids_never_collide_across_scopes() {
    let mut w = World::new(config(accounts(3, 0.0, 0.0), busy_rates()));
    w.advance_to(START.plus(2 * DAY)).unwrap();
    let mut seen: BTreeMap<&str, &AccountId> = BTreeMap::new();
    for k in w.keys() {
        if let Some(scope) = seen.insert(k.id.as_str(), &k.scope) {
            assert_eq!(scope, &k.scope, "{} is in two scopes", k.id);
        }
    }
    let scopes: BTreeSet<&AccountId> = seen.values().copied().collect();
    assert_eq!(scopes.len(), 4);
    let mut event_ids = BTreeSet::new();
    for e in w.events() {
        assert!(event_ids.insert(e.id.as_str()), "event {} twice", e.id);
    }
}

/// The account at every version: valid, with each field as its presence list says.
#[test]
fn an_account_renders_valid_with_its_field_presence_at_every_version() {
    let mut w = world();
    let acct = w.connect_account();
    for v in ApiVersion::ALL {
        let view = w.view(platform(), v, w.truth_len());
        let Some(Found::Live(obj)) = view.find(ObjectType::Account, acct.as_str()) else {
            panic!("the account is not live");
        };
        let body = render(&view, &obj, &ExpandTree::default());
        assert_eq!(body["id"], acct.as_str());
        assert_eq!(body["object"], "account");
        assert_eq!(body["type"], "standard");
        assert_eq!(body["created"], START.unix_seconds());
        // Calibration J.4: a Standard account's controller.
        assert_eq!(
            body["controller"],
            json!({
                "type": "application",
                "is_controller": true,
                "fees": {"payer": "account"},
                "losses": {"payments": "stripe"},
                "requirement_collection": "stripe",
                "stripe_dashboard": {"type": "full"},
            })
        );
        if let Err(violations) = validate_schema(v, "account", &body) {
            panic!("at {}: {violations:#?}", v.as_str());
        }
        let presence = field_presence(ObjectType::Account, v);
        let listed: BTreeSet<&str> = presence.iter().map(|&(n, _)| n).collect();
        assert_eq!(listed.len(), presence.len(), "duplicate at {}", v.as_str());
        let in_schema: BTreeSet<String> = schema_fields(v, "account")
            .into_iter()
            .map(|f| f.name)
            .collect();
        let in_schema: BTreeSet<&str> = in_schema.iter().map(String::as_str).collect();
        assert_eq!(listed, in_schema, "at {}", v.as_str());
        let body = body.as_object().unwrap();
        for &(name, p) in presence {
            match p {
                Presence::Present => assert!(
                    body.get(name).is_some_and(|x| !x.is_null()),
                    "{name} should be present at {}",
                    v.as_str()
                ),
                Presence::Null => assert_eq!(body.get(name), Some(&Value::Null), "{name}"),
                Presence::Absent => assert!(!body.contains_key(name), "{name} at {}", v.as_str()),
            }
        }

        // The platform's own account: fixed, created at the world's beginning (here the
        // clock's start: no history).
        let own = render_platform_account(&w.view(platform(), v, w.truth_len()));
        assert_eq!(own["id"], platform().as_str());
        assert_eq!(own["created"], START.unix_seconds());
        assert_eq!(own["type"], "standard");
        assert_eq!(validate_schema(v, "account", &own), Ok(()));

        // The platform's application, the subject of `account.application.*`.
        let app = render_application(v);
        assert_eq!(
            app,
            json!({"id": "ca_MockPlatformApplication", "object": "application", "name": "Mock platform"})
        );
        assert_eq!(validate_schema(v, "application", &app), Ok(()));
    }
}

/// Every account flow write is a scope object's, and the account type declares no events.
#[test]
fn the_account_type_is_a_scope_object_with_no_events() {
    let d = ductkit_stripe_world::descriptor(ObjectType::Account);
    assert!(d.scope_object);
    assert!(d.events.is_empty());
    assert_eq!(d.retrieve, Some("/v1/accounts/{id}"));
    assert_eq!(d.list.as_ref().map(|l| l.path), Some("/v1/accounts"));
    assert_eq!(d.delete, ductkit_stripe_world::DeleteStyle::NotFound);
    for other in ductkit_stripe_world::REGISTRY {
        assert_eq!(
            other.scope_object,
            other.ty == ObjectType::Account,
            "{}",
            other.object
        );
    }
}

/// The platform's own account was created at the world's beginning: with history, before
/// every history object.
#[test]
fn the_platform_account_predates_history() {
    let day = std::time::Duration::from_secs(86_400);
    let mut c = config(accounts(0, 0.0, 0.0), busy_rates());
    c.history = Some(HistoryConfig {
        duration: 2 * day,
        scale: 1.0,
    });
    let w = World::new(c);
    let view = w.view(platform(), ApiVersion::Endive, w.truth_len());
    let own = render_platform_account(&view);
    let began = START.minus(2 * day).unix_seconds();
    assert_eq!(own["created"], began);
    let earliest = w
        .entries(0..w.truth_len())
        .iter()
        .map(|e| e.at.unix_seconds())
        .min()
        .unwrap();
    assert!(own["created"].as_i64().unwrap() <= earliest);
}
