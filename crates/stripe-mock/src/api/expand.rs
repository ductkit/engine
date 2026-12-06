//! `expand[]` for billing relations (spec section 7.3).

use serde_json::Value;

use crate::api::resources::View;
use crate::api::{ApiError, mark_rendered, request_version};
use crate::engine::Scope;
use crate::model::embedded::embedded_list;
use crate::model::invoice::payments_url;
use crate::model::payments::refunds_url;
use crate::versions::{self, ApiVersion, Lookup};
use crate::{ChangeKind, ObjectType};

/// Deepest expansion, counting the segments other than `data`.
const MAX_DEPTH: usize = 4;

/// Paths a retrieve of `t` may expand; lists take the same paths after `data.`.
pub(crate) fn allowed(t: ObjectType) -> &'static [&'static str] {
    match t {
        ObjectType::Subscription => &[
            "customer",
            "default_payment_method",
            "latest_invoice",
            "items.data.price.product",
            "schedule",
            "discounts",
            "pending_setup_intent",
            "application",
            "default_source",
            "on_behalf_of",
        ],
        ObjectType::Invoice => &[
            "customer",
            "default_payment_method",
            "parent.subscription_details.subscription",
            "payments",
            "discounts",
            "application",
            "default_source",
            "latest_revision",
            "on_behalf_of",
        ],
        ObjectType::Customer => &[
            "invoice_settings.default_payment_method",
            "discount.promotion_code",
            "discount.source.coupon",
            "default_source",
        ],
        ObjectType::Price => &["product"],
        ObjectType::SubscriptionItem => &["price.product", "discounts"],
        // Reached through an invoice's `lines` sub-list (`data.discounts`). A deleted
        // discount stays its ID: `line_item.discounts` allows neither the tombstone nor
        // `null` (see `lookup`).
        ObjectType::InvoiceLineItem => &["discounts", "subscription"],
        ObjectType::Product => &["default_price"],
        // `application`, `on_behalf_of`, `default_source` and `latest_revision` are always
        // `null` (no Connect application is named, nothing is charged on behalf of an
        // account, legacy sources and invoice revisions are not modelled); Stripe accepts
        // their expand, so the mock does.
        ObjectType::PaymentIntent => &[
            "customer",
            "latest_charge",
            "payment_method",
            "application",
            "on_behalf_of",
        ],
        ObjectType::Charge => &[
            "balance_transaction",
            "customer",
            "failure_balance_transaction",
            "payment_intent",
            "refunds",
            "transfer",
            "application_fee",
            "source_transfer",
            "transfer_data.destination",
            "application",
            "on_behalf_of",
        ],
        ObjectType::Refund => &[
            "balance_transaction",
            "charge",
            "customer",
            "failure_balance_transaction",
            "payment_intent",
            "payment_method",
            "source_transfer_reversal",
            "transfer_reversal",
            "application",
        ],
        ObjectType::Dispute => &["charge", "payment_intent"],
        ObjectType::BalanceTransaction => &["source"],
        ObjectType::PaymentMethod => &["customer"],
        ObjectType::SetupIntent => &["customer", "payment_method", "application", "on_behalf_of"],
        ObjectType::CheckoutSession => &[
            "customer",
            "invoice",
            "payment_intent",
            "setup_intent",
            "subscription",
        ],
        ObjectType::InvoicePayment => &["invoice"],
        // The modelled targets only: `reversals` and `refunds` are lists the object
        // carries, and `application`, `fee_source` and the sub-objects are not types.
        ObjectType::Transfer => &[
            "balance_transaction",
            "destination",
            "destination_payment",
            "source_transaction",
        ],
        ObjectType::TransferReversal => &[
            "balance_transaction",
            "destination_payment_refund",
            "source_refund",
            "transfer",
        ],
        ObjectType::ApplicationFee => &[
            "account",
            "balance_transaction",
            "charge",
            "originating_transaction",
        ],
        ObjectType::FeeRefund => &["balance_transaction", "fee"],
        ObjectType::Payout => &[
            "application_fee",
            "balance_transaction",
            "destination",
            "failure_balance_transaction",
            "original_payout",
            "reversed_by",
        ],
        // `account` is a platform-scope object (see `foreign_scope`).
        ObjectType::BankAccount | ObjectType::Card => &["account", "customer"],
        // Phase 9 ruling Q10.
        ObjectType::PromotionCode => &["customer", "promotion.coupon"],
        ObjectType::InvoiceItem => &["customer", "invoice", "discounts"],
        ObjectType::CreditNote => &["customer", "invoice"],
        ObjectType::SubscriptionSchedule => &["customer", "subscription", "application"],
        ObjectType::Account
        | ObjectType::Person
        | ObjectType::Coupon
        | ObjectType::Discount
        | ObjectType::CreditNoteLineItem
        | ObjectType::TaxRate => &[],
    }
}

