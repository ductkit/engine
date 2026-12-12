//! The Checkout session's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::{CheckoutSession, CsStatus};
use crate::registry::{
    CursorRule, DeleteStyle, ExpandPath, ListEndpoint, Lookup, Model, Object, ObjectType,
    TypeDescriptor,
};
use crate::types::created_matches;
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::CheckoutSession,
    object: "checkout.session",
    prefix: "cs_test_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/checkout/sessions/{id}"),
    // `created` is a filter on the session's own `created`, not on its first truth entry:
    // with silent changes off a session is first written when it completes or expires, after
    // the time it opened, which its `created` keeps (see `flows::checkout`).
    list: Some(ListEndpoint {
        path: "/v1/checkout/sessions",
        required: &[],
        created: false,
        // `customer` naming no customer, or a deleted one, is 400 (calibration T.21, T.22); an
        // unknown `payment_intent` or `subscription` lists nothing (T.21).
        lookups: &[Lookup {
            param: "customer",
            ty: ObjectType::Customer,
            error_param: "customer",
            not_found: false,
            deleted_missing: true,
        }],
        parent_first: false,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    sublists: &[],
    filters: &[
        "customer",
        "payment_intent",
        "subscription",
        "status",
        "created",
    ],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[
        ExpandPath {
            path: "customer",
            target: Some(ObjectType::Customer),
        },
        ExpandPath {
            path: "payment_intent",
            target: Some(ObjectType::PaymentIntent),
        },
        ExpandPath {
            path: "subscription",
            target: Some(ObjectType::Subscription),
        },
        ExpandPath {
            path: "invoice",
            target: Some(ObjectType::Invoice),
        },
        // The mock makes no payment links and no setup-mode sessions: always null.
        ExpandPath {
            path: "payment_link",
            target: None,
        },
        ExpandPath {
            path: "setup_intent",
            target: None,
        },
    ],
    // Ends `complete` or `expired` and stays retrievable.
    delete: DeleteStyle::Never,
    events: &["checkout.session.completed", "checkout.session.expired"],
    scope_object: false,
};

/// The `status` filter's value.
fn status(value: &str) -> Option<CsStatus> {
    match value {
        "open" => Some(CsStatus::Open),
        "complete" => Some(CsStatus::Complete),
        "expired" => Some(CsStatus::Expired),
        _ => None,
    }
}

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        "status" => status(value).is_some(),
        // IDs: free text.
        "customer" | "payment_intent" | "subscription" => !value.is_empty(),
        p if p == "created" || p.starts_with("created[") => {
            created_matches(p, value, crate::time::SimTime(0)).is_some()
        }
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let s = CheckoutSession::of(o).expect("checkout session filter applied to another type");
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "customer" => Some(s.customer == value),
        "payment_intent" => Some(s.payment_intent.as_deref() == Some(value)),
        "subscription" => Some(s.subscription.as_deref() == Some(value)),
        "status" => status(value).map(|st| s.status == st),
        p => created_matches(p, value, s.created),
    }
}
