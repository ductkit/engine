//! Resources, their table and their routes (design section 6).

use std::borrow::Cow;
use std::fmt;
use std::sync::OnceLock;

use ductkit_stripe_schema::ApiVersion;

use ApiVersion::{Acacia, Dahlia, Endive};

/// A Stripe resource that the client can read.
///
/// To add a resource, add one variant here and one entry in the table of [`Resource::spec`].
/// The test `tests/table.rs` checks each entry against the spec of each supported version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Resource {
    Customer,
    Product,
    Price,
    Subscription,
    SubscriptionItem,
    Invoice,
    InvoiceItem,
    InvoicePayment,
    PaymentIntent,
    Charge,
    Refund,
    PaymentMethod,
    CheckoutSession,
    Event,
    Account,
}

/// The entry of a resource in the static table (design section 6.1).
#[derive(Debug, PartialEq, Eq)]
pub struct ResourceSpec {
    /// The `object` value, for example `checkout.session`.
    pub object: &'static str,
    /// The list route, for example `/v1/invoices`. None if the resource has no list.
    pub list: Option<&'static str>,
    /// The parent of the list route, if the route has one, for example `customer` for
    /// `/v1/customers/{id}/payment_methods`. `ListParams::parent` gives its ID.
    pub list_parent: Option<&'static str>,
    /// The retrieve route, for example `/v1/invoices/{id}`. None if it has none.
    pub retrieve: Option<&'static str>,
    /// The filters of the list, beyond the pagination and `created`.
    pub filters: &'static [Filter],
    /// True if the list takes `created`.
    pub created_filter: bool,
    /// Each list object in the object, at each version (design section 7).
    pub lists: &'static [ListField],
    /// The versions that have this resource.
    pub versions: &'static [ApiVersion],
    /// The platform account only (for example `/v1/accounts`).
    pub platform_only: bool,
    /// False if the client returns the objects as Stripe sent them, with no completion of
    /// lists and no check of design section 7.1. Only `event` has false (section 7.4).
    pub complete_lists: bool,
}

/// A filter of a list.
#[derive(Debug, PartialEq, Eq)]
pub struct Filter {
    pub name: &'static str,
    /// True if the list requires it.
    pub required: bool,
    /// The versions that have it.
    pub versions: &'static [ApiVersion],
    /// The `param` that Stripe names when the object of the filter does not exist, if it is
    /// not `name`. For example, the filter `subscription` of `/v1/invoices` has `id`
    /// (mock calibration T.21).
    pub error_param: Option<&'static str>,
}

/// A list object in an object.
#[derive(Debug, PartialEq, Eq)]
pub struct ListField {
    /// The path of the list in the object, with dots for a nested object, for example
    /// `lines` or `amount_details.line_items`.
    pub path: &'static str,
    pub mode: ListMode,
    /// The versions that have it.
    pub versions: &'static [ApiVersion],
    /// The route of the list's `url`, for example `/v1/invoices/{id}/lines` or
    /// `/v1/subscription_items?subscription={id}` (design section 6.3). None for a `Skip`
    /// list. These routes make the table of the known sub-list routes.
    pub route: Option<&'static str>,
}

/// How the client gets a list complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListMode {
    /// Stripe sends the list. The client completes it.
    Sent,
    /// Stripe sends the list only when the request expands it. The client expands it and
    /// completes it.
    Expand,
    /// Stripe sends the list only when the request expands it. The client does not expand it,
    /// for the reason given.
    Skip(&'static str),
}

const ALL: &[ApiVersion] = &[Acacia, Dahlia, Endive];
const FROM_DAHLIA: &[ApiVersion] = &[Dahlia, Endive];

const fn f(name: &'static str) -> Filter {
    Filter {
        name,
        required: false,
        versions: ALL,
        error_param: None,
    }
}

const fn f_from_dahlia(name: &'static str) -> Filter {
    Filter {
        name,
        required: false,
        versions: FROM_DAHLIA,
        error_param: None,
    }
}

const fn spec(object: &'static str, list: &'static str, retrieve: &'static str) -> ResourceSpec {
    ResourceSpec {
        object,
        list: Some(list),
        list_parent: None,
        retrieve: Some(retrieve),
        filters: &[],
        created_filter: true,
        lists: &[],
        versions: ALL,
        platform_only: false,
        complete_lists: true,
    }
}