fn invalid(message: String) -> ApiError {
    ApiError::bad_request(message, None, Some("expand"))
}

/// Checks that no path is deeper than Stripe expands.
fn validate_depth(paths: &[String]) -> Result<(), ApiError> {
    for path in paths {
        if path.split('.').filter(|s| *s != "data").count() > MAX_DEPTH {
            return Err(invalid(
                "You cannot expand more than 4 levels of a property.".to_string(),
            ));
        }
    }
    Ok(())
}

/// Checks every path against what `t` (or a list of `t`) can expand.
fn validate(t: ObjectType, paths: &[String], list: bool) -> Result<(), ApiError> {
    validate_depth(paths)?;
    for path in paths {
        let inner = if list {
            path.strip_prefix("data.")
        } else {
            Some(path.as_str())
        };
        if !inner.is_some_and(|p| allowed(t).contains(&p)) {
            return Err(invalid(format!(
                "This property cannot be expanded ({path})."
            )));
        }
    }
    Ok(())
}

/// The type an ID names. The longest matching `prefix_` wins, so `cs_test_...` is a checkout
/// session even though prefixes could contain underscores.
fn type_of_id(id: &str) -> Option<ObjectType> {
    // A destination payment (`py_`) is a charge in the account, its refund (`pyr_`) a refund.
    // Neither is a type of its own.
    for (prefix, t) in [("pyr_", ObjectType::Refund), ("py_", ObjectType::Charge)] {
        if id.starts_with(prefix) {
            return Some(t);
        }
    }
    // A coupon has no prefix, so its IDs are recognized only by the field naming them (see
    // `apply`).
    ObjectType::ALL
        .into_iter()
        .filter(|t| !t.id_prefix().is_empty())
        .filter(|t| {
            id.strip_prefix(t.id_prefix())
                .is_some_and(|rest| rest.starts_with('_'))
        })
        .max_by_key(|t| t.id_prefix().len())
}

/// The object an ID names, as expansion shows it: a deleted customer is its
/// stub, other deleted objects are `null`, unknown IDs and disconnected accounts stay
/// strings. `field` is the segment naming the ID: a `coupon` field names a coupon, whose
/// ID has no prefix (phase 9 ruling Q10). `parent` is the type of the object holding it.
fn lookup(
    view: &View,
    id: &str,
    field: &str,
    parent: Option<ObjectType>,
    foreign: Option<Scope>,
) -> Option<Value> {
    let t = type_of_id(id).or((field == "coupon").then_some(ObjectType::Coupon))?;
    // A foreign scope is read at the view's own time; an account that has disconnected is
    // out of reach, so its objects stay IDs.
    let other;
    let view = match foreign {
        Some(scope) => {
            if let Some(acct) = &scope
                && !view.engine.account_meta(acct).is_some_and(|m| m.connected)
            {
                return None;
            }
            other = View {
                scope,
                ..view.clone()
            };
            &other
        }
        None => view,
    };
    let u = view.state(view.store().get(t, id)?)?;
    // A disconnected account is out of the platform's reach like its scope (above), so it
    // stays an ID: no field naming an account (`transfer.destination`,
    // `transfer_data.destination`, `application_fee.account`) is nullable.
    if u.kind == ChangeKind::Deleted && t == ObjectType::Account {
        return None;
    }
    // No field naming a coupon allows `deleted_coupon` or `null`, so a deleted coupon stays
    // an ID.
    if u.kind == ChangeKind::Deleted && t == ObjectType::Coupon {
        return None;
    }
    // Only `invoice.discounts` allows `deleted_discount`, the tombstone (phase 9 ruling
    // Q2). The other `discounts` (subscription, subscription item, invoice item and line
    // item) allow neither it nor
    // `null`, so there a deleted discount stays an ID, as a deleted coupon does.
    if u.kind == ChangeKind::Deleted && t == ObjectType::Discount {
        return (parent == Some(ObjectType::Invoice)).then(|| u.state.clone());
    }
    // A deleted customer's payment methods still name it (calibration A.3), and
    // `payment_method.customer` allows no `deleted_customer`: the ID stays.
    if u.kind == ChangeKind::Deleted
        && t == ObjectType::Customer
        && parent == Some(ObjectType::PaymentMethod)
    {
        return None;
    }
    if u.kind == ChangeKind::Deleted && t != ObjectType::Customer {
        return Some(Value::Null);
    }
    Some(u.state.clone())
}

