//! One module per object type: its internal model and its descriptor (spec 6.2).

pub(crate) mod account;
pub(crate) mod charge;
pub(crate) mod checkout_session;
pub(crate) mod customer;
pub(crate) mod invoice;
pub(crate) mod invoice_item;
pub(crate) mod invoice_line_item;
pub(crate) mod invoice_payment;
pub(crate) mod payment_intent;
pub(crate) mod payment_method;
pub(crate) mod price;
pub(crate) mod product;
pub(crate) mod refund;
pub(crate) mod subscription;
pub(crate) mod subscription_item;

use crate::time::SimTime;

/// A boolean list filter value; `None` for anything but `true` and `false`.
pub(crate) fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// A `created` list filter on a time the type keeps under another name (invoice items'
/// `date`): whether `t` matches `param` = `value`, where `param` is `created` (equal) or
/// `created[gt|gte|lt|lte]` and `value` Unix seconds. `None` for any other parameter or a
/// value that is not an integer.
pub(crate) fn created_matches(param: &str, value: &str, t: SimTime) -> Option<bool> {
    let bound: i64 = value.parse().ok()?;
    let t = t.unix_seconds();
    Some(match param {
        "created" => t == bound,
        "created[gt]" => t > bound,
        "created[gte]" => t >= bound,
        "created[lt]" => t < bound,
        "created[lte]" => t <= bound,
        _ => return None,
    })
}