static CUSTOMER: ResourceSpec = ResourceSpec {
    filters: &[f("email"), f("test_clock")],
    lists: &[
        ListField {
            path: "sources",
            mode: ListMode::Skip("deprecated; payment methods are listed through their customer"),
            versions: ALL,
            route: None,
        },
        ListField {
            path: "subscriptions",
            mode: ListMode::Skip("subscriptions are their own resource"),
            versions: ALL,
            route: None,
        },
        ListField {
            path: "tax_ids",
            mode: ListMode::Expand,
            versions: ALL,
            route: Some("/v1/customers/{id}/tax_ids"),
        },
    ],
    ..spec("customer", "/v1/customers", "/v1/customers/{id}")
};

static PRODUCT: ResourceSpec = ResourceSpec {
    filters: &[f("active"), f("ids"), f("shippable"), f("url")],
    ..spec("product", "/v1/products", "/v1/products/{id}")
};

static PRICE: ResourceSpec = ResourceSpec {
    filters: &[
        f("active"),
        f("currency"),
        f("lookup_keys"),
        f("product"),
        f("recurring"),
        f("type"),
    ],
    ..spec("price", "/v1/prices", "/v1/prices/{id}")
};

static SUBSCRIPTION: ResourceSpec = ResourceSpec {
    filters: &[
        f("automatic_tax"),
        f("collection_method"),
        f("current_period_end"),
        f("current_period_start"),
        f("customer"),
        f_from_dahlia("customer_account"),
        f("price"),
        f("status"),
        f("test_clock"),
    ],
    lists: &[ListField {
        path: "items",
        mode: ListMode::Sent,
        versions: ALL,
        route: Some("/v1/subscription_items?subscription={id}"),
    }],
    ..spec(
        "subscription",
        "/v1/subscriptions",
        "/v1/subscriptions/{id}",
    )
};

static SUBSCRIPTION_ITEM: ResourceSpec = ResourceSpec {
    filters: &[Filter {
        required: true,
        ..f("subscription")
    }],
    created_filter: false,
    ..spec(
        "subscription_item",
        "/v1/subscription_items",
        "/v1/subscription_items/{id}",
    )
};

static INVOICE: ResourceSpec = ResourceSpec {
    filters: &[
        f("collection_method"),
        f("customer"),
        f_from_dahlia("customer_account"),
        f("due_date"),
        f("status"),
        Filter {
            error_param: Some("id"),
            ..f("subscription")
        },
    ],
    lists: &[
        ListField {
            path: "lines",
            mode: ListMode::Sent,
            versions: ALL,
            route: Some("/v1/invoices/{id}/lines"),
        },
        ListField {
            path: "payments",
            mode: ListMode::Expand,
            versions: FROM_DAHLIA,
            route: Some("/v1/invoice_payments?invoice={id}"),
        },
    ],
    ..spec("invoice", "/v1/invoices", "/v1/invoices/{id}")
};

static INVOICE_ITEM: ResourceSpec = ResourceSpec {
    filters: &[
        f("customer"),
        f_from_dahlia("customer_account"),
        f("invoice"),
        f("pending"),
    ],
    ..spec("invoiceitem", "/v1/invoiceitems", "/v1/invoiceitems/{id}")
};

static INVOICE_PAYMENT: ResourceSpec = ResourceSpec {
    filters: &[
        f_from_dahlia("invoice"),
        f_from_dahlia("payment"),
        f_from_dahlia("status"),
    ],
    versions: FROM_DAHLIA,
    ..spec(
        "invoice_payment",
        "/v1/invoice_payments",
        "/v1/invoice_payments/{id}",
    )
};

static PAYMENT_INTENT: ResourceSpec = ResourceSpec {
    filters: &[f("customer"), f_from_dahlia("customer_account")],
    lists: &[ListField {
        path: "amount_details.line_items",
        mode: ListMode::Expand,
        versions: FROM_DAHLIA,
        route: Some("/v1/payment_intents/{id}/amount_details_line_items"),
    }],
    ..spec(
        "payment_intent",
        "/v1/payment_intents",
        "/v1/payment_intents/{id}",
    )
};

static CHARGE: ResourceSpec = ResourceSpec {
    filters: &[f("customer"), f("payment_intent"), f("transfer_group")],
    lists: &[ListField {
        path: "refunds",
        mode: ListMode::Expand,
        versions: ALL,
        route: Some("/v1/charges/{id}/refunds"),
    }],
    ..spec("charge", "/v1/charges", "/v1/charges/{id}")
};

