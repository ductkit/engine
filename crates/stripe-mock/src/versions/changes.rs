//! The breaking changes between API versions, each undone by hand (spec section 7.5).
//!
//! A [`Change`] says which version introduced it and which object it changed, and holds
//! the function that gives an object of that type the older shape back. Rendering at a
//! version undoes every change introduced after it, newest release first, so each function
//! sees the object in the shape of the release it belongs to. A function only adds what
//! the older version had; what the older version lacks is dropped afterwards, from its
//! schema (`shape`).
//!
//! Which release introduced a change was read off the published OpenAPI spec of each
//! release (the first and last of basil, clover and dahlia).

use serde_json::{Map, Value, json};

use super::Lookup;
use crate::ObjectType;

type Object = Map<String, Value>;

/// What a change works with: the release being undone and a reader for the objects the
/// payload does not hold.
pub(crate) struct Ctx<'a, 'b> {
    lookup: &'a Lookup<'b>,
    /// The release whose changes are being undone.
    release: &'a str,
}

impl Ctx<'_, '_> {
    /// The object an expandable field names, in the shape the release being undone left
    /// it in: the expanded object itself, or the one the reader finds for its ID, with the
    /// changes of every newer release undone. (The walk undoes this release's changes in
    /// it next, and the older releases' after that.)
    fn object_of(&self, v: &Value, t: ObjectType) -> Option<Value> {
        match v {
            Value::Object(_) => Some(v.clone()),
            Value::String(id) => {
                let mut found = self.lookup.object(t, id)?.clone();
                for release in releases_after(self.release) {
                    walk(&mut found, release, self.lookup);
                }
                Some(found)
            }
            _ => None,
        }
    }
}

/// The releases with a change, introduced after `version`, newest first.
fn releases_after(version: &str) -> Vec<&'static str> {
    let mut releases: Vec<&str> = CHANGES
        .iter()
        .map(|c| c.introduced)
        .filter(|introduced| *introduced > version)
        .collect();
    releases.sort_unstable_by(|a, b| b.cmp(a));
    releases.dedup();
    releases
}

/// One breaking change.
pub(crate) struct Change {
    /// The first API version with the change.
    pub introduced: &'static str,
    /// The `object` value of the objects it changed.
    pub object: &'static str,
    /// What the newer version did.
    pub summary: &'static str,
    /// Gives `object` its shape from before the change.
    pub revert: fn(&mut Object, &Ctx),
}

/// Every breaking change the mock knows, in no particular order.
pub(crate) const CHANGES: &[Change] = &[
    Change {
        introduced: "2026-03-25.dahlia",
        object: "checkout.session",
        summary: "`ui_mode` values renamed: `hosted` to `hosted_page`, `embedded` to \
                  `embedded_page`, `custom` to `elements`",
        revert: checkout_ui_mode,
    },
    Change {
        introduced: "2025-09-30.clover",
        object: "discount",
        summary: "the embedded `coupon` replaced by `source.coupon`, an ID",
        revert: discount_coupon,
    },
    Change {
        introduced: "2025-09-30.clover",
        object: "promotion_code",
        summary: "the embedded `coupon` replaced by `promotion.coupon`, an ID",
        revert: promotion_code_coupon,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "invoice",
        summary: "`subscription`, `subscription_details` and `quote` moved under `parent`; \
                  `charge`, `payment_intent`, `paid` and `paid_out_of_band` replaced by \
                  invoice payments; `tax` and `total_tax_amounts` by `total_taxes`; \
                  `discount`, `application_fee_amount` and `transfer_data` removed",
        revert: invoice,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "line_item",
        summary: "`type`, `invoice_item`, `subscription_item`, `proration` and \
                  `proration_details` moved under `parent`; `price` under `pricing`; \
                  `tax_amounts` replaced by `taxes`; `tax_rates` and the \
                  `*_excluding_tax` amounts removed",
        revert: line_item,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "invoiceitem",
        summary: "`price`, `unit_amount` and `unit_amount_decimal` moved under `pricing`; \
                  `subscription` and `subscription_item` under `parent`",
        revert: invoice_item,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "subscription",
        summary: "`current_period_start` and `current_period_end` moved to the items; \
                  `discount` removed",
        revert: subscription,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "charge",
        summary: "`invoice` removed (an invoice names its payments instead)",
        revert: invoice_of_charge,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "payment_intent",
        summary: "`invoice` removed (an invoice names its payments instead)",
        revert: invoice_of_payment_intent,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "credit_note",
        summary: "`refund` replaced by `refunds`; `tax_amounts` by `total_taxes`",
        revert: credit_note,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "credit_note_line_item",
        summary: "`tax_amounts` replaced by `taxes`; the `*_excluding_tax` amounts removed",
        revert: credit_note_line_item,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "checkout.session",
        summary: "`shipping_details` moved under `collected_information`",
        revert: checkout_shipping_details,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "price",
        summary: "`recurring.aggregate_usage` removed with legacy usage-based billing",
        revert: price_aggregate_usage,
    },
    Change {
        introduced: "2025-03-31.basil",
        object: "subscription_schedule",
        summary: "a phase's `coupon` removed",
        revert: schedule_phase_coupon,
    },
];

