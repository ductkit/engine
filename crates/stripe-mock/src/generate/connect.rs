//! Connect flows: the external accounts and persons of an account the platform controls
//! (spec section 5.4; phase 8 rulings P4, P8 and P9), run in the account's own scope with
//! its generator's streams; application fees (run from the connected account's payment);
//! and the platform payments' charge patterns with their transfers (ruling P7, run by the
//! platform's generator); and the daily payouts of each scope's balance (ruling P5, run by
//! each scope's own generator).

use chrono::Datelike;

use super::{Continuation, Ctx, ExternalAccountKind, pick};
use crate::engine::{Cause, ChangeKind, Engine};
use crate::model::connect::{
    BankAccountDraw, DebitCardDraw, NewApplicationFee, NewDestinationPayment, NewTransfer,
    PersonDraw, apply_person_contact, deleted_bank_account, deleted_card, deleted_person,
    fee_refunds_url, is_representative, new_application_fee,
    new_application_fee_balance_transaction, new_bank_account, new_debit_card,
    new_destination_payment, new_destination_payment_balance_transaction, new_fee_refund,
    new_fee_refund_balance_transaction, new_person, new_transfer, new_transfer_balance_transaction,
    representative_due,
};
use crate::model::connect::{
    NewPaymentRefund, NewPayout, NewTransferReversal, fail_payout, new_payment_refund, new_payout,
    new_payout_balance_transaction, new_reversal_balance_transaction, new_transfer_reversal,
    pay_payout, transfer_reversals_url,
};
use crate::rng::SimRng;
use crate::stripe;
use crate::{AccountKind, ChargePattern, MockError, ObjectType, SimTime};

const BANKS: [&str; 4] = [
    "STRIPE TEST BANK",
    "JPMORGAN CHASE",
    "WELLS FARGO",
    "BANK OF AMERICA",
];
const FIRST_NAMES: [&str; 8] = [
    "Alex", "Blake", "Casey", "Dana", "Emery", "Finley", "Harper", "Jordan",
];
const LAST_NAMES: [&str; 8] = [
    "Adler", "Brooks", "Chen", "Diaz", "Ellis", "Fischer", "Grant", "Hughes",
];
const CARD_BRANDS: [&str; 2] = ["visa", "mastercard"];

/// The probability that a generated external account is a debit card.
const CARD_PROBABILITY: f64 = 0.3;
/// The probability that a generated bank account becomes the default.
const NEW_DEFAULT_PROBABILITY: f64 = 0.3;

/// Whether the engine's scope is a connected account the platform controls (P4).
pub(super) fn controlled(engine: &Engine) -> bool {
    engine
        .scope()
        .as_deref()
        .and_then(|id| engine.account_meta(id))
        .is_some_and(|m| m.kind != AccountKind::Standard)
}

/// The scope's account ID, or a 409 `invalid_action` naming the scope when it is the
/// platform or an account the platform does not control.
fn require_controlled(engine: &Engine, what: &str) -> Result<String, MockError> {
    match engine.scope().as_deref() {
        None => Err(MockError::InvalidAction(format!(
            "{what} needs a connected account the platform controls, not the platform scope"
        ))),
        Some(id) if !controlled(engine) => Err(MockError::InvalidAction(format!(
            "{what} needs a connected account the platform controls, but {id} is not controlled by the platform"
        ))),
        Some(id) => Ok(id.to_string()),
    }
}

/// The scope's name for messages.
pub(super) fn scope_name(engine: &Engine) -> String {
    engine
        .scope()
        .clone()
        .unwrap_or_else(|| "the platform scope".to_string())
}

fn draw_last4(rng: &mut SimRng) -> String {
    format!("{:04}", rng.below(10_000))
}

/// Sixteen random alphanumerics.
fn draw_fingerprint(rng: &mut SimRng) -> String {
    // `id_len` with an empty prefix yields `_` plus the characters.
    rng.id_len("", 16)[1..].to_string()
}

fn draw_bank(rng: &mut SimRng) -> BankAccountDraw {
    BankAccountDraw {
        id: rng.id(ObjectType::BankAccount.id_prefix()),
        bank_name: rng.choose(&BANKS).to_string(),
        last4: draw_last4(rng),
        fingerprint: draw_fingerprint(rng),
    }
}

fn draw_card(rng: &mut SimRng, engine: &Engine) -> DebitCardDraw {
    let year = i64::from(engine.now().to_datetime().year());
    DebitCardDraw {
        id: rng.id(ObjectType::Card.id_prefix()),
        brand: rng.choose(&CARD_BRANDS).to_string(),
        last4: draw_last4(rng),
        exp_month: 1 + rng.below(12) as i64,
        exp_year: year + 1 + rng.below(5) as i64,
        fingerprint: draw_fingerprint(rng),
    }
}

fn draw_person(rng: &mut SimRng) -> PersonDraw {
    PersonDraw {
        id: rng.id(ObjectType::Person.id_prefix()),
        first_name: rng.choose(&FIRST_NAMES).to_string(),
        last_name: rng.choose(&LAST_NAMES).to_string(),
    }
}

/// The setup of a newly connected controlled account, run in its scope under `cause`
/// (`account_setup`): one default bank account, 1 to 3 persons (the first is the
/// representative and an executive, P8) and the account's embedded list (P9).
pub(super) fn setup(rng: &mut SimRng, engine: &mut Engine, cause: &Cause, page_size: usize) {
    let acct = engine
        .scope()
        .clone()
        .expect("a controlled account is set up in its own scope");
    let bank = draw_bank(rng);
    engine.create_obj(
        ObjectType::BankAccount,
        bank.id.clone(),
        &new_bank_account(&acct, &bank, true),
        cause.clone(),
        &["account.external_account.created"],
    );
    let persons = 1 + rng.below(3);
    for i in 0..persons {
        let d = draw_person(rng);
        let person = new_person(&acct, engine.now().unix_seconds(), &d, i == 0);
        engine.create_obj(
            ObjectType::Person,
            d.id.clone(),
            &person,
            cause.clone(),
            &["person.created"],
        );
    }
    // No `account.updated` at creation (calibration A.35).
    sync_embedded(engine, page_size, false);
}