/// An includable list field of `parent` (absent unless expanded, as Stripe serves
/// `charge.refunds` and `invoice.payments`), built from the store: refunds newest first,
/// invoice payments in creation order, the first `nested_list_page_size` of them.
fn includable(view: &View, parent: &Value, field: &str) -> Option<Value> {
    let id = parent["id"].as_str()?;
    let (t, key, newest_first, url) = match (parent["object"].as_str()?, field) {
        ("charge", "refunds") => (ObjectType::Refund, "charge", true, refunds_url(id)),
        ("invoice", "payments") => (
            ObjectType::InvoicePayment,
            "invoice",
            false,
            payments_url(id),
        ),
        _ => return None,
    };
    let mut items: Vec<Value> = view
        .store()
        .children(t, key, id)
        .into_iter()
        .filter_map(|o| view.listed(o))
        .map(|u| u.state.clone())
        .collect();
    if newest_first {
        items.reverse();
    }
    Some(
        serde_json::to_value(embedded_list(&items, view.page_size, &url))
            .expect("a list serializes"),
    )
}

/// The scope a path of `obj` (an object of type `t`) resolves in when it is not the view's
/// own (phase 8 ruling P2): the destination payment of a transfer lives in the destination
/// account, an application fee's charge in the account it was taken from, and a direct
/// charge's fee, source transfer and transfer reversal on the platform. `None` is the
/// view's scope; `Some(None)` is the platform.
///
/// A sibling the same request expanded first is an object by now, so its `id` is read.
pub(crate) fn foreign_scope(view: &View, t: ObjectType, obj: &Value, path: &str) -> Option<Scope> {
    let account = |field: &str| id_of(&obj[field]).map(|a| Some(a.to_string()));
    match (t, path) {
        (ObjectType::Transfer, "destination_payment") => account("destination"),
        (ObjectType::TransferReversal, "destination_payment_refund") => {
            let transfer = id_of(&obj["transfer"])?;
            let u = view.state(view.store().get(ObjectType::Transfer, transfer)?)?;
            id_of(&u.state["destination"]).map(|a| Some(a.to_string()))
        }
        (ObjectType::ApplicationFee, "charge") => account("account"),
        // (Calibration H.14: a `py_` payment's `source_transfer` does not expand from the
        // account; it stays an ID.)
        (ObjectType::Charge, "application_fee")
        | (ObjectType::Refund, "source_transfer_reversal")
        // An external account names its account, which lives on the platform.
        | (ObjectType::BankAccount | ObjectType::Card, "account") => Some(None),
        _ => None,
    }
}

/// The ID an expandable field holds: the string itself, or an expanded object's `id`.
fn id_of(v: &Value) -> Option<&str> {
    v.as_str().or_else(|| v["id"].as_str())
}

/// The type an object's `object` field names.
fn type_of_object(v: &Value) -> Option<ObjectType> {
    let name = v["object"].as_str()?;
    ObjectType::ALL.into_iter().find(|t| t.as_str() == name)
}

fn apply(view: &View, v: &mut Value, segs: &[&str]) {
    let Some((first, rest)) = segs.split_first() else {
        return;
    };
    if *first == "data"
        && let Some(items) = v.get_mut("data").and_then(Value::as_array_mut)
    {
        for item in items {
            apply(view, item, rest);
        }
        return;
    }
    if v.get(*first).is_none()
        && let Some(list) = includable(view, v, first)
    {
        v[*first] = list;
    }
    // `foreign_scope` reads sibling fields of the parent, so it is decided before the child
    // is borrowed.
    let parent = type_of_object(v);
    let foreign = match v.get(*first).and_then(Value::as_str) {
        Some(_) => parent.and_then(|t| foreign_scope(view, t, v, first)),
        None => None,
    };
    let Some(child) = v.get_mut(*first) else {
        return;
    };
    // A list of IDs (`discounts`): each one expands as a field of its own would.
    if let Some(items) = child.as_array_mut() {
        for item in items {
            if let Some(id) = item.as_str()
                && let Some(found) = lookup(view, id, first, parent, foreign.clone())
            {
                *item = found;
            }
            apply(view, item, rest);
        }
        return;
    }
    if let Some(id) = child.as_str()
        && let Some(found) = lookup(view, id, first, parent, foreign)
    {
        *child = found;
    }
    apply(view, child, rest);
}