/// Undoes, in `v` and every object nested in it, each change introduced after `target`,
/// newest release first. An object is changed before the objects inside it, so a change
/// reads its children in the newer shape; objects a change embeds are changed in turn. An
/// event's `data` is not entered.
pub(crate) fn revert(v: &mut Value, target: &str, lookup: &Lookup) {
    for release in releases_after(target) {
        walk(v, release, lookup);
    }
}

fn walk(v: &mut Value, release: &str, lookup: &Lookup) {
    match v {
        Value::Array(items) => items.iter_mut().for_each(|i| walk(i, release, lookup)),
        Value::Object(m) => {
            let kind = m.get("object").and_then(Value::as_str).map(str::to_string);
            if let Some(kind) = &kind {
                let ctx = Ctx { lookup, release };
                for change in CHANGES {
                    if change.introduced == release && change.object == kind {
                        (change.revert)(m, &ctx);
                    }
                }
            }
            for (key, child) in m.iter_mut() {
                if kind.as_deref() == Some("event") && key == "data" {
                    continue;
                }
                walk(child, release, lookup);
            }
        }
        _ => {}
    }
}

/// The ID an expandable field holds: the string, or an expanded object's `id`.
fn id_of(v: &Value) -> Option<&str> {
    v.as_str().or_else(|| v.get("id")?.as_str())
}

/// `v[key]`, or `null`.
fn get<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key).unwrap_or(&Value::Null)
}

/// The older tax amounts (`tax_amounts`, `total_tax_amounts`) of the newer `taxes` or
/// `total_taxes`. `not_available`, the reason of a tax from a manual tax rate, was `null`.
fn tax_amounts(taxes: &Value) -> Value {
    let amounts = taxes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tax| tax.pointer("/tax_rate_details/tax_rate").is_some())
        .map(|tax| {
            let reason = get(tax, "taxability_reason");
            json!({
                "amount": get(tax, "amount"),
                "inclusive": get(tax, "tax_behavior") == "inclusive",
                "tax_rate": tax["tax_rate_details"]["tax_rate"],
                "taxability_reason": if reason == "not_available" { &Value::Null } else { reason },
                "taxable_amount": get(tax, "taxable_amount"),
            })
        })
        .collect();
    Value::Array(amounts)
}

/// The sum of the inclusive taxes in `taxes`.
fn inclusive_tax(taxes: &Value) -> i64 {
    taxes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tax| get(tax, "tax_behavior") == "inclusive")
        .filter_map(|tax| tax.get("amount")?.as_i64())
        .sum()
}