/// The scope's live external accounts in creation order: type, ID and whether it is the
/// default for its currency.
fn live_external(engine: &Engine) -> Vec<(ObjectType, String, bool)> {
    let mut all: Vec<(usize, ObjectType, String, bool)> = Vec::new();
    for t in [ObjectType::BankAccount, ObjectType::Card] {
        for o in engine.store().in_creation_order(t) {
            if o.deleted {
                continue;
            }
            let default = o.latest.state["default_for_currency"] == true;
            // The log position of the first version is the global creation order.
            all.push((o.versions[0], t, o.latest.object_id.clone(), default));
        }
    }
    all.sort_by_key(|(pos, ..)| *pos);
    all.into_iter().map(|(_, t, id, d)| (t, id, d)).collect()
}

/// Brings the account's embedded `external_accounts` in step with its live external
/// accounts (P9): the default first, then the rest by creation, cut to the page size.
/// With `announce`, the account's change is announced too (`account.updated`; calibration
/// B.15), after the `account.external_account.*` event.
fn sync_embedded(engine: &mut Engine, page_size: usize, announce: bool) {
    let Some(acct) = engine.scope().clone() else {
        return;
    };
    let live = live_external(engine);
    let (defaults, rest): (Vec<_>, Vec<_>) = live.into_iter().partition(|(_, _, d)| *d);
    // The newest default first.
    let ordered: Vec<_> = defaults.into_iter().rev().chain(rest).collect();
    let has_more = ordered.len() > page_size;
    let data: Vec<stripe::AccountExternalAccountsUnion> = ordered
        .into_iter()
        .take(page_size)
        .map(|(t, id, _)| match t {
            ObjectType::BankAccount => stripe::AccountExternalAccountsUnion::BankAccount(
                engine.latest_obj(t, &id).expect("live"),
            ),
            _ => {
                stripe::AccountExternalAccountsUnion::Card(engine.latest_obj(t, &id).expect("live"))
            }
        })
        .collect();
    let list = stripe::List {
        object: stripe::ListObject::List,
        data,
        has_more,
        url: format!("/v1/accounts/{acct}/external_accounts"),
        total_count: None,
    };
    let events: &[&str] = if announce { &["account.updated"] } else { &[] };
    engine
        .update_account_with(&acct, |a| a.external_accounts = Some(list), events)
        .expect("the account is connected");
}

/// Adds a bank account or debit card (`kind`, drawn when `None`): a new bank account
/// becomes the default with p = 0.3: the new account is created first, then the old
/// default is demoted (calibration A.37).
pub(super) fn create_external_account(
    rng: &mut SimRng,
    engine: &mut Engine,
    page_size: usize,
    kind: Option<ExternalAccountKind>,
) -> Result<Cause, MockError> {
    let acct = require_controlled(engine, "create_external_account")?;
    let card = match kind {
        Some(k) => k == ExternalAccountKind::Card,
        None => rng.chance(CARD_PROBABILITY),
    };
    let cause = engine.begin_action("external_account_create");
    if card {
        let d = draw_card(rng, engine);
        engine.create_obj(
            ObjectType::Card,
            d.id.clone(),
            &new_debit_card(&acct, &d),
            cause.clone(),
            &["account.external_account.created"],
        );
    } else {
        let default = rng.chance(NEW_DEFAULT_PROBABILITY);
        let d = draw_bank(rng);
        let old = live_external(engine)
            .into_iter()
            .find(|(t, _, default)| *t == ObjectType::BankAccount && *default);
        engine.create_obj(
            ObjectType::BankAccount,
            d.id.clone(),
            &new_bank_account(&acct, &d, default),
            cause.clone(),
            &["account.external_account.created"],
        );
        if default && let Some((_, old, _)) = old {
            engine
                .update_obj::<stripe::BankAccount>(
                    ObjectType::BankAccount,
                    &old,
                    |b| b.default_for_currency = Some(Some(false)),
                    cause.clone(),
                    ChangeKind::Updated,
                    &["account.external_account.updated"],
                )
                .expect("live bank account");
        }
    }
    sync_embedded(engine, page_size, true);
    Ok(cause)
}

/// Hard-deletes the named or a random non-default external account. `None` when none is
/// deletable and no ID was named; a named one that is not a live external account of the
/// scope, or is the default, is an error naming it.
pub(super) fn delete_external_account(
    rng: &mut SimRng,
    engine: &mut Engine,
    page_size: usize,
    id: Option<String>,
) -> Result<Option<Cause>, MockError> {
    require_controlled(engine, "delete_external_account")?;
    let live = live_external(engine);
    let (t, id) = match id {
        Some(id) => match live.iter().find(|(_, i, _)| *i == id) {
            None => {
                return Err(MockError::InvalidAction(format!(
                    "{id} is not an external account of {}",
                    scope_name(engine)
                )));
            }
            Some((_, _, true)) => {
                return Err(MockError::InvalidAction(format!(
                    "{id} is the default external account of {} and cannot be deleted",
                    scope_name(engine)
                )));
            }
            Some((t, id, _)) => (*t, id.clone()),
        },
        None => {
            let deletable: Vec<_> = live.iter().filter(|(_, _, d)| !*d).collect();
            if deletable.is_empty() {
                return Ok(None);
            }
            let (t, id, _) = rng.choose(&deletable);
            (*t, id.clone())
        }
    };
    let cause = engine.begin_action("external_account_delete");
    let events = &["account.external_account.deleted"];
    match t {
        ObjectType::BankAccount => {
            engine.delete(t, &id, &deleted_bank_account(&id), cause.clone(), events)
        }
        _ => engine.delete(t, &id, &deleted_card(&id), cause.clone(), events),
    }
    .expect("live external account");
    sync_embedded(engine, page_size, true);
    Ok(Some(cause))
}