static REFUND: ResourceSpec = ResourceSpec {
    filters: &[f("charge"), f("payment_intent")],
    ..spec("refund", "/v1/refunds", "/v1/refunds/{id}")
};

static PAYMENT_METHOD: ResourceSpec = ResourceSpec {
    list_parent: Some("customer"),
    filters: &[f("allow_redisplay"), f("type")],
    created_filter: false,
    ..spec(
        "payment_method",
        "/v1/customers/{id}/payment_methods",
        "/v1/payment_methods/{id}",
    )
};

static CHECKOUT_SESSION: ResourceSpec = ResourceSpec {
    filters: &[
        f("customer"),
        f_from_dahlia("customer_account"),
        f("customer_details"),
        f("payment_intent"),
        f("payment_link"),
        f("status"),
        f("subscription"),
    ],
    lists: &[ListField {
        path: "line_items",
        mode: ListMode::Expand,
        versions: ALL,
        route: Some("/v1/checkout/sessions/{id}/line_items"),
    }],
    ..spec(
        "checkout.session",
        "/v1/checkout/sessions",
        "/v1/checkout/sessions/{id}",
    )
};

static EVENT: ResourceSpec = ResourceSpec {
    filters: &[f("delivery_success"), f("type"), f("types")],
    complete_lists: false,
    ..spec("event", "/v1/events", "/v1/events/{id}")
};

static ACCOUNT: ResourceSpec = ResourceSpec {
    lists: &[ListField {
        path: "external_accounts",
        mode: ListMode::Sent,
        versions: ALL,
        route: Some("/v1/accounts/{id}/external_accounts"),
    }],
    platform_only: true,
    ..spec("account", "/v1/accounts", "/v1/accounts/{id}")
};

impl Resource {
    /// Each resource, in the order of the enum.
    pub const ALL: [Resource; 15] = [
        Resource::Customer,
        Resource::Product,
        Resource::Price,
        Resource::Subscription,
        Resource::SubscriptionItem,
        Resource::Invoice,
        Resource::InvoiceItem,
        Resource::InvoicePayment,
        Resource::PaymentIntent,
        Resource::Charge,
        Resource::Refund,
        Resource::PaymentMethod,
        Resource::CheckoutSession,
        Resource::Event,
        Resource::Account,
    ];

    /// The entry of the resource in the static table.
    pub fn spec(self) -> &'static ResourceSpec {
        match self {
            Resource::Customer => &CUSTOMER,
            Resource::Product => &PRODUCT,
            Resource::Price => &PRICE,
            Resource::Subscription => &SUBSCRIPTION,
            Resource::SubscriptionItem => &SUBSCRIPTION_ITEM,
            Resource::Invoice => &INVOICE,
            Resource::InvoiceItem => &INVOICE_ITEM,
            Resource::InvoicePayment => &INVOICE_PAYMENT,
            Resource::PaymentIntent => &PAYMENT_INTENT,
            Resource::Charge => &CHARGE,
            Resource::Refund => &REFUND,
            Resource::PaymentMethod => &PAYMENT_METHOD,
            Resource::CheckoutSession => &CHECKOUT_SESSION,
            Resource::Event => &EVENT,
            Resource::Account => &ACCOUNT,
        }
    }

    /// The resource whose `object` value is `object`.
    pub fn from_object(object: &str) -> Option<Resource> {
        Resource::ALL
            .into_iter()
            .find(|r| r.spec().object == object)
    }
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.spec().object)
    }
}

impl ResourceSpec {
    /// True if the resource exists at `version`.
    pub fn has_version(&self, version: ApiVersion) -> bool {
        self.versions.contains(&version)
    }

    /// The filter named `name` at `version`.
    pub fn filter(&self, name: &str, version: ApiVersion) -> Option<&'static Filter> {
        self.filters
            .iter()
            .find(|f| f.name == name && f.versions.contains(&version))
    }

    /// The lists of the object at `version`.
    pub fn lists_at(&self, version: ApiVersion) -> impl Iterator<Item = &'static ListField> {
        self.lists
            .iter()
            .filter(move |l| l.versions.contains(&version))
    }
}

/// Each known sub-list route: the `route` of each `ListField` of the table, once each.
pub(crate) fn sub_list_routes() -> Vec<&'static str> {
    let mut routes: Vec<&'static str> = Resource::ALL
        .into_iter()
        .flat_map(|r| r.spec().lists.iter().filter_map(|l| l.route))
        .collect();
    routes.sort_unstable();
    routes.dedup();
    routes
}