/// `amount / quantity` as Stripe writes a decimal amount: at most 12 decimals, no trailing
/// zeros. `None` for a quantity that is not positive.
fn per_unit(amount: i64, quantity: i64) -> Option<String> {
    if quantity <= 0 {
        return None;
    }
    const SCALE: i128 = 1_000_000_000_000;
    let scaled = i128::from(amount) * SCALE / i128::from(quantity);
    let (whole, fraction) = (scaled / SCALE, (scaled % SCALE).abs());
    let sign = if scaled < 0 && whole == 0 { "-" } else { "" };
    if fraction == 0 {
        return Some(format!("{sign}{whole}"));
    }
    let digits = format!("{fraction:012}");
    Some(format!("{sign}{whole}.{}", digits.trim_end_matches('0')))
}

fn checkout_ui_mode(m: &mut Object, _: &Ctx) {
    let older = match m.get("ui_mode").and_then(Value::as_str) {
        Some("hosted_page") => "hosted",
        Some("embedded_page") => "embedded",
        // `form` came later still; a session with its own form was `custom`.
        Some("elements" | "form") => "custom",
        _ => return,
    };
    m.insert("ui_mode".into(), Value::from(older));
}

/// The coupon `source` names (`source.coupon` or `promotion.coupon`), as an object.
fn coupon_of(source: Option<&Value>, ctx: &Ctx) -> Option<Value> {
    ctx.object_of(source?.get("coupon")?, ObjectType::Coupon)
}

fn discount_coupon(m: &mut Object, ctx: &Ctx) {
    if let Some(coupon) = coupon_of(m.get("source"), ctx) {
        m.insert("coupon".into(), coupon);
    }
}

fn promotion_code_coupon(m: &mut Object, ctx: &Ctx) {
    if let Some(coupon) = coupon_of(m.get("promotion"), ctx) {
        m.insert("coupon".into(), coupon);
    }
}

