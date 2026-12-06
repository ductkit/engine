//! The type registry: every object type, its internal model and its descriptor.

use ductkit_stripe_schema::ApiVersion;

use crate::id::AccountId;
use crate::types::{self, customer::Customer, price::Price, product::Product};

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
    pub filters: &'static [&'static str],
    /// Whether the object matches list filter `param` = `value`; `None`: bad value.
    pub filter: fn(&Object, param: &str, value: &str) -> Option<bool>,
    /// Whether `value` is acceptable for list filter `param`, judged without an object, so
    /// a list refuses a bad value even when it has nothing to list. Shares its value parsing
    /// with `filter`.
    pub filter_value: fn(param: &str, value: &str) -> bool,
    /// Whether the object is listed when no filter says otherwise.
    pub default_visible: fn(&Object) -> bool,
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
}

pub struct ListEndpoint {
    pub path: &'static str,
    /// Required list parameters.
    pub required: &'static [&'static str],
}

/// A list of this type nested under a parent's path, e.g. `/v1/invoices/{id}/lines`.
pub struct SubList {
    pub path: &'static str,
    pub parent: ObjectType,
    pub child_order: Order,
}

/// An embedded list this type carries.
pub struct Embedded {
    pub field: &'static str,
    pub child: ObjectType,
    pub order: Order,
    /// `true`: present only when requested; `false`: always present.
    pub includable: bool,
}

pub struct ExpandPath {
    pub path: &'static str,
    /// The type the path expands to. `None`: Stripe can expand the field but the mock never
    /// sets it (it always renders null), so the path is accepted as a no-op, with any
    /// nested path under it unchecked.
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
];

/// The descriptor of `ty`. Panics if the type is not registered yet.
pub fn descriptor(ty: ObjectType) -> &'static TypeDescriptor {
    REGISTRY
        .iter()
        .copied()
        .find(|d| d.ty == ty)
        .unwrap_or_else(|| panic!("object type {ty:?} is not registered"))
}