/// The named or a random live person of the scope; `None` when none is live and no ID
/// was named, an error naming a named one that is not a live person.
fn pick_person(
    rng: &mut SimRng,
    engine: &Engine,
    id: Option<String>,
) -> Result<Option<String>, MockError> {
    let live = engine.store().live_ids(ObjectType::Person);
    match id {
        Some(id) if live.contains(&id) => Ok(Some(id)),
        Some(id) => Err(MockError::InvalidAction(format!(
            "{id} is not a person of {}",
            scope_name(engine)
        ))),
        None if live.is_empty() => Ok(None),
        None => Ok(Some(rng.choose(live).clone())),
    }
}

/// Gives the named or a random person a new email and phone. `None` with no person to
/// update.
pub(super) fn update_person(
    rng: &mut SimRng,
    engine: &mut Engine,
    id: Option<String>,
) -> Result<Option<Cause>, MockError> {
    require_controlled(engine, "update_person")?;
    let Some(id) = pick_person(rng, engine, id)? else {
        return Ok(None);
    };
    let person: stripe::Person = engine
        .latest_obj(ObjectType::Person, &id)
        .expect("live person");
    let name = |n: &Option<Option<String>>| n.clone().flatten().unwrap_or_default().to_lowercase();
    let email = format!(
        "{}.{}{}@example.com",
        name(&person.first_name),
        name(&person.last_name),
        rng.below(1000)
    );
    let phone = format!("+1555{:07}", rng.below(10_000_000));
    let cause = engine.begin_action("person_update");
    engine
        .update_obj::<stripe::Person>(
            ObjectType::Person,
            &id,
            |p| apply_person_contact(p, &email, &phone),
            cause.clone(),
            ChangeKind::Updated,
            &["person.updated"],
        )
        .expect("live person");
    Ok(Some(cause))
}

/// Hard-deletes the named or a random person. When no representative is left, the
/// account's requirements ask for one (P8). `None` with no person to delete.
pub(super) fn delete_person(
    rng: &mut SimRng,
    engine: &mut Engine,
    id: Option<String>,
) -> Result<Option<Cause>, MockError> {
    let acct = require_controlled(engine, "delete_person")?;
    let Some(id) = pick_person(rng, engine, id)? else {
        return Ok(None);
    };
    let was_representative = engine
        .latest_obj::<stripe::Person>(ObjectType::Person, &id)
        .is_some_and(|p| is_representative(&p));
    let cause = engine.begin_action("person_delete");
    engine
        .delete(
            ObjectType::Person,
            &id,
            &deleted_person(&id),
            cause.clone(),
            &["person.deleted"],
        )
        .expect("live person");
    let representative_left = engine.store().live_ids(ObjectType::Person).iter().any(|p| {
        engine
            .latest_obj::<stripe::Person>(ObjectType::Person, p)
            .is_some_and(|p| is_representative(&p))
    });
    // Only the deletion of the last representative changes the requirements.
    if was_representative && !representative_left {
        let events = engine
            .account_requirements_events(&acct)
            .expect("the account is connected");
        engine
            .update_account_with(&acct, representative_due, events)
            .expect("the account is connected");
    }
    Ok(Some(cause))
}

/// Chance that an application fee refund or transfer reversal with no given amount covers
/// everything left.
const FULL_FEE_REFUND_PROBABILITY: f64 = 0.7;

/// Whether the payment intent about to be created in the engine's scope carries an
/// application fee, and how much. Only a connected account's scope can: the platform's own
/// payments never do. With `accounts.application_fee.probability` at 0 nothing is drawn.
pub(super) fn draw_application_fee(engine: &Engine, ctx: &mut Ctx, amount: i64) -> Option<i64> {
    let probability = ctx.application_fee.probability;
    if engine.scope().is_none() || probability <= 0.0 || !ctx.fee_rng.chance(probability) {
        return None;
    }
    application_fee_for(ctx, amount)
}

/// The application fee on `amount` at `accounts.application_fee.percent`, rounded half up;
/// `None` when that is 0. Draws nothing: the caller has decided the payment carries a fee.
pub(super) fn application_fee_for(ctx: &Ctx, amount: i64) -> Option<i64> {
    let fee = (amount as f64 * ctx.application_fee.percent / 100.0 + 0.5).floor() as i64;
    (fee > 0).then_some(fee)
}

/// What the platform needs to record the fee of one succeeded direct charge.
pub(super) struct FeeCollection<'a> {
    /// The fee's ID, drawn before the charge was built.
    pub fee: &'a str,
    pub charge: &'a str,
    pub amount: i64,
    pub currency: &'a str,
    /// The platform's application (`ca_...`).
    pub application: &'a str,
    /// The charge's `available_on`, which the fee's balance transaction shares.
    pub available_on: i64,
}

