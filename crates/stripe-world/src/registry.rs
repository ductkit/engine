//! The type registry: every object type, its internal model and its descriptor.

use ductkit_stripe_schema::ApiVersion;

use crate::id::AccountId;
use crate::types::{
    self, account::Account, charge::Charge, checkout_session::CheckoutSession, customer::Customer,
    invoice::Invoice, invoice_item::InvoiceItem, invoice_line_item::InvoiceLineItem,
    invoice_payment::InvoicePayment, payment_intent::PaymentIntent, payment_method::PaymentMethod,
    price::Price, product::Product, refund::Refund, subscription::Subscription,
    subscription_item::SubscriptionItem,
};
use crate::view::View;

/// Every object type of the mock (spec 5.1).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ObjectType {
    Customer,
    Product,
    Price,
    Subscription,
    SubscriptionItem,
    Invoice,
    InvoiceLineItem,
    InvoiceItem,
    PaymentIntent,
    Charge,
    Refund,
    PaymentMethod,
    InvoicePayment,
    CheckoutSession,
    Account,
}

/// One object: its scope, type and ID.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ObjectKey {
    pub scope: AccountId,
    pub ty: ObjectType,
    pub id: String,
}

/// The internal state of one object. Version-neutral: never rendered JSON.
/// One variant per registered type.
// The variants differ in size as the types do; each truth entry holds one, and boxing them
// would buy little.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq, Debug)]
pub enum Object {
    Customer(Customer),
    Product(Product),
    Price(Price),
    Subscription(Subscription),
    SubscriptionItem(SubscriptionItem),
    Invoice(Invoice),
    InvoiceLineItem(InvoiceLineItem),
    InvoiceItem(InvoiceItem),
    PaymentIntent(PaymentIntent),
    Charge(Charge),
    Refund(Refund),
    PaymentMethod(PaymentMethod),
    InvoicePayment(InvoicePayment),
    CheckoutSession(CheckoutSession),
    Account(Account),
}

/// An internal model struct of one type.
pub trait Model: Clone + Into<Object> {
    const TYPE: ObjectType;
    fn of(o: &Object) -> Option<&Self>;
}

/// What the rest of the mock knows about one type (spec 6.2).
pub struct TypeDescriptor {
    pub ty: ObjectType,
    /// The Stripe `object` value.
    pub object: &'static str,
    pub prefix: &'static str,
    pub parent: Option<Parent>,
    /// The first API version that has the type.
    pub since: ApiVersion,
    /// E.g. `/v1/customers/{id}`.
    pub retrieve: Option<&'static str>,
    pub list: Option<ListEndpoint>,
    pub sublists: &'static [SubList],
    /// The list filters. `created` here is a filter that reads a field other than the
    /// object's `created` (invoice items' `date`); its parameters are `created` and
    /// `created[gt|gte|lt|lte]`. A filter whose spec parameter is an object (invoice
    /// payments' `payment`) takes its keys: `payment[type]`, `payment[payment_intent]`.
    pub filters: &'static [&'static str],
    /// Whether the object, as `view` sees the world, matches list filter `param` = `value`;
    /// `None`: bad value. The view serves filters on linked objects (a subscription's
    /// `price` is its items').
    pub filter: fn(&View, &Object, param: &str, value: &str) -> Option<bool>,
    /// Whether `value` is acceptable for list filter `param`, judged without an object, so
    /// a list refuses a bad value even when it has nothing to list. Shares its value parsing
    /// with `filter`.
    pub filter_value: fn(param: &str, value: &str) -> bool,
    /// Whether the object is listed when no filter of `default_unless` is given.
    pub default_visible: fn(&Object) -> bool,
    /// The filters that replace `default_visible` when given (subscriptions' `status`).
    pub default_unless: &'static [&'static str],
    /// Whether the type's schema has `created`.
    pub has_created: bool,
    pub embedded: &'static [Embedded],
    pub expand: &'static [ExpandPath],
    pub delete: DeleteStyle,
    /// The snapshot event names the type may emit.
    pub events: &'static [&'static str],
    /// Whether writes use `Announce::ScopeEvent` (only `account`, spec 5.2).
    pub scope_object: bool,
}

/// The parent of a child type, and how to read the parent's ID from the child.
pub struct Parent {
    pub ty: ObjectType,
    pub link: fn(&Object) -> &str,
    /// The child's field that holds the parent's ID, e.g. `subscription`.
    pub field: &'static str,
}

