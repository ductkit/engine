//! The subscription's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::{SubStatus, Subscription};
use crate::registry::{
    CursorRule, DeleteStyle, Embedded, ExpandPath, ListEndpoint, Lookup, Model, Object, ObjectType,
    Order, TypeDescriptor,
};
use crate::types::subscription_item::SubscriptionItem;
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::Subscription,
    object: "subscription",
    prefix: "sub_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/subscriptions/{id}"),
    list: Some(ListEndpoint {
        path: "/v1/subscriptions",
        required: &[],
        created: true,
        // An unknown `customer` or `price` is 400, and before a cursor (calibration T.21, T.23).
        lookups: &[
            Lookup {
                param: "customer",
                ty: ObjectType::Customer,
                error_param: "customer",
                not_found: false,
                deleted_missing: false,
            },
            Lookup {
                param: "price",
                ty: ObjectType::Price,
                error_param: "price",
                not_found: false,
                deleted_missing: false,
            },
        ],
        parent_first: true,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    sublists: &[],
    filters: &["customer", "price", "status"],
    filter,
    filter_value,
    // The list hides canceled subscriptions unless `status` says otherwise (calibration
    // H.3). That it shows `incomplete_expired` ones is assumed (spec 9.2).
    default_visible: |o| sub(o).status != SubStatus::Canceled,
    default_unless: &["status"],
    has_created: true,
    embedded: &[Embedded {
        field: "items",
        child: ObjectType::SubscriptionItem,
        // Creation order: T.16 saw an added item last; the order of the earlier items was
        // not read, so the rest is assumed (spec 9.2).
        order: Order::CreationAsc,
        includable: false,
        by: None,
        // Every item, not cut at the page: calibration T.16 (12 items, endive); more items
        // and the other versions assumed.
        paged: false,
    }],
    expand: &[
        ExpandPath {
            path: "customer",
            target: Some(ObjectType::Customer),
        },
        ExpandPath {
            path: "latest_invoice",
            target: Some(ObjectType::Invoice),
        },
        ExpandPath {
            path: "default_payment_method",
            target: Some(ObjectType::PaymentMethod),
        },
        // The mock does not model Connect applications, sources, setup intents, schedules or
        // test clocks, and never sets `on_behalf_of`: always null.
        ExpandPath {
            path: "application",
            target: None,
        },
        ExpandPath {
            path: "default_source",
            target: None,
        },
        ExpandPath {
            path: "on_behalf_of",
            target: None,
        },
        // The mock models no discounts: always empty, so expanding it is a no-op
        // (calibration T.12 for an invoice's).
        ExpandPath {
            path: "discounts",
            target: None,
        },
        ExpandPath {
            path: "pending_setup_intent",
            target: None,
        },
        ExpandPath {
            path: "schedule",
            target: None,
        },
        ExpandPath {
            path: "test_clock",
            target: None,
        },
    ],
    // A subscription ends in a status and stays retrievable (calibration I.6).
    delete: DeleteStyle::Never,
    events: &[
        "customer.subscription.created",
        "customer.subscription.updated",
        "customer.subscription.deleted",
    ],
    scope_object: false,
};

fn sub(o: &Object) -> &Subscription {
    Subscription::of(o).expect("subscription descriptor applied to another type")
}

/// The `status` filter's values (the spec's list); `all` and `ended` are not statuses.
const STATUSES: &[&str] = &[
    "active",
    "all",
    "canceled",
    "ended",
    "incomplete",
    "incomplete_expired",
    "past_due",
    "paused",
    "trialing",
    "unpaid",
];

fn status_name(s: SubStatus) -> &'static str {
    match s {
        SubStatus::Incomplete => "incomplete",
        SubStatus::IncompleteExpired => "incomplete_expired",
        SubStatus::Active => "active",
        SubStatus::PastDue => "past_due",
        SubStatus::Canceled => "canceled",
    }
}

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        "status" => STATUSES.contains(&value),
        // IDs: free text.
        "customer" | "price" => !value.is_empty(),
        _ => false,
    }
}

fn filter(view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let s = sub(o);
    if !filter_value(param, value) {
        return None;
    }
    Some(match param {
        "customer" => s.customer == value,
        // Any of its live items bills the price.
        "price" => view
            .children(
                ObjectType::Subscription,
                &s.id,
                ObjectType::SubscriptionItem,
            )
            .iter()
            .filter_map(|i| SubscriptionItem::of(i.state()))
            .any(|i| i.price == value),
        // `status=ended` is assumed to list both final statuses (spec 9.2).
        "status" => match value {
            "all" => true,
            "ended" => s.status.ended(),
            v => status_name(s.status) == v,
        },
        _ => panic!("subscription has no list filter {param:?}"),
    })
}