/// Collects the application fee of a succeeded direct charge, run in the connected
/// account's scope after `payment_intent.succeeded`. In the platform scope, under the same
/// cause: the fee's `pending` balance transaction, then the fee (`application_fee.created`).
/// The settlement of the balance transaction is queued with the platform as its scope.
pub(super) fn collect_application_fee(
    engine: &mut Engine,
    ctx: &mut Ctx,
    f: &FeeCollection,
    cause: &Cause,
) {
    let account = engine
        .scope()
        .clone()
        .expect("a direct charge is made in a connected account scope");
    let created = engine.now().unix_seconds();
    let bt_id = ctx.payments.id(ObjectType::BalanceTransaction.id_prefix());
    let bt = new_application_fee_balance_transaction(
        &bt_id,
        created,
        f.available_on,
        f.amount,
        f.currency,
        f.fee,
    );
    let fee = new_application_fee(&NewApplicationFee {
        id: f.fee,
        created,
        account: &account,
        application: f.application,
        charge: f.charge,
        amount: f.amount,
        currency: f.currency,
        balance_transaction: &bt_id,
    });
    engine.in_scope(None, |e| {
        e.create_obj(
            ObjectType::BalanceTransaction,
            bt_id.clone(),
            &bt,
            cause.clone(),
            &[],
        );
        e.create_obj(
            ObjectType::ApplicationFee,
            f.fee.to_string(),
            &fee,
            cause.clone(),
            &["application_fee.created"],
        );
    });
    ctx.schedule_settlement(
        SimTime(f.available_on * 1000),
        Some(None),
        bt_id,
        cause.clone(),
    );
}

/// What is left to refund of an application fee: `None` when it is fully refunded or its
/// account has disconnected.
fn refundable_fee(engine: &Engine, fee: &str) -> Option<i64> {
    let state = &engine.latest(ObjectType::ApplicationFee, fee)?.state;
    let account = state["account"].as_str()?;
    if !engine.account_meta(account).is_some_and(|m| m.connected) {
        return None;
    }
    let left = state["amount"].as_i64()? - state["amount_refunded"].as_i64()?;
    (left > 0).then_some(left)
}

/// Refunds `amount` (all of what is left with p = 0.7, else a uniform amount in
/// `[1, left]`, when `None`) of the named or a random application fee with something left.
/// Platform scope only. `None` when no fee was named and none can be refunded; a named fee
/// that cannot be refunded, or an `amount` outside `[1, left]`, is an error naming it.
///
/// Under one cause: the platform's balance transaction (`type: application_fee_refund`,
/// `-amount`, `available` at once), the `fee_refund` (no event), the fee with
/// `amount_refunded`, `refunded` and the refund first in `refunds`
/// (`application_fee.refunded`), then the account's balance transaction in its own scope
/// (`+amount`, `available` at once, no event).
pub(super) fn application_fee_refund(
    rng: &mut SimRng,
    engine: &mut Engine,
    ctx: &mut Ctx,
    fee: Option<String>,
    amount: Option<i64>,
) -> Result<Option<Cause>, MockError> {
    if engine.scope().is_some() {
        return Err(MockError::InvalidAction(format!(
            "application_fee_refund runs in the platform scope, not {}",
            scope_name(engine)
        )));
    }
    let (fee, left) = match fee {
        Some(id) => {
            if engine.latest(ObjectType::ApplicationFee, &id).is_none() {
                return Err(MockError::NoSuchObject {
                    object_type: ObjectType::ApplicationFee,
                    id,
                });
            }
            let Some(left) = refundable_fee(engine, &id) else {
                return Err(MockError::InvalidAction(format!(
                    "application fee {id} cannot be refunded: it is fully refunded or its \
                     account has disconnected"
                )));
            };
            (id, left)
        }
        None => {
            let candidates: Vec<(&String, i64)> = engine
                .store()
                .live_ids(ObjectType::ApplicationFee)
                .iter()
                .filter_map(|id| refundable_fee(engine, id).map(|left| (id, left)))
                .collect();
            if candidates.is_empty() {
                return Ok(None);
            }
            let (id, left) = *pick(rng, &candidates);
            (id.clone(), left)
        }
    };
    let amount = match amount {
        Some(a) if (1..=left).contains(&a) => a,
        Some(a) => {
            return Err(MockError::InvalidAction(format!(
                "cannot refund {a} of application fee {fee}: {left} left to refund"
            )));
        }
        None if rng.chance(FULL_FEE_REFUND_PROBABILITY) => left,
        None => 1 + rng.below(left as u64) as i64,
    };
    let state = engine
        .latest(ObjectType::ApplicationFee, &fee)
        .expect("the fee exists")
        .state
        .clone();
    let account = state["account"]
        .as_str()
        .expect("a fee names its account")
        .to_string();
    let currency = state["currency"]
        .as_str()
        .expect("a fee has a currency")
        .to_string();
    let created = engine.now().unix_seconds();
    let refund_id = ctx.payments.id(ObjectType::FeeRefund.id_prefix());
    let bt_id = ctx.payments.id(ObjectType::BalanceTransaction.id_prefix());
    let account_bt_id = ctx.payments.id(ObjectType::BalanceTransaction.id_prefix());
    let cause = engine.begin_action("application_fee_refund");

    let bt = new_fee_refund_balance_transaction(&bt_id, created, -amount, &currency, &refund_id);
    engine.create_obj(
        ObjectType::BalanceTransaction,
        bt_id.clone(),
        &bt,
        cause.clone(),
        &[],
    );
    let refund = new_fee_refund(&refund_id, created, &fee, amount, &currency, &bt_id);
    engine.create_obj(
        ObjectType::FeeRefund,
        refund_id.clone(),
        &refund,
        cause.clone(),
        &[],
    );
    // Newest first, cut to the page size.
    let ids: Vec<String> = engine
        .store()
        .children(ObjectType::FeeRefund, "fee", &fee)
        .into_iter()
        .rev()
        .filter(|o| !o.deleted)
        .map(|o| o.latest.object_id.clone())
        .collect();
    let data: Vec<stripe::FeeRefund> = ids
        .iter()
        .take(ctx.page_size)
        .map(|id| {
            engine
                .latest_obj(ObjectType::FeeRefund, id)
                .expect("live fee refund")
        })
        .collect();
    let list = stripe::List {
        object: stripe::ListObject::List,
        data,
        has_more: ids.len() > ctx.page_size,
        url: fee_refunds_url(&fee),
        total_count: None,
    };
    engine
        .update_obj::<stripe::ApplicationFee>(
            ObjectType::ApplicationFee,
            &fee,
            |f| {
                f.amount_refunded += amount;
                f.refunded = f.amount_refunded == f.amount;
                f.refunds = list;
            },
            cause.clone(),
            ChangeKind::Updated,
            &["application_fee.refunded"],
        )
        .expect("live application fee");
    let account_bt =
        new_fee_refund_balance_transaction(&account_bt_id, created, amount, &currency, &refund_id);
    engine.in_scope(Some(account), |e| {
        e.create_obj(
            ObjectType::BalanceTransaction,
            account_bt_id,
            &account_bt,
            cause.clone(),
            &[],
        );
    });
    Ok(Some(cause))
}