pub struct ListEndpoint {
    pub path: &'static str,
    /// Required list parameters.
    pub required: &'static [&'static str],
    /// Whether the list takes `created[gt|gte|lt|lte]` bounds on the objects' `created`.
    /// A type can have `created` and a list without it (subscription items, payment
    /// methods).
    pub created: bool,
    /// Filters whose value must name an existing object: one naming none is
    /// `resource_missing` on it (calibration T.21).
    pub lookups: &'static [Lookup],
    /// `true`: a missing parent or lookup object is answered before a cursor naming
    /// nothing; `false`: the cursor is judged first (calibration T.23).
    pub parent_first: bool,
    /// How the list judges its cursor.
    pub cursor: CursorRule,
    /// Filters that take keys (`payment[type]`) rather than a value of their own.
    pub deep: &'static [DeepFilter],
}

/// A deep-object list filter: `name[key]` for each of `keys`; once any is given, every one
/// of `required` must be (`payment[type]` on `/v1/invoice_payments`).
pub struct DeepFilter {
    pub name: &'static str,
    pub keys: &'static [&'static str],
    pub required: &'static [&'static str],
}

/// How a list judges a cursor: which objects are a position, and the error for any other.
pub struct CursorRule {
    /// The `param` of the error for a cursor naming nothing: `None` for the cursor's own
    /// name, or a fixed name (invoice payments' `invoice_payment`, calibration T.24).
    pub param: Option<&'static str>,
    /// `true`: a cursor naming nothing is 404 (invoice payments); `false`: 400, as on most
    /// lists (calibration T.25).
    pub not_found: bool,
    pub scope: CursorScope,
}

impl CursorRule {
    /// Any object of the type is a position; one naming nothing is 400 on the cursor.
    pub const ANY: CursorRule = CursorRule {
        param: None,
        not_found: false,
        scope: CursorScope::Any,
    };
}

/// Which objects a list accepts as its cursor (calibration H.4, T.19).
pub enum CursorScope {
    /// Any object of the type, deleted ones included, wherever it is: the page continues
    /// from where it sorts.
    Any,
    /// Only the list's members; any other object is refused as one naming nothing (a
    /// charge's refunds sub-list).
    Members,
    /// Only the list's members; any other ID, naming an object or not, is 400 with no
    /// `code` and this message, `{parent}` and `{id}` replaced (subscription items, an
    /// invoice's lines).
    MembersOr(&'static str),
}

/// A list filter whose value names an object of type `ty`.
pub struct Lookup {
    pub param: &'static str,
    pub ty: ObjectType,
    /// The `param` of the error when the object does not exist: usually `param`; `id` for
    /// invoices' `subscription` (calibration T.21).
    pub error_param: &'static str,
    /// `true`: the error is 404 (invoices' `subscription`, refunds' `payment_intent`);
    /// `false`: 400, as for most filters (calibration T.21, T.25).
    pub not_found: bool,
    /// `true`: a deleted object is refused as one that does not exist (payment methods' and
    /// Checkout Sessions' `customer`); `false`: the filter applies as usual (calibration
    /// T.22, T.1).
    pub deleted_missing: bool,
}

/// A list of this type nested under a parent's path, e.g. `/v1/invoices/{id}/lines`.
pub struct SubList {
    pub path: &'static str,
    pub parent: ObjectType,
    pub child_order: Order,
    /// `None`: the list holds the type's children of the parent. `Some(filter)`: the type
    /// is no child of the parent, and the list holds the objects whose list filter
    /// `filter` names it (a customer's payment methods by `customer`).
    pub by: Option<&'static str>,
    /// The sub-list's own filters, beyond paging.
    pub filters: &'static [&'static str],
    /// The `param` of the 404 for a parent that the view does not see live: the parent's
    /// object for an invoice's lines (calibration T.8), `id` for a customer's payment
    /// methods (T.20).
    pub missing_param: &'static str,
    /// As `ListEndpoint::parent_first` (calibration T.23).
    pub parent_first: bool,
    /// As `ListEndpoint::cursor`.
    pub cursor: CursorRule,
}