/// The path of a route, with no query: `/v1/subscription_items` for
/// `/v1/subscription_items?subscription={id}`. The limit key uses it (design section 4.4).
pub fn route_path(route: &str) -> &str {
    route.split_once('?').map_or(route, |(path, _)| path)
}

/// The name of a filter before its first `[`, if the name is valid: lower-case letters,
/// digits and `_`, then zero or more parts in brackets of the same characters, for example
/// `payment[payment_intent]` or `lookup_keys[]`.
pub(crate) fn base_name(name: &str) -> Option<&str> {
    let word = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    let (base, mut rest) = name.split_at(name.find('[').unwrap_or(name.len()));
    if base.is_empty() || !word(base) {
        return None;
    }
    while !rest.is_empty() {
        let inner = rest.strip_prefix('[')?;
        let end = inner.find(']')?;
        if !word(&inner[..end]) {
            return None;
        }
        rest = &inner[end + 1..];
    }
    Some(base)
}

/// The route of the `url` of a sub-list (design section 6.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UrlRoute {
    /// The route, for example `/v1/subscription_items?subscription={id}`. Borrowed if the
    /// route is in the table of the known sub-list routes.
    pub route: Cow<'static, str>,
}

impl UrlRoute {
    pub(crate) fn known(&self) -> Option<&'static str> {
        match self.route {
            Cow::Borrowed(r) => Some(r),
            Cow::Owned(_) => None,
        }
    }
}

/// A known route, split for the match.
struct KnownRoute {
    route: &'static str,
    segments: Vec<&'static str>,
    keys: Vec<&'static str>,
}

fn known_routes() -> &'static [KnownRoute] {
    static ROUTES: OnceLock<Vec<KnownRoute>> = OnceLock::new();
    ROUTES.get_or_init(|| {
        sub_list_routes()
            .into_iter()
            .map(|route| {
                let (path, query) = route.split_once('?').unwrap_or((route, ""));
                let mut keys: Vec<&'static str> = query_pairs(query).map(|(k, _)| k).collect();
                keys.sort_unstable();
                KnownRoute {
                    route,
                    segments: path.split('/').collect(),
                    keys,
                }
            })
            .collect()
    })
}

/// Finds the route of a sub-list `url`: in the table of the known routes by the path and the
/// names of the query keys, or else a route made by the fallback rule. The fallback rule
/// replaces each segment that is one of `ids` (the IDs of the objects above the list), raw or
/// percent-encoded (in upper or lower case), with `{id}`, and keeps the other segments. It does not guess which
/// segments are IDs. It does not compare the empty segment and `v1` at the start. A custom ID
/// that is equal to a word of the path (for example a product `parts`) also replaces that
/// word; the only effect is the name of the route.
pub(crate) fn match_url(url: &str, ids: &[String]) -> UrlRoute {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let segments: Vec<&str> = path.split('/').collect();
    let mut keys: Vec<&str> = query_pairs(query).map(|(k, _)| k).collect();
    keys.sort_unstable();
    for known in known_routes() {
        let path_matches = known.segments.len() == segments.len()
            && known
                .segments
                .iter()
                .zip(&segments)
                .all(|(r, s)| (is_placeholder(r) && !s.is_empty()) || r == s);
        if path_matches && known.keys == keys {
            return UrlRoute {
                route: Cow::Borrowed(known.route),
            };
        }
    }
    let mut route: String = segments
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if i >= 2
                && ids
                    .iter()
                    .any(|id| id == s || decode_segment(s).as_deref() == Some(id))
            {
                "{id}"
            } else {
                s
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    if !query.is_empty() {
        let pairs: Vec<String> = query_pairs(query)
            .map(|(k, _)| format!("{k}={{value}}"))
            .collect();
        route.push('?');
        route.push_str(&pairs.join("&"));
    }
    UrlRoute {
        route: Cow::Owned(route),
    }
}

/// The segment with each `%XX` escape decoded, in upper or lower case. `None` if it has
/// no escape, an escape that is not valid, or bytes that are not UTF-8.
fn decode_segment(segment: &str) -> Option<String> {
    if !segment.contains('%') {
        return None;
    }
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn is_placeholder(segment: &str) -> bool {
    segment.starts_with('{') && segment.ends_with('}')
}

/// The pairs of a query, with no decoding.
pub(crate) fn query_pairs(query: &str) -> impl Iterator<Item = (&str, &str)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
}

/// Percent-encodes each byte except letters, digits, `-`, `.`, `_` and `~` (design
/// section 5).
pub(crate) fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