/// What a `one_off_payment` asked of its charge pattern; every `None` is drawn.
#[derive(Debug, Clone, Default)]
pub(crate) struct AskedRouting {
    pub pattern: Option<ChargePattern>,
    pub recipient: Option<String>,
}

/// Whether `account` is a connected account that is still connected.
fn connected(engine: &Engine, account: &str) -> bool {
    engine.account_meta(account).is_some_and(|m| m.connected)
}

/// The snake-case name of a pattern, for messages.
fn pattern_name(p: ChargePattern) -> &'static str {
    match p {
        ChargePattern::Own => "own",
        ChargePattern::Destination => "destination",
        ChargePattern::Separate => "separate",
    }
}

/// Checks a `one_off_payment`'s `pattern` and `recipient` before anything is drawn: either
/// field in a connected account's scope, a recipient with pattern `own`, a recipient that
/// is not connected, or a non-`own` pattern with no connected account is a 409
/// `invalid_action`.
pub(super) fn check_asked_routing(engine: &Engine, asked: &AskedRouting) -> Result<(), MockError> {
    if asked.pattern.is_none() && asked.recipient.is_none() {
        return Ok(());
    }
    if engine.scope().is_some() {
        return Err(MockError::InvalidAction(format!(
            "one_off_payment pattern and recipient apply to platform payments only, not to {}",
            scope_name(engine)
        )));
    }
    if let Some(r) = &asked.recipient {
        if asked.pattern == Some(ChargePattern::Own) {
            return Err(MockError::InvalidAction(format!(
                "one_off_payment with pattern own pays no recipient, but {r} was given"
            )));
        }
        if !connected(engine, r) {
            return Err(MockError::InvalidAction(format!(
                "one_off_payment recipient {r} is not a connected account"
            )));
        }
    }
    if let Some(p @ (ChargePattern::Destination | ChargePattern::Separate)) = asked.pattern
        && engine.connected_ids().is_empty()
    {
        return Err(MockError::InvalidAction(format!(
            "one_off_payment pattern {} needs a connected account, and none is connected",
            pattern_name(p)
        )));
    }
    Ok(())
}

/// The charge pattern and recipient of a payment intent about to be created in the engine's
/// scope (phase 8 ruling P7): `None` for the platform's own payment. Only the platform's
/// payments can route money, so a connected account's scope draws nothing; nor does a mix
/// with nothing but `own` unless a pattern is asked for. Otherwise the pattern (unless
/// asked) and then the recipient (unless asked; uniform over the connected accounts) are
/// drawn from `generate.platform_payments`. With no account connected the payment falls
/// back to own.
pub(super) fn draw_routing(
    engine: &Engine,
    ctx: &mut Ctx,
    asked: &AskedRouting,
) -> Option<(ChargePattern, String)> {
    if engine.scope().is_some() {
        return None;
    }
    let pattern = match asked.pattern {
        Some(p) => p,
        None => {
            let mix = &ctx.platform_payments;
            if mix.destination + mix.separate <= 0.0 {
                return None;
            }
            let u = ctx.pattern_rng.unit_f64();
            if u < mix.own {
                ChargePattern::Own
            } else if u < mix.own + mix.destination {
                ChargePattern::Destination
            } else {
                ChargePattern::Separate
            }
        }
    };
    if pattern == ChargePattern::Own {
        return None;
    }
    let recipient = match &asked.recipient {
        Some(r) => r.clone(),
        None => {
            let ids = engine.connected_ids();
            if ids.is_empty() {
                return None;
            }
            pick(&mut ctx.pattern_rng, &ids).clone()
        }
    };
    Some((pattern, recipient))
}

/// The shortest and longest delay of a separate charge's transfer: 1 and 72 hours.
const SEPARATE_DELAY_MS: (i64, i64) = (3_600_000, 72 * 3_600_000);

/// After a platform payment's success (`payment_intent.succeeded`), its Connect charge
/// pattern moves the money: a destination charge transfers the full amount now and returns
/// the transfer, which the charge's later `charge.updated` names as its `transfer`
/// (calibration B.5); a separate charge queues its transfer 1-72
/// hours later (drawn now from `generate.platform_payments`). A destination account that
/// has disconnected since the intent was created gets nothing.
pub(super) fn route_succeeded_payment(
    engine: &mut Engine,
    ctx: &mut Ctx,
    intent: &stripe::PaymentIntent,
    charge: &str,
    cause: &Cause,
) -> Option<String> {
    if engine.scope().is_some() {
        return None;
    }
    let group = intent.transfer_group.clone().flatten()?;
    match intent.transfer_data.clone().flatten() {
        Some(data) => {
            let account = data.destination.id().to_string();
            if !connected(engine, &account) {
                return None;
            }
            let amount = intent.amount.unwrap_or(0);
            let currency = intent.currency.clone().unwrap_or_default();
            Some(transfer_to(
                engine, ctx, &account, charge, amount, &currency, &group, cause,
            ))
        }
        None => {
            let account = ctx.separate_recipients.remove(&intent.id)?;
            let delay = ctx
                .pattern_rng
                .uniform_ms(SEPARATE_DELAY_MS.0, SEPARATE_DELAY_MS.1);
            let at = engine.now().plus_ms(delay);
            ctx.schedule(
                at,
                Continuation::SeparateTransfer {
                    charge: charge.to_string(),
                    account,
                    group,
                },
                cause.clone(),
            );
            None
        }
    }
}