/// An embedded list this type carries.
pub struct Embedded {
    pub field: &'static str,
    pub child: ObjectType,
    pub order: Order,
    /// `true`: present only when `expand[]` names it (spec 9.2), and paths below it go
    /// through its `data` (`refunds.data.charge`); `false`: always present.
    pub includable: bool,
    /// As `SubList::by`: `None` for the type's children, or the child's list filter that
    /// names this object (a charge's refunds by `charge`).
    pub by: Option<&'static str>,
    /// `true`: cut to the first `nested_list_page_size` children, with `has_more` (an
    /// invoice's `lines`, calibration T.17); `false`: every child, `has_more` false (a
    /// subscription's `items`, calibration T.16).
    pub paged: bool,
}

pub struct ExpandPath {
    pub path: &'static str,
    /// The type the path expands to. `None`: Stripe can expand the field but the mock never
    /// sets it (it always renders null, an empty array for an array of references, or an
    /// empty list for an includable list with no items), or the field is an includable list
    /// whose items are no objects of the registry (a Checkout session's `line_items`). The
    /// path is accepted, with any nested path under it unchecked, unless a longer path of
    /// the type matches it (`line_items.data.price`).
    pub target: Option<ObjectType>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeleteStyle {
    /// A retrieve answers a `deleted: true` stub.
    Stub,
    /// A retrieve answers 404.
    NotFound,
    Never,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Order {
    CreationAsc,
    NewestFirst,
}

/// All registered types.
pub static REGISTRY: &[&TypeDescriptor] = &[
    &types::customer::DESCRIPTOR,
    &types::product::DESCRIPTOR,
    &types::price::DESCRIPTOR,
    &types::subscription::DESCRIPTOR,
    &types::subscription_item::DESCRIPTOR,
    &types::invoice::DESCRIPTOR,
    &types::invoice_line_item::DESCRIPTOR,
    &types::invoice_item::DESCRIPTOR,
    &types::payment_intent::DESCRIPTOR,
    &types::charge::DESCRIPTOR,
    &types::refund::DESCRIPTOR,
    &types::payment_method::DESCRIPTOR,
    &types::invoice_payment::DESCRIPTOR,
    &types::checkout_session::DESCRIPTOR,
    &types::account::DESCRIPTOR,
];

/// The descriptor of `ty`. Panics if the type is not registered yet.
pub fn descriptor(ty: ObjectType) -> &'static TypeDescriptor {
    REGISTRY
        .iter()
        .copied()
        .find(|d| d.ty == ty)
        .unwrap_or_else(|| panic!("object type {ty:?} is not registered"))
}

impl TypeDescriptor {
    /// The order of the type's list under the request's `filters`: when the list is the URL
    /// of an embedded list (it requires the parent's ID, or the request filters by the field
    /// the embedded list's URL names, such as `/v1/invoice_payments?invoice=`), the embedded
    /// list's order, so that paging the URL continues the embedded list; otherwise newest
    /// first.
    pub fn list_order(&self, filters: &[(String, String)]) -> Order {
        let filtered = |by: &str| filters.iter().any(|(k, _)| k == by);
        for parent in REGISTRY {
            // A sub-list of the parent serves the embedded list, in its own order.
            if self.sublists.iter().any(|s| s.parent == parent.ty) {
                continue;
            }
            for e in parent.embedded.iter().filter(|e| e.child == self.ty) {
                let by = e.by.or_else(|| {
                    self.parent
                        .as_ref()
                        .filter(|p| p.ty == parent.ty)
                        .map(|p| p.field)
                });
                let required = by
                    .is_some_and(|by| self.list.as_ref().is_some_and(|l| l.required.contains(&by)));
                if let Some(by) = by
                    && (required || filtered(by))
                {
                    return e.order;
                }
            }
        }
        Order::NewestFirst
    }

    /// The URL of the list of the objects of the embedded list `e` of the object `id` of
    /// this type: the child's sub-list, or the child's list filtered by the parent
    /// (`/v1/subscription_items?subscription=sub_1`, `/v1/refunds?charge=ch_1`).
    pub fn embedded_url(&self, e: &Embedded, id: &str) -> String {
        let c = descriptor(e.child);
        if let Some(sub) = c.sublists.iter().find(|s| s.parent == self.ty) {
            return sub.path.replace("{id}", id);
        }
        let filter = match (e.by, &c.parent) {
            (Some(by), _) => by,
            (None, Some(p)) if p.ty == self.ty => p.field,
            _ => panic!(
                "{} embeds {}, which is not its child",
                self.object, c.object
            ),
        };
        match &c.list {
            Some(list) if c.filters.contains(&filter) => format!("{}?{filter}={id}", list.path),
            _ => panic!("{} embeds {}, which no list serves", self.object, c.object),
        }
    }
}