/// Expands `paths` in `obj`, an object of type `t` or a list of them, and renders the
/// result at the request's API version (spec section 7.5).
///
/// At an older version, a path the mock expands at the pinned version is expanded there,
/// before rendering. A path only the older version has (`invoice.charge`, say) names a
/// field that exists after rendering, so it is expanded then: each ID on the path becomes
/// its object, rendered at the version. Any other path is refused as at the pinned version.
pub(crate) fn expand(
    view: &View,
    t: ObjectType,
    obj: &mut Value,
    paths: &[String],
) -> Result<(), ApiError> {
    let list = obj["object"] == "list";
    let version = request_version();
    let Some(shape) = version.shape() else {
        validate(t, paths, list)?;
        for path in paths {
            let segs: Vec<&str> = path.split('.').collect();
            apply(view, obj, &segs);
        }
        return Ok(());
    };
    let older_only = |path: &String| {
        let inner = if list {
            path.strip_prefix("data.")
        } else {
            Some(path.as_str())
        };
        inner.is_some_and(|p| {
            !allowed(t).contains(&p)
                && shape.expandable(t.as_str(), &p.split('.').collect::<Vec<_>>())
        })
    };
    let (late, early): (Vec<String>, Vec<String>) = paths.iter().cloned().partition(older_only);
    validate(t, &early, list)?;
    validate_depth(&late)?;
    for path in &early {
        let segs: Vec<&str> = path.split('.').collect();
        apply(view, obj, &segs);
    }
    let reader = view.lookup();
    versions::render(obj, version, &reader);
    for path in &late {
        let segs: Vec<&str> = path.split('.').collect();
        apply_late(view, version, &reader, obj, &segs);
    }
    mark_rendered();
    Ok(())
}