/// The queued transfer of a separate charge: the charge's full amount to `account`, unless
/// it has disconnected since (then nothing happens).
pub(super) fn separate_transfer(
    engine: &mut Engine,
    ctx: &mut Ctx,
    charge: &str,
    account: &str,
    group: &str,
    cause: &Cause,
) {
    if !connected(engine, account) {
        return;
    }
    let Some(ch) = engine.latest_obj::<stripe::Charge>(ObjectType::Charge, charge) else {
        return;
    };
    transfer_to(
        engine,
        ctx,
        account,
        charge,
        ch.amount,
        &ch.currency,
        group,
        cause,
    );
}

/// Transfers `amount` of the platform charge `charge` to `account`, all in this instant and
/// under `cause`: the platform's balance transaction (`type: transfer`, `-amount`,
/// `available` at once), the transfer (`transfer.created`), then in the account's scope the
/// `py_` payment's balance transaction (`type: payment`, `+amount`, `pending` for two days,
/// its settlement queued in the account's scope) and the `py_` payment itself (no event).
/// Returns the transfer's ID.
#[allow(clippy::too_many_arguments)] // each argument is part of the transfer
pub(crate) fn transfer_to(
    engine: &mut Engine,
    ctx: &mut Ctx,
    account: &str,
    charge: &str,
    amount: i64,
    currency: &str,
    group: &str,
    cause: &Cause,
) -> String {
    let created = engine.now().unix_seconds();
    let tr = ctx.payments.id(ObjectType::Transfer.id_prefix());
    let py = ctx.payments.id("py");
    let bt_id = ctx.payments.id(ObjectType::BalanceTransaction.id_prefix());
    let py_bt_id = ctx.payments.id(ObjectType::BalanceTransaction.id_prefix());

    let bt = new_transfer_balance_transaction(&bt_id, created, amount, currency, &tr);
    let transfer = new_transfer(&NewTransfer {
        id: &tr,
        created,
        amount,
        currency,
        destination: account,
        destination_payment: &py,
        source_transaction: charge,
        transfer_group: group,
        balance_transaction: &bt_id,
    });
    engine.in_scope(None, |e| {
        e.create_obj(
            ObjectType::BalanceTransaction,
            bt_id,
            &bt,
            cause.clone(),
            &[],
        );
        e.create_obj(
            ObjectType::Transfer,
            tr.clone(),
            &transfer,
            cause.clone(),
            &["transfer.created"],
        );
    });
    let py_bt =
        new_destination_payment_balance_transaction(&py_bt_id, created, amount, currency, &py);
    let payment = new_destination_payment(&NewDestinationPayment {
        id: &py,
        created,
        amount,
        currency,
        source_transfer: &tr,
        balance_transaction: &py_bt_id,
    });
    engine.in_scope(Some(account.to_string()), |e| {
        e.create_obj(
            ObjectType::BalanceTransaction,
            py_bt_id.clone(),
            &py_bt,
            cause.clone(),
            &[],
        );
        // Calibration B.13: the account hears of its `py_` payment (snapshot only).
        e.create_obj(
            ObjectType::Charge,
            py,
            &payment,
            cause.clone(),
            &["payment.created"],
        );
    });
    ctx.schedule_settlement(
        SimTime(py_bt.available_on * 1000),
        Some(Some(account.to_string())),
        py_bt_id,
        cause.clone(),
    );
    tr
}

/// What is left to reverse of a transfer: `None` when it is fully reversed or its
/// destination has disconnected.
fn reversible_transfer(engine: &Engine, transfer: &str) -> Option<i64> {
    let state = &engine.latest(ObjectType::Transfer, transfer)?.state;
    let destination = state["destination"].as_str()?;
    if !connected(engine, destination) {
        return None;
    }
    let left = state["amount"].as_i64()? - state["amount_reversed"].as_i64()?;
    (left > 0).then_some(left)
}