/// The one discount of `discounts` as an object; `null` for none or several (the older
/// `discount` field was "not populated if there are multiple discounts").
fn single_discount(discounts: Option<&Value>, ctx: &Ctx) -> Value {
    match discounts.and_then(Value::as_array).map(Vec::as_slice) {
        Some([only]) => ctx
            .object_of(only, ObjectType::Discount)
            .unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

fn invoice(m: &mut Object, ctx: &Ctx) {
    let parent = m.get("parent").cloned().unwrap_or(Value::Null);
    let subscription = get(&parent, "subscription_details");
    m.insert(
        "subscription".into(),
        get(subscription, "subscription").clone(),
    );
    m.insert(
        "subscription_details".into(),
        if subscription.is_object() {
            json!({ "metadata": get(subscription, "metadata") })
        } else {
            Value::Null
        },
    );
    m.insert(
        "quote".into(),
        get(get(&parent, "quote_details"), "quote").clone(),
    );

    // The payment intent an invoice had was the one of its default payment; its charge
    // that intent's latest.
    let id = m.get("id").and_then(Value::as_str).unwrap_or_default();
    let payments = ctx
        .lookup
        .children(ObjectType::InvoicePayment, "invoice", id);
    let payment = payments
        .iter()
        .rev()
        .find(|p| get(p, "is_default") == &Value::Bool(true))
        .or(payments.last());
    let intent = payment
        .and_then(|p| p.pointer("/payment/payment_intent"))
        .and_then(id_of);
    let intent_object = intent.and_then(|pi| ctx.lookup.object(ObjectType::PaymentIntent, pi));
    let charge = intent_object.and_then(|pi| id_of(get(pi, "latest_charge")));
    m.insert("payment_intent".into(), json!(intent));
    m.insert("charge".into(), json!(charge));
    // An invoice's intent took its Connect routing from the invoice.
    let routing = |field: &str| intent_object.map_or(&Value::Null, |pi| get(pi, field));
    m.insert(
        "application_fee_amount".into(),
        routing("application_fee_amount").clone(),
    );
    let transfer = routing("transfer_data");
    m.insert(
        "transfer_data".into(),
        if transfer.is_object() {
            json!({ "amount": get(transfer, "amount"), "destination": get(transfer, "destination") })
        } else {
            Value::Null
        },
    );
    let paid = m.get("status").and_then(Value::as_str) == Some("paid");
    m.insert("paid".into(), Value::Bool(paid));
    // The mock never marks an invoice paid outside Stripe.
    m.insert("paid_out_of_band".into(), Value::Bool(false));

    let taxes = m.get("total_taxes").cloned().unwrap_or(Value::Null);
    let amounts = tax_amounts(&taxes);
    let total: i64 = amounts
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["amount"].as_i64())
        .sum();
    let any = amounts.as_array().is_some_and(|a| !a.is_empty());
    m.insert("tax".into(), if any { json!(total) } else { Value::Null });
    m.insert("total_tax_amounts".into(), amounts);

    let discount = single_discount(m.get("discounts"), ctx);
    m.insert("discount".into(), discount);
}

fn line_item(m: &mut Object, ctx: &Ctx) {
    let parent = m.get("parent").cloned().unwrap_or(Value::Null);
    let from_item = get(&parent, "invoice_item_details");
    let from_subscription = get(&parent, "subscription_item_details");
    let details = if from_subscription.is_object() {
        from_subscription
    } else {
        from_item
    };
    // A proration was an invoice item, though it names its subscription item too.
    let prorated = get(details, "proration") == &Value::Bool(true);
    let kind = if from_subscription.is_object() && !prorated {
        "subscription"
    } else {
        "invoiceitem"
    };
    m.insert("type".into(), Value::from(kind));
    for field in ["invoice_item", "subscription_item"] {
        // Neither may be `null` in the older schema: absent when there is none.
        if let Some(id) = details.get(field).filter(|v| !v.is_null()) {
            m.insert(field.into(), id.clone());
        }
    }
    m.insert(
        "proration".into(),
        Value::Bool(get(details, "proration") == &Value::Bool(true)),
    );
    let proration_details = get(details, "proration_details");
    m.insert(
        "proration_details".into(),
        if proration_details.is_object() {
            json!({ "credited_items": get(proration_details, "credited_items") })
        } else {
            Value::Null
        },
    );

    let pricing = m.get("pricing").cloned().unwrap_or(Value::Null);
    let price = pricing
        .pointer("/price_details/price")
        .and_then(|p| ctx.object_of(p, ObjectType::Price))
        .unwrap_or(Value::Null);
    m.insert("price".into(), price);

    let taxes = m.get("taxes").cloned().unwrap_or(Value::Null);
    m.insert("tax_amounts".into(), tax_amounts(&taxes));
    // Tax rates set on the line itself; the mock's taxes come from the invoice's defaults.
    m.insert("tax_rates".into(), json!([]));
    let amount = m.get("amount").and_then(Value::as_i64);
    let inclusive = inclusive_tax(&taxes);
    m.insert(
        "amount_excluding_tax".into(),
        json!(amount.map(|a| a - inclusive)),
    );
    let unit = if inclusive == 0 {
        get(&pricing, "unit_amount_decimal").clone()
    } else {
        let quantity = m.get("quantity").and_then(Value::as_i64).unwrap_or(0);
        json!(amount.and_then(|a| per_unit(a - inclusive, quantity)))
    };
    m.insert("unit_amount_excluding_tax".into(), unit);
}

fn invoice_item(m: &mut Object, ctx: &Ctx) {
    let pricing = m.get("pricing").cloned().unwrap_or(Value::Null);
    let price = pricing
        .pointer("/price_details/price")
        .and_then(|p| ctx.object_of(p, ObjectType::Price))
        .unwrap_or(Value::Null);
    m.insert("price".into(), price);
    let decimal = get(&pricing, "unit_amount_decimal").clone();
    // `unit_amount` was `null` for an amount with a fraction of a cent.
    let whole = decimal.as_str().and_then(|d| d.parse::<i64>().ok());
    m.insert("unit_amount".into(), json!(whole));
    m.insert("unit_amount_decimal".into(), decimal);

    let parent = m.get("parent").cloned().unwrap_or(Value::Null);
    let details = get(&parent, "subscription_details");
    m.insert("subscription".into(), get(details, "subscription").clone());
    // Not nullable in the older schema: absent when there is none.
    if let Some(item) = details.get("subscription_item").filter(|v| !v.is_null()) {
        m.insert("subscription_item".into(), item.clone());
    }
}

fn subscription(m: &mut Object, ctx: &Ctx) {
    // Every item of a subscription shared one period.
    let items: Vec<&Value> = m
        .get("items")
        .and_then(|items| items.get("data"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let bound = |field: &str| -> Vec<i64> {
        items
            .iter()
            .filter_map(|i| i.get(field)?.as_i64())
            .collect()
    };
    let start = bound("current_period_start").into_iter().min();
    let end = bound("current_period_end").into_iter().max();
    if let (Some(start), Some(end)) = (start, end) {
        m.insert("current_period_start".into(), json!(start));
        m.insert("current_period_end".into(), json!(end));
    }
    let discount = single_discount(m.get("discounts"), ctx);
    m.insert("discount".into(), discount);
}

fn invoice_of_charge(m: &mut Object, ctx: &Ctx) {
    let invoice = m
        .get("payment_intent")
        .and_then(id_of)
        .and_then(|pi| ctx.lookup.invoice_of_intent(pi));
    m.insert("invoice".into(), json!(invoice));
}

fn invoice_of_payment_intent(m: &mut Object, ctx: &Ctx) {
    let invoice = m
        .get("id")
        .and_then(Value::as_str)
        .and_then(|pi| ctx.lookup.invoice_of_intent(pi));
    m.insert("invoice".into(), json!(invoice));
}

fn credit_note(m: &mut Object, _: &Ctx) {
    let refund = m
        .get("refunds")
        .and_then(Value::as_array)
        .and_then(|refunds| refunds.iter().find_map(|r| id_of(r.get("refund")?)))
        .map(str::to_string);
    m.insert("refund".into(), json!(refund));
    let taxes = m.get("total_taxes").cloned().unwrap_or(Value::Null);
    m.insert("tax_amounts".into(), tax_amounts(&taxes));
}

fn credit_note_line_item(m: &mut Object, _: &Ctx) {
    let taxes = m.get("taxes").cloned().unwrap_or(Value::Null);
    m.insert("tax_amounts".into(), tax_amounts(&taxes));
    let amount = m.get("amount").and_then(Value::as_i64);
    let inclusive = inclusive_tax(&taxes);
    m.insert(
        "amount_excluding_tax".into(),
        json!(amount.map(|a| a - inclusive)),
    );
    let unit = if inclusive == 0 {
        m.get("unit_amount_decimal").cloned().unwrap_or(Value::Null)
    } else {
        let quantity = m.get("quantity").and_then(Value::as_i64).unwrap_or(0);
        json!(amount.and_then(|a| per_unit(a - inclusive, quantity)))
    };
    m.insert("unit_amount_excluding_tax".into(), unit);
}

fn checkout_shipping_details(m: &mut Object, _: &Ctx) {
    let collected = m
        .get("collected_information")
        .and_then(|c| c.get("shipping_details"))
        .filter(|s| s.is_object());
    let shipping = match collected {
        Some(s) => json!({ "address": get(s, "address"), "name": get(s, "name") }),
        None => Value::Null,
    };
    m.insert("shipping_details".into(), shipping);
}

fn price_aggregate_usage(m: &mut Object, _: &Ctx) {
    if let Some(recurring) = m.get_mut("recurring").and_then(Value::as_object_mut) {
        // Only legacy metered prices had a value; the mock has none.
        recurring.insert("aggregate_usage".into(), Value::Null);
    }
}

fn schedule_phase_coupon(m: &mut Object, _: &Ctx) {
    let phases = m.get_mut("phases").and_then(Value::as_array_mut);
    for phase in phases.into_iter().flatten() {
        if let Some(phase) = phase.as_object_mut() {
            // Deprecated in favour of `discounts` well before; the mock's phases use those.
            phase.insert("coupon".into(), Value::Null);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACACIA: &str = "2025-02-24.acacia";

    fn reverted(mut v: Value, target: &str) -> Value {
        revert(&mut v, target, &Lookup::detached());
        v
    }

    #[test]
    fn only_changes_after_the_target_are_undone() {
        let session = json!({"object": "checkout.session", "ui_mode": "hosted_page"});
        // Dahlia has the rename already; clover and older do not.
        assert_eq!(
            reverted(session.clone(), "2026-08-26.dahlia")["ui_mode"],
            "hosted_page"
        );
        assert_eq!(
            reverted(session.clone(), "2026-02-25.clover")["ui_mode"],
            "hosted"
        );
        let old = reverted(session, ACACIA);
        assert_eq!(old["ui_mode"], "hosted");
        assert_eq!(old["shipping_details"], Value::Null);
        // The clover change is undone for basil, the basil ones are not.
        let discount = json!({
            "object": "discount",
            "source": {"type": "coupon", "coupon": {"object": "coupon", "id": "OFF"}},
        });
        assert_eq!(
            reverted(discount, "2025-08-27.basil")["coupon"]["id"],
            "OFF"
        );
        let invoice = json!({"object": "invoice", "status": "paid"});
        assert!(reverted(invoice, "2025-08-27.basil").get("paid").is_none());
    }

    #[test]
    fn every_change_names_a_release_after_the_oldest_version() {
        for c in CHANGES {
            assert!(
                c.introduced > ACACIA && c.introduced <= crate::PINNED_API_VERSION,
                "{}: {}",
                c.object,
                c.introduced
            );
            assert!(!c.summary.is_empty());
        }
    }

    #[test]
    fn an_invoice_gets_its_older_fields_back() {
        let v = reverted(
            json!({
                "object": "invoice", "id": "in_1", "status": "paid",
                "parent": {
                    "type": "subscription_details", "quote_details": null,
                    "subscription_details": {"subscription": "sub_1", "metadata": {"k": "v"}},
                },
                "discounts": [],
                "total_taxes": [
                    {"amount": 240, "tax_behavior": "exclusive", "taxable_amount": 4797,
                     "taxability_reason": "not_available", "type": "tax_rate_details",
                     "tax_rate_details": {"tax_rate": "txr_1"}},
                    {"amount": 10, "tax_behavior": "inclusive", "taxable_amount": 100,
                     "taxability_reason": "standard_rated", "type": "tax_rate_details",
                     "tax_rate_details": {"tax_rate": "txr_2"}},
                ],
                "lines": {"object": "list", "data": [{
                    "object": "line_item", "id": "il_1", "amount": 1000, "quantity": 3,
                    "parent": {
                        "type": "subscription_item_details", "invoice_item_details": null,
                        "subscription_item_details": {
                            "invoice_item": null, "proration": true,
                            "proration_details": {"credited_items": null},
                            "subscription": "sub_1", "subscription_item": "si_1",
                        },
                    },
                    "pricing": {
                        "type": "price_details", "unit_amount_decimal": "333.5",
                        "price_details": {"price": "price_1", "product": "prod_1"},
                    },
                    "taxes": [{"amount": 100, "tax_behavior": "inclusive",
                               "taxable_amount": 900, "taxability_reason": "standard_rated",
                               "type": "tax_rate_details",
                               "tax_rate_details": {"tax_rate": "txr_2"}}],
                }]},
            }),
            ACACIA,
        );
        assert_eq!(v["subscription"], "sub_1");
        assert_eq!(v["subscription_details"], json!({"metadata": {"k": "v"}}));
        assert_eq!(v["quote"], Value::Null);
        assert_eq!(v["paid"], true);
        assert_eq!(v["paid_out_of_band"], false);
        assert_eq!(v["tax"], 250);
        assert_eq!(
            v["total_tax_amounts"],
            json!([
                {"amount": 240, "inclusive": false, "tax_rate": "txr_1",
                 "taxability_reason": null, "taxable_amount": 4797},
                {"amount": 10, "inclusive": true, "tax_rate": "txr_2",
                 "taxability_reason": "standard_rated", "taxable_amount": 100},
            ])
        );
        assert_eq!(v["discount"], Value::Null);
        // Nothing to look the payment up in: no payment intent, no charge.
        assert_eq!(v["payment_intent"], Value::Null);
        assert_eq!(v["charge"], Value::Null);
        let line = &v["lines"]["data"][0];
        // A proration was an invoice item that names its subscription item.
        assert_eq!(line["type"], "invoiceitem");
        assert_eq!(line["subscription_item"], "si_1");
        assert!(line.get("invoice_item").is_none());
        assert_eq!(line["proration"], true);
        assert_eq!(line["proration_details"], json!({"credited_items": null}));
        assert_eq!(line["amount_excluding_tax"], 900);
        assert_eq!(line["unit_amount_excluding_tax"], "300");
        assert_eq!(line["tax_rates"], json!([]));
        // No payment, so no Connect routing either.
        assert_eq!(v["application_fee_amount"], Value::Null);
        assert_eq!(v["transfer_data"], Value::Null);
    }

    #[test]
    fn a_subscription_line_that_is_no_proration() {
        let v = reverted(
            json!({"object": "line_item", "id": "il_1", "amount": 500, "quantity": 1,
                   "parent": {"type": "subscription_item_details",
                              "subscription_item_details": {
                                  "invoice_item": null, "proration": false,
                                  "proration_details": null, "subscription_item": "si_1"}},
                   "pricing": {"unit_amount_decimal": "500"}, "taxes": []}),
            ACACIA,
        );
        assert_eq!(v["type"], "subscription");
        assert_eq!(v["proration"], false);
        assert_eq!(v["proration_details"], Value::Null);
        assert_eq!(v["amount_excluding_tax"], 500);
        assert_eq!(v["unit_amount_excluding_tax"], "500");
        assert_eq!(v["price"], Value::Null);
    }

    #[test]
    fn a_checkout_session_in_every_older_wording() {
        for (new, old) in [
            ("hosted_page", "hosted"),
            ("embedded_page", "embedded"),
            ("elements", "custom"),
        ] {
            let session = json!({"object": "checkout.session", "ui_mode": new});
            assert_eq!(reverted(session, ACACIA)["ui_mode"], old);
        }
        let address = json!({"city": "Berlin", "country": "DE"});
        let v = reverted(
            json!({"object": "checkout.session", "ui_mode": "hosted_page",
                   "collected_information": {"business_name": null, "shipping_details": {
                       "address": address, "name": "A. Buyer"}}}),
            ACACIA,
        );
        assert_eq!(
            v["shipping_details"],
            json!({"address": address, "name": "A. Buyer"})
        );
    }

    #[test]
    fn a_schedule_phase_and_a_price_get_their_retired_fields() {
        let v = reverted(
            json!({"object": "subscription_schedule",
                   "phases": [{"discounts": []}, {"discounts": []}]}),
            ACACIA,
        );
        for phase in v["phases"].as_array().unwrap() {
            assert_eq!(phase.get("coupon"), Some(&Value::Null));
        }
        let price = json!({"object": "price", "recurring": {"interval": "month"}});
        let v = reverted(price, ACACIA);
        assert_eq!(v["recurring"].get("aggregate_usage"), Some(&Value::Null));
        // A one-time price has no `recurring` to put it in.
        let v = reverted(json!({"object": "price", "recurring": null}), ACACIA);
        assert_eq!(v["recurring"], Value::Null);
    }

    #[test]
    fn an_invoice_without_tax_or_parent() {
        let v = reverted(
            json!({"object": "invoice", "id": "in_1", "status": "open", "parent": null,
                   "total_taxes": [], "discounts": ["di_1", "di_2"]}),
            ACACIA,
        );
        assert_eq!(v["subscription"], Value::Null);
        assert_eq!(v["subscription_details"], Value::Null);
        assert_eq!(v["tax"], Value::Null);
        assert_eq!(v["total_tax_amounts"], json!([]));
        assert_eq!(v["paid"], false);
        assert_eq!(v["discount"], Value::Null);
    }

    #[test]
    fn a_subscription_takes_its_period_from_its_items() {
        let v = reverted(
            json!({
                "object": "subscription",
                "discounts": [{"object": "discount", "id": "di_1",
                               "source": {"type": "coupon", "coupon": "OFF"}}],
                "items": {"object": "list", "data": [
                    {"object": "subscription_item", "current_period_start": 10,
                     "current_period_end": 20},
                    {"object": "subscription_item", "current_period_start": 10,
                     "current_period_end": 20},
                ]},
            }),
            ACACIA,
        );
        assert_eq!(v["current_period_start"], 10);
        assert_eq!(v["current_period_end"], 20);
        assert_eq!(v["discount"]["id"], "di_1");
    }

    #[test]
    fn an_invoice_item_and_a_credit_note() {
        let item = reverted(
            json!({
                "object": "invoiceitem",
                "pricing": {"type": "price_details", "unit_amount_decimal": "12.5",
                            "price_details": {"price": {"object": "price", "id": "price_1",
                                                        "recurring": {"interval": "month"}}}},
                "parent": {"type": "subscription_details",
                           "subscription_details": {"subscription": "sub_1",
                                                    "subscription_item": null}},
            }),
            ACACIA,
        );
        assert_eq!(item["unit_amount"], Value::Null);
        assert_eq!(item["unit_amount_decimal"], "12.5");
        assert_eq!(item["subscription"], "sub_1");
        assert!(item.get("subscription_item").is_none());
        // The embedded price is changed in turn.
        assert!(item["price"]["recurring"].get("aggregate_usage").is_some());
        assert_eq!(item["price"]["recurring"]["aggregate_usage"], Value::Null);

        let note = reverted(
            json!({
                "object": "credit_note", "total_taxes": [],
                "refunds": [{"refund": "re_1", "amount_refunded": 5, "type": "refund"}],
                "lines": {"object": "list", "data": [{
                    "object": "credit_note_line_item", "amount": 500, "taxes": [],
                    "unit_amount_decimal": "250", "quantity": 2,
                }]},
            }),
            ACACIA,
        );
        assert_eq!(note["refund"], "re_1");
        assert_eq!(note["tax_amounts"], json!([]));
        let line = &note["lines"]["data"][0];
        assert_eq!(line["amount_excluding_tax"], 500);
        assert_eq!(line["unit_amount_excluding_tax"], "250");
    }

    #[test]
    fn an_events_data_is_not_entered() {
        let v = reverted(
            json!({"object": "event", "data": {"object": {"object": "invoice", "status": "paid"}}}),
            ACACIA,
        );
        assert!(v["data"]["object"].get("paid").is_none());
    }

    #[test]
    fn decimals_per_unit() {
        assert_eq!(per_unit(900, 3).as_deref(), Some("300"));
        assert_eq!(per_unit(1000, 3).as_deref(), Some("333.333333333333"));
        assert_eq!(per_unit(5, 2).as_deref(), Some("2.5"));
        assert_eq!(per_unit(-5, 2).as_deref(), Some("-2.5"));
        assert_eq!(per_unit(5, 0), None);
    }
}