/// Expands `segs` in `v`, which is already in the shape of `version`: each ID on the path
/// becomes its object, rendered at `version`.
fn apply_late(view: &View, version: ApiVersion, reader: &Lookup, v: &mut Value, segs: &[&str]) {
    let Some((first, rest)) = segs.split_first() else {
        return;
    };
    if *first == "data"
        && let Some(items) = v.get_mut("data").and_then(Value::as_array_mut)
    {
        for item in items {
            apply_late(view, version, reader, item, rest);
        }
        return;
    }
    let parent = type_of_object(v);
    let Some(child) = v.get_mut(*first) else {
        return;
    };
    let resolve = |item: &mut Value| {
        if let Some(id) = item.as_str()
            && let Some(mut found) = lookup(view, id, first, parent, None)
        {
            versions::render(&mut found, version, reader);
            *item = found;
        }
    };
    if let Some(items) = child.as_array_mut() {
        for item in items {
            resolve(item);
            apply_late(view, version, reader, item, rest);
        }
        return;
    }
    resolve(child);
    apply_late(view, version, reader, child, rest);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::rng::RngStreams;
    use crate::{Config, SimTime};
    use serde_json::json;

    fn engine() -> Engine {
        let c = Config::from_toml_str("").unwrap();
        Engine::new(SimTime(1_767_225_600_000), &c, &RngStreams::new(c.seed))
    }

    fn view(e: &Engine) -> View<'_> {
        View {
            engine: e,
            at: None,
            scope: None,
            page_size: 10,
        }
    }

    fn discount(id: &str) -> Value {
        json!({"id": id, "object": "discount", "customer": "cus_1", "subscription": null})
    }

    /// `discounts` holds IDs: each expands, a deleted discount to its `deleted_discount`
    /// tombstone (phase 9 ruling Q2), and an unknown one stays an ID.
    #[test]
    fn id_arrays_expand_each_id() {
        let mut e = engine();
        e.create_json_for_test(ObjectType::Discount, "di_1", discount("di_1"));
        e.create_json_for_test(ObjectType::Discount, "di_2", discount("di_2"));
        let mut tombstone = discount("di_2");
        tombstone["deleted"] = json!(true);
        let cause = e.begin_action("t");
        e.delete(ObjectType::Discount, "di_2", &tombstone, cause, &[])
            .unwrap();
        let mut inv = json!({"id": "in_1", "object": "invoice",
                             "discounts": ["di_1", "di_2", "di_nope"]});
        expand(
            &view(&e),
            ObjectType::Invoice,
            &mut inv,
            &["discounts".to_string()],
        )
        .unwrap();
        assert_eq!(
            inv["discounts"],
            json!([discount("di_1"), tombstone, "di_nope"])
        );
        // `subscription.discounts` has no `deleted_discount` alternative: the ID stays.
        let mut sub = json!({"id": "sub_1", "object": "subscription",
                             "discounts": ["di_1", "di_2"]});
        expand(
            &view(&e),
            ObjectType::Subscription,
            &mut sub,
            &["discounts".to_string()],
        )
        .unwrap();
        assert_eq!(sub["discounts"], json!([discount("di_1"), "di_2"]));
    }

    /// A `coupon` field resolves its unprefixed ID; a deleted coupon stays an ID.
    #[test]
    fn coupon_fields_resolve_unprefixed_ids() {
        let mut e = engine();
        let coupon = |id: &str| json!({"id": id, "object": "coupon", "valid": true});
        e.create_json_for_test(ObjectType::Coupon, "ABCDEFGH", coupon("ABCDEFGH"));
        e.create_json_for_test(ObjectType::Coupon, "ZYXWVUTS", coupon("ZYXWVUTS"));
        let cause = e.begin_action("t");
        e.delete(
            ObjectType::Coupon,
            "ZYXWVUTS",
            &json!({"deleted": true, "id": "ZYXWVUTS", "object": "coupon"}),
            cause,
            &[],
        )
        .unwrap();
        let promo = |coupon: &str| {
            json!({"id": "promo_1", "object": "promotion_code",
                   "promotion": {"coupon": coupon, "type": "coupon"}})
        };
        let paths = ["promotion.coupon".to_string()];
        let mut live = promo("ABCDEFGH");
        expand(&view(&e), ObjectType::PromotionCode, &mut live, &paths).unwrap();
        assert_eq!(live["promotion"]["coupon"], coupon("ABCDEFGH"));
        let mut gone = promo("ZYXWVUTS");
        expand(&view(&e), ObjectType::PromotionCode, &mut gone, &paths).unwrap();
        assert_eq!(gone["promotion"]["coupon"], "ZYXWVUTS");
        // Elsewhere an unprefixed string is not a coupon.
        let mut cus = json!({"id": "cus_1", "object": "customer",
                             "discount": {"promotion_code": "ABCDEFGH"}});
        expand(
            &view(&e),
            ObjectType::Customer,
            &mut cus,
            &["discount.promotion_code".to_string()],
        )
        .unwrap();
        assert_eq!(cus["discount"]["promotion_code"], "ABCDEFGH");
    }

    #[test]
    fn py_and_pyr_ids_resolve_by_prefix() {
        assert_eq!(type_of_id("py_1Nabc"), Some(ObjectType::Charge));
        assert_eq!(type_of_id("pyr_1Nabc"), Some(ObjectType::Refund));
        assert_eq!(type_of_id("py1"), None);
    }

    #[test]
    fn ids_resolve_by_longest_prefix() {
        assert_eq!(
            type_of_id("cs_test_a1B2"),
            Some(ObjectType::CheckoutSession)
        );
        assert_eq!(type_of_id("cus_1"), Some(ObjectType::Customer));
        assert_eq!(type_of_id("in_1"), Some(ObjectType::Invoice));
        assert_eq!(type_of_id("inpay_1"), Some(ObjectType::InvoicePayment));
        assert_eq!(type_of_id("pi_1"), Some(ObjectType::PaymentIntent));
        assert_eq!(type_of_id("tr_1"), Some(ObjectType::Transfer));
        assert_eq!(type_of_id("trr_1"), Some(ObjectType::TransferReversal));
        assert_eq!(type_of_id("fee_1"), Some(ObjectType::ApplicationFee));
        assert_eq!(type_of_id("fr_1"), Some(ObjectType::FeeRefund));
        assert_eq!(type_of_id("po_1"), Some(ObjectType::Payout));
        assert_eq!(type_of_id("ba_1"), Some(ObjectType::BankAccount));
        assert_eq!(type_of_id("card_1"), Some(ObjectType::Card));
        assert_eq!(type_of_id("person_1"), Some(ObjectType::Person));
        assert_eq!(type_of_id("promo_1"), Some(ObjectType::PromotionCode));
        assert_eq!(type_of_id("di_1"), Some(ObjectType::Discount));
        assert_eq!(type_of_id("ii_1"), Some(ObjectType::InvoiceItem));
        assert_eq!(type_of_id("cn_1"), Some(ObjectType::CreditNote));
        assert_eq!(type_of_id("cnli_1"), Some(ObjectType::CreditNoteLineItem));
        assert_eq!(type_of_id("txr_1"), Some(ObjectType::TaxRate));
        assert_eq!(
            type_of_id("sub_sched_1"),
            Some(ObjectType::SubscriptionSchedule)
        );
        assert_eq!(type_of_id("sub_1"), Some(ObjectType::Subscription));
        // Coupons have no prefix; only a `coupon` field resolves them.
        assert_eq!(type_of_id("ABCDEFGH"), None);
        assert_eq!(type_of_id("_ABCDEFG"), None);
        assert_eq!(type_of_id("cs_live_1"), None);
        assert_eq!(type_of_id("nope"), None);
    }
}