/// Reverses `amount` (all of what is left with p = 0.7, else a uniform amount in
/// `[1, left]`, when `None`) of the named or a random transfer with something left whose
/// destination is still connected. Platform scope only. `None` when no transfer was named
/// and none can be reversed; a named transfer that cannot be reversed, or an `amount`
/// outside `[1, left]`, is an error naming it.
///
/// Under one cause: the platform's balance transaction (`type: transfer_refund`, `+amount`,
/// `available` at once), the `transfer_reversal` (no event), the transfer with
/// `amount_reversed`, `reversed` once fully reversed and the reversal first in `reversals`
/// (`transfer.reversed`); then, in the destination's scope and with no events, the `py_`
/// payment's refund (a `pyr_`) with its balance transaction (`type: payment_refund`,
/// `-amount`, `available` at once), and the payment's `amount_refunded` and `refunded`.
pub(super) fn transfer_reversal(
    rng: &mut SimRng,
    engine: &mut Engine,
    ctx: &mut Ctx,
    transfer: Option<String>,
    amount: Option<i64>,
) -> Result<Option<Cause>, MockError> {
    if engine.scope().is_some() {
        return Err(MockError::InvalidAction(format!(
            "transfer_reversal runs in the platform scope, not {}",
            scope_name(engine)
        )));
    }
    let (transfer, left) = match transfer {
        Some(id) => {
            if engine.latest(ObjectType::Transfer, &id).is_none() {
                return Err(MockError::NoSuchObject {
                    object_type: ObjectType::Transfer,
                    id,
                });
            }
            let Some(left) = reversible_transfer(engine, &id) else {
                return Err(MockError::InvalidAction(format!(
                    "transfer {id} cannot be reversed: it is fully reversed or its \
                     destination has disconnected"
                )));
            };
            (id, left)
        }
        None => {
            let candidates: Vec<(&String, i64)> = engine
                .store()
                .live_ids(ObjectType::Transfer)
                .iter()
                .filter_map(|id| reversible_transfer(engine, id).map(|left| (id, left)))
                .collect();
            if candidates.is_empty() {
                return Ok(None);
            }
            let (id, left) = *pick(rng, &candidates);
            (id.clone(), left)
        }
    };
    let amount = match amount {
        Some(a) if (1..=left).contains(&a) => a,
        Some(a) => {
            return Err(MockError::InvalidAction(format!(
                "cannot reverse {a} of transfer {transfer}: {left} left to reverse"
            )));
        }
        None if rng.chance(FULL_FEE_REFUND_PROBABILITY) => left,
        None => 1 + rng.below(left as u64) as i64,
    };
    let state = engine
        .latest(ObjectType::Transfer, &transfer)
        .expect("the transfer exists")
        .state
        .clone();
    let account = state["destination"]
        .as_str()
        .expect("a transfer names its destination")
        .to_string();
    let py = state["destination_payment"]
        .as_str()
        .expect("a transfer names its destination payment")
        .to_string();
    let currency = state["currency"]
        .as_str()
        .expect("a transfer has a currency")
        .to_string();
    let created = engine.now().unix_seconds();
    let reversal_id = ctx.payments.id(ObjectType::TransferReversal.id_prefix());
    let refund_id = ctx.payments.id("pyr");
    let bt_id = ctx.payments.id(ObjectType::BalanceTransaction.id_prefix());
    let account_bt_id = ctx.payments.id(ObjectType::BalanceTransaction.id_prefix());
    let cause = engine.begin_action("transfer_reversal");

    let bt =
        new_reversal_balance_transaction(&bt_id, created, amount, &currency, &reversal_id, true);
    engine.create_obj(
        ObjectType::BalanceTransaction,
        bt_id.clone(),
        &bt,
        cause.clone(),
        &[],
    );
    let reversal = new_transfer_reversal(&NewTransferReversal {
        id: &reversal_id,
        created,
        transfer: &transfer,
        amount,
        currency: &currency,
        balance_transaction: &bt_id,
        destination_payment_refund: &refund_id,
    });
    engine.create_obj(
        ObjectType::TransferReversal,
        reversal_id.clone(),
        &reversal,
        cause.clone(),
        &[],
    );
    // Newest first, cut to the page size.
    let ids: Vec<String> = engine
        .store()
        .children(ObjectType::TransferReversal, "transfer", &transfer)
        .into_iter()
        .rev()
        .filter(|o| !o.deleted)
        .map(|o| o.latest.object_id.clone())
        .collect();
    let data: Vec<stripe::TransferReversal> = ids
        .iter()
        .take(ctx.page_size)
        .map(|id| {
            engine
                .latest_obj(ObjectType::TransferReversal, id)
                .expect("live transfer reversal")
        })
        .collect();
    let list = stripe::List {
        object: stripe::ListObject::List,
        data,
        has_more: ids.len() > ctx.page_size,
        url: transfer_reversals_url(&transfer),
        total_count: None,
    };
    engine
        .update_obj::<stripe::Transfer>(
            ObjectType::Transfer,
            &transfer,
            |t| {
                t.amount_reversed += amount;
                t.reversed = t.amount_reversed == t.amount;
                t.reversals = list;
            },
            cause.clone(),
            ChangeKind::Updated,
            &["transfer.reversed"],
        )
        .expect("live transfer");

    let account_bt = new_reversal_balance_transaction(
        &account_bt_id,
        created,
        amount,
        &currency,
        &refund_id,
        false,
    );
    let refund = new_payment_refund(&NewPaymentRefund {
        id: &refund_id,
        created,
        amount,
        currency: &currency,
        charge: &py,
        balance_transaction: &account_bt_id,
        transfer_reversal: &reversal_id,
    });
    engine.in_scope(Some(account), |e| {
        e.create_obj(
            ObjectType::BalanceTransaction,
            account_bt_id,
            &account_bt,
            cause.clone(),
            &[],
        );
        e.create_obj(ObjectType::Refund, refund_id, &refund, cause.clone(), &[]);
        e.update_obj::<stripe::Charge>(
            ObjectType::Charge,
            &py,
            |c| {
                c.amount_refunded += amount;
                c.refunded = c.amount_refunded == c.amount;
            },
            cause.clone(),
            ChangeKind::Updated,
            &[],
        )
        .expect("live destination payment");
    });
    Ok(Some(cause))
}

/// One hour: the gap between a payout's creation and its `in_transit`.
const PAYOUT_IN_TRANSIT_MS: i64 = 3_600_000;

/// The scope's available balance per currency (ruling P6), in currency order: the sum of
/// `net` over its `available` balance transactions that no payout swept, leaving out the
/// payouts' own (`type: payout`), with those transactions in creation order.
fn available_balances(engine: &Engine) -> std::collections::BTreeMap<String, (i64, Vec<String>)> {
    let scope = engine.scope();
    let mut out: std::collections::BTreeMap<String, (i64, Vec<String>)> = Default::default();
    for o in engine
        .store()
        .in_creation_order(ObjectType::BalanceTransaction)
    {
        let s = &o.latest.state;
        let id = &o.latest.object_id;
        if o.deleted || s["status"] != "available" || s["type"] == "payout" {
            continue;
        }
        if engine.swept(scope, id) {
            continue;
        }
        let (Some(currency), Some(net)) = (s["currency"].as_str(), s["net"].as_i64()) else {
            continue;
        };
        let entry = out.entry(currency.to_string()).or_default();
        entry.0 += net;
        entry.1.push(id.clone());
    }
    out
}

/// Where the scope's payouts go (P4): a controlled account's default bank account, else a
/// `ba_` ID drawn once per scope from `generate.payout`, which no store holds.
fn payout_destination(engine: &Engine, ctx: &mut Ctx) -> String {
    if controlled(engine)
        && let Some((_, id, _)) = live_external(engine)
            .into_iter()
            .find(|(t, _, default)| *t == ObjectType::BankAccount && *default)
    {
        return id;
    }
    ctx.payout_destination
        .get_or_insert_with(|| ctx.payout_rng.id(ObjectType::BankAccount.id_prefix()))
        .clone()
}

/// Pays out every currency of the scope's available balance now (ruling P5), in currency
/// order, under one `payout` cause: for each currency whose balance is above 0, the payout's
/// balance transaction (`type: payout`, `-amount`, `available` at once), the payout
/// (`pending`; `payout.created`), the record of what it swept, and its `in_transit` an hour
/// later and its arrival at `arrival_date` as continuations. Whether it fails is drawn now,
/// from `control` for a control action, else from `generate.payout`. `None` (and no draw)
/// when no balance is above 0.
pub(super) fn pay_out(
    control: Option<&mut SimRng>,
    engine: &mut Engine,
    ctx: &mut Ctx,
) -> Option<Cause> {
    let due: Vec<(String, i64, Vec<String>)> = available_balances(engine)
        .into_iter()
        .filter(|(_, (amount, _))| *amount > 0)
        .map(|(currency, (amount, ids))| (currency, amount, ids))
        .collect();
    if due.is_empty() {
        return None;
    }
    let cause = engine.begin_action("payout");
    let destination = payout_destination(engine, ctx);
    let p = ctx.config.payout_failure_probability;
    let mut control = control;
    for (currency, amount, swept) in due {
        let created = engine.now().unix_seconds();
        let id = ctx.payments.id(ObjectType::Payout.id_prefix());
        let bt_id = ctx.payments.id(ObjectType::BalanceTransaction.id_prefix());
        let fail = match control.as_deref_mut() {
            Some(rng) => rng.chance(p),
            None => ctx.payout_rng.chance(p),
        };
        let bt = new_payout_balance_transaction(&bt_id, created, amount, &currency, &id, false);
        engine.create_obj(
            ObjectType::BalanceTransaction,
            bt_id.clone(),
            &bt,
            cause.clone(),
            &[],
        );
        let payout = new_payout(&NewPayout {
            id: &id,
            created,
            amount,
            currency: &currency,
            destination: &destination,
            balance_transaction: &bt_id,
        });
        engine.create_obj(
            ObjectType::Payout,
            id.clone(),
            &payout,
            cause.clone(),
            &["payout.created"],
        );
        engine.record_payout(&id, swept);
        let now = engine.now();
        ctx.schedule(
            now.plus_ms(PAYOUT_IN_TRANSIT_MS),
            Continuation::PayoutInTransit { id: id.clone() },
            cause.clone(),
        );
        ctx.schedule(
            SimTime(payout.arrival_date * 1000),
            Continuation::PayoutArrive { id, fail },
            cause.clone(),
        );
    }
    Some(cause)
}

/// The payout goes `in_transit` (`payout.updated`).
pub(super) fn payout_in_transit(engine: &mut Engine, id: &str, cause: &Cause) {
    engine
        .update_obj::<stripe::Payout>(
            ObjectType::Payout,
            id,
            |p| p.status = "in_transit".to_string(),
            cause.clone(),
            ChangeKind::StateChanged,
            &["payout.updated"],
        )
        .expect("live payout");
}

/// The payout arrives at its `arrival_date`: `paid` with reconciliation `completed`
/// (`payout.paid`, `payout.updated`, `payout.reconciliation_completed`), or, when `fail` was
/// drawn, `failed` with the balance transaction that returns its funds (`type:
/// payout_failure`, `+amount`, `available` at once; `payout.failed`, `payout.updated`) and
/// its bank account `errored` (`account.external_account.updated`).
pub(super) fn payout_arrive(
    engine: &mut Engine,
    ctx: &mut Ctx,
    id: &str,
    fail: bool,
    cause: &Cause,
) {
    let t = ObjectType::Payout;
    if !fail {
        engine
            .update_obj::<stripe::Payout>(
                t,
                id,
                pay_payout,
                cause.clone(),
                ChangeKind::StateChanged,
                &[
                    "payout.paid",
                    "payout.updated",
                    "payout.reconciliation_completed",
                ],
            )
            .expect("live payout");
        return;
    }
    let payout: stripe::Payout = engine.latest_obj(t, id).expect("live payout");
    let created = engine.now().unix_seconds();
    let bt_id = ctx.payments.id(ObjectType::BalanceTransaction.id_prefix());
    let bt =
        new_payout_balance_transaction(&bt_id, created, payout.amount, &payout.currency, id, true);
    engine.create_obj(
        ObjectType::BalanceTransaction,
        bt_id.clone(),
        &bt,
        cause.clone(),
        &[],
    );
    engine
        .update_obj::<stripe::Payout>(
            t,
            id,
            |p| fail_payout(p, &bt_id),
            cause.clone(),
            ChangeKind::StateChanged,
            &["payout.failed", "payout.updated"],
        )
        .expect("live payout");
    // Calibration A.29: the bank account the payout bounced from is `errored`.
    if let Some(bank) = payout
        .destination
        .clone()
        .flatten()
        .map(|d| d.id().to_string())
        && engine
            .latest(ObjectType::BankAccount, &bank)
            .is_some_and(|u| u.kind != ChangeKind::Deleted && u.state["status"] != "errored")
    {
        engine
            .update_obj::<stripe::BankAccount>(
                ObjectType::BankAccount,
                &bank,
                |b| b.status = "errored".to_string(),
                cause.clone(),
                ChangeKind::Updated,
                &["account.external_account.updated"],
            )
            .expect("live bank account");
        sync_embedded(engine, ctx.page_size, false);
    }
}
