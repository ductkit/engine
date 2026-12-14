//! Rendering (spec 7.3): an internal object, read through a view, to the Stripe JSON of the
//! view's API version. Each type's `render.rs` holds one renderer per distinct shape.

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::support::{Expandable, List};
use serde::Serialize;
use serde_json::Value;

use crate::registry::{DeleteStyle, Embedded, ExpandPath, Object, ObjectType, descriptor};
use crate::types::{
    account, charge, checkout_session, customer, invoice, invoice_item, invoice_line_item,
    invoice_payment, payment_intent, payment_method, price, product, refund, subscription,
    subscription_item,
};
use crate::view::{Found, Obj, View};

/// Stripe expands at most this many levels.
const MAX_DEPTH: usize = 4;

/// The `expand[]` paths of one request, as a tree keyed by the type's expand paths.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct ExpandTree {
    children: BTreeMap<String, ExpandTree>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ExpandError {
    /// The path names no expandable field.
    Unknown(String),
    /// The path is more than four levels deep.
    TooDeep(String),
}

impl ExpandTree {
    /// Parses `expand[]` values for an object of type `ty`. With `list`, the paths are for
    /// a list response and must start with `data.`. Depth counts the dot-separated segments
    /// after any `data.`. Below an includable embedded list, a path goes through the list's
    /// `data` (`refunds.data.charge`).
    pub fn parse(ty: ObjectType, paths: &[String], list: bool) -> Result<ExpandTree, ExpandError> {
        ExpandTree::parse_with(
            |ty| descriptor(ty).expand,
            |ty| descriptor(ty).embedded,
            ty,
            paths,
            list,
        )
    }

    /// `parse`, with each type's expand paths read from `expand_of` and its embedded lists
    /// from `embedded_of`. Where two of a type's paths match (`a` and `a.b`), the longer one
    /// is taken.
    fn parse_with(
        expand_of: impl Fn(ObjectType) -> &'static [ExpandPath],
        embedded_of: impl Fn(ObjectType) -> &'static [Embedded],
        ty: ObjectType,
        paths: &[String],
        list: bool,
    ) -> Result<ExpandTree, ExpandError> {
        let mut tree = ExpandTree::default();
        for path in paths {
            let unknown = || ExpandError::Unknown(path.clone());
            let rest = if list {
                path.strip_prefix("data.").ok_or_else(unknown)?
            } else {
                path.as_str()
            };
            let segments: Vec<&str> = rest.split('.').collect();
            if segments.len() > MAX_DEPTH {
                return Err(ExpandError::TooDeep(path.clone()));
            }
            let (mut node, mut ty, mut i) = (&mut tree, ty, 0);
            while i < segments.len() {
                let (step, len) = expand_of(ty)
                    .iter()
                    .map(|e| (e, e.path.split('.').collect::<Vec<_>>()))
                    .filter(|(_, p)| segments[i..].starts_with(p))
                    .map(|(e, p)| (e, p.len()))
                    .max_by_key(|&(_, len)| len)
                    .ok_or_else(unknown)?;
                i += len;
                node = node.children.entry(step.path.to_owned()).or_default();
                // A path with no target: nothing further to expand. When the type declares
                // longer paths below it (`line_items.data.price`), the longest match took any
                // of them, so a path that goes on below it names nothing.
                let Some(target) = step.target else {
                    let below = format!("{}.", step.path);
                    if i < segments.len()
                        && expand_of(ty).iter().any(|e| e.path.starts_with(&below))
                    {
                        return Err(unknown());
                    }
                    break;
                };
                // An includable list: what follows names its items, through `data`.
                let is_list = embedded_of(ty)
                    .iter()
                    .any(|e| e.includable && e.field == step.path);
                if is_list && i < segments.len() {
                    if segments[i] != "data" {
                        return Err(unknown());
                    }
                    i += 1;
                }
                ty = target;
            }
        }
        Ok(tree)
    }

    /// The subtree for the expand path `field`, if the request expands it.
    pub fn child(&self, field: &str) -> Option<&ExpandTree> {
        self.children.get(field)
    }
}

/// The line items of the Checkout session `id` as the sub-list
/// `/v1/checkout/sessions/{id}/line_items` serves them: every line, in the order of the
/// lines, each item expanded as `expand` says. `None` if the view does not see the session.
pub fn checkout_line_items(
    view: &View,
    id: &str,
    expand: &checkout_session::LineItemExpand,
) -> Option<Vec<Value>> {
    match view.find(ObjectType::CheckoutSession, id)? {
        Found::Live(obj) | Found::Deleted(obj) => match obj.state() {
            Object::CheckoutSession(s) => {
                Some(checkout_session::render::line_items(view, s, expand))
            }
            _ => unreachable!("a checkout session's key holds a checkout session"),
        },
    }
}

/// The object as the view's API version renders it.
pub fn render(view: &View, obj: &Obj, expand: &ExpandTree) -> Value {
    match obj.state() {
        Object::Customer(c) => customer::render::render(view, c, expand),
        Object::Product(p) => product::render::render(view, p, expand),
        Object::Price(p) => price::render::render(view, p, expand),
        Object::Subscription(s) => subscription::render::render(view, s, expand),
        Object::SubscriptionItem(i) => subscription_item::render::render(view, i, expand),
        Object::Invoice(i) => invoice::render::render(view, i, expand),
        Object::InvoiceLineItem(l) => invoice_line_item::render::render(view, l, expand),
        Object::InvoiceItem(i) => invoice_item::render::render(view, i, expand),
        Object::PaymentIntent(p) => payment_intent::render::render(view, p, expand),
        Object::Charge(c) => charge::render::render(view, c, expand),
        Object::Refund(r) => refund::render::render(view, r, expand),
        Object::PaymentMethod(p) => payment_method::render::render(view, p, expand),
        Object::InvoicePayment(p) => invoice_payment::render::render(view, p, expand),
        Object::CheckoutSession(s) => checkout_session::render::render(view, s, expand),
        Object::Account(a) => account::render::render(view, a, expand),
    }
}

/// The platform's own account as `GET /v1/account` serves it to the platform: a fixed
/// Standard account with the platform's ID, created at the world's beginning (the clock's
/// start minus `history.duration`). Not an object of
/// the truth: the platform is no account of its own scope.
pub fn render_platform_account(view: &View) -> Value {
    let world = view.world;
    let platform = crate::types::account::Account {
        id: world.platform().as_str().to_owned(),
        // The world's beginning: before every object, history included.
        created: world.began,
        email: Some("platform@example.com".to_owned()),
        country: "US".to_owned(),
        business_name: Some("Mock platform".to_owned()),
    };
    account::render::render_at(view.version, &platform)
}

/// The platform's Connect application, the `data.object` of `account.application.*`
/// events: `{id: "ca_MockPlatformApplication", object: "application", name: "Mock
/// platform"}` at every version.
pub fn render_application(_version: ApiVersion) -> Value {
    account::render::application()
}

/// The payload of `invoice.upcoming` for the subscription: a preview of its next invoice, as
/// an invoice without an `id`. The preview is the renewal's draft the event's step created,
/// the subscription's `latest_invoice`, as the view sees it, rendered so that it names no
/// invoice: its lines' `url` is the upcoming invoice's lines and each line's `invoice` is
/// null. `None` if the view sees no
/// such subscription or invoice.
pub fn render_upcoming(view: &View, subscription: &str) -> Option<Value> {
    let Some(Found::Live(sub) | Found::Deleted(sub)) =
        view.find(ObjectType::Subscription, subscription)
    else {
        return None;
    };
    let Object::Subscription(s) = sub.state() else {
        unreachable!("a subscription's key holds a subscription");
    };
    let invoice = s.latest_invoice.as_deref()?;
    let Some(Found::Live(inv) | Found::Deleted(inv)) = view.find(ObjectType::Invoice, invoice)
    else {
        return None;
    };
    let mut preview = render(view, &inv, &ExpandTree::default());
    let fields = preview
        .as_object_mut()
        .expect("an invoice renders as an object");
    fields.remove("id");
    // The preview names no invoice: its lines' list is the upcoming invoice's, and each
    // line belongs to no invoice yet.
    if let Some(lines) = fields.get_mut("lines") {
        lines["url"] = Value::from(format!(
            "/v1/invoices/upcoming/lines?subscription={subscription}"
        ));
        for line in lines["data"].as_array_mut().into_iter().flatten() {
            if let Some(invoice) = line.get_mut("invoice") {
                *invoice = Value::Null;
            }
        }
    }
    Some(preview)
}

/// The `deleted: true` stub of the object; `None` unless its type deletes to a stub.
pub fn render_deleted(view: &View, obj: &Obj) -> Option<Value> {
    if descriptor(obj.key().ty).delete != DeleteStyle::Stub {
        return None;
    }
    Some(match obj.state() {
        Object::Customer(c) => customer::render::render_deleted(view, c),
        Object::Product(_)
        | Object::Price(_)
        | Object::Subscription(_)
        | Object::SubscriptionItem(_)
        | Object::Invoice(_)
        | Object::InvoiceLineItem(_)
        | Object::InvoiceItem(_)
        | Object::PaymentIntent(_)
        | Object::Charge(_)
        | Object::Refund(_)
        | Object::PaymentMethod(_)
        | Object::InvoicePayment(_)
        | Object::CheckoutSession(_)
        | Object::Account(_) => {
            unreachable!("only customers delete to a stub")
        }
    })
}

/// A generated shape as JSON.
pub(crate) fn to_value(shape: impl Serialize) -> Value {
    serde_json::to_value(shape).expect("a generated shape serializes")
}

/// A link to the object `id` of type `ty` in the field whose expand path is `field`: the ID,
/// or, when the request expands `field`, the object rendered by its own renderer with the
/// paths below `field`. A deleted object expands to its stub where its type has one and
/// otherwise stays an ID, as does one the view does not see.
pub(crate) fn link(
    view: &View,
    expand: &ExpandTree,
    field: &str,
    ty: ObjectType,
    id: &str,
) -> Expandable<Value> {
    link_with(view, expand, field, ty, id, true)
}

/// `link` for a field whose schema expands to the live object only (a payment method's
/// `customer`): a deleted object stays an ID.
pub(crate) fn link_live(
    view: &View,
    expand: &ExpandTree,
    field: &str,
    ty: ObjectType,
    id: &str,
) -> Expandable<Value> {
    link_with(view, expand, field, ty, id, false)
}

fn link_with(
    view: &View,
    expand: &ExpandTree,
    field: &str,
    ty: ObjectType,
    id: &str,
    stub: bool,
) -> Expandable<Value> {
    let id_only = || Expandable::Id(id.to_owned());
    let Some(sub) = expand.child(field) else {
        return id_only();
    };
    match view.find(ty, id) {
        Some(Found::Live(obj)) => Expandable::Object(Box::new(render(view, &obj, sub))),
        Some(Found::Deleted(obj)) if stub => render_deleted(view, &obj)
            .map_or_else(id_only, |stub| Expandable::Object(Box::new(stub))),
        Some(Found::Deleted(_)) | None => id_only(),
    }
}

/// The optional link `id` (see `link`).
pub(crate) fn link_opt(
    view: &View,
    expand: &ExpandTree,
    field: &str,
    ty: ObjectType,
    id: Option<&str>,
) -> Option<Expandable<Value>> {
    id.map(|id| link(view, expand, field, ty, id))
}

/// The embedded list `field` of the `parent` object `parent_id` (spec 9.2): its live
/// children in the list's order, each rendered by `child`, cut to the first page if the list
/// is `paged`, with `has_more`, the URL of the list that serves them all, and their
/// `total_count` (calibration H.10, T.16, T.17; the validator's reviewed allowance covers the
/// count).
pub(crate) fn embedded_list<T>(
    view: &View,
    parent: ObjectType,
    parent_id: &str,
    field: &str,
    child: impl Fn(&Object) -> T,
) -> List<T> {
    let d = descriptor(parent);
    let e = d
        .embedded
        .iter()
        .find(|e| e.field == field)
        .unwrap_or_else(|| panic!("{} embeds no list {field}", d.object));
    let children = view.members_in(parent, parent_id, e.child, e.by, e.order);
    let total = children.len();
    let shown = if e.paged { view.page_size() } else { total };
    List {
        data: children
            .iter()
            .take(shown)
            .map(|o| child(o.state()))
            .collect(),
        has_more: total > shown,
        url: d.embedded_url(e, parent_id),
        total_count: Some(total as u64),
    }
}

/// The includable list `field` (spec 9.2): `None` unless the request expands it; then as
/// `embedded_list`, each item rendered by `child` with the paths below the list.
pub(crate) fn included_list<T>(
    view: &View,
    expand: &ExpandTree,
    parent: ObjectType,
    parent_id: &str,
    field: &str,
    child: impl Fn(&Object, &ExpandTree) -> T,
) -> Option<List<T>> {
    let sub = expand.child(field)?;
    Some(embedded_list(view, parent, parent_id, field, |o| {
        child(o, sub)
    }))
}

/// An includable list that the mock has no items for (`customer.tax_ids`, a payment intent's
/// `amount_details.line_items`): `None` unless the request expands `field`. An expanded list
/// is empty, with `has_more` false, `total_count` 0 and the url `url`.
pub(crate) fn empty_included_list<T>(
    expand: &ExpandTree,
    field: &str,
    url: String,
) -> Option<List<T>> {
    expand.child(field).map(|_| List {
        data: Vec::new(),
        has_more: false,
        url,
        total_count: Some(0),
    })
}

/// The object `id` of type `T` as the view sees it, deleted or not. Panics if the view does
/// not see it: a renderer reads it only through a link the flows keep valid.
pub(crate) fn linked<'w, T: crate::registry::Model>(view: &View<'w>, id: &str) -> &'w T {
    match view.find(T::TYPE, id) {
        Some(Found::Live(obj) | Found::Deleted(obj)) => {
            T::of(obj.state()).expect("a key holds its own type")
        }
        None => panic!("{:?} {id} is linked but does not exist", T::TYPE),
    }
}

/// Whether the default rendering (nothing expanded or included) carries a field.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Presence {
    /// Present, with a value.
    Present,
    /// Present, with value `null`.
    Null,
    Absent,
}

/// Every field of the type's schema at `version`, with its presence (spec 13.2).
pub fn field_presence(ty: ObjectType, version: ApiVersion) -> &'static [(&'static str, Presence)] {
    match ty {
        ObjectType::Customer => customer::fields::field_presence(version),
        ObjectType::Product => product::fields::field_presence(version),
        ObjectType::Price => price::fields::field_presence(version),
        ObjectType::Subscription => subscription::fields::field_presence(version),
        ObjectType::SubscriptionItem => subscription_item::fields::field_presence(version),
        ObjectType::Invoice => invoice::fields::field_presence(version),
        ObjectType::InvoiceLineItem => invoice_line_item::fields::field_presence(version),
        ObjectType::InvoiceItem => invoice_item::fields::field_presence(version),
        ObjectType::PaymentIntent => payment_intent::fields::field_presence(version),
        ObjectType::Charge => charge::fields::field_presence(version),
        ObjectType::Refund => refund::fields::field_presence(version),
        ObjectType::PaymentMethod => payment_method::fields::field_presence(version),
        ObjectType::InvoicePayment => invoice_payment::fields::field_presence(version),
        ObjectType::CheckoutSession => checkout_session::fields::field_presence(version),
        ObjectType::Account => account::fields::field_presence(version),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    fn parse(paths: &[&str], list: bool) -> Result<ExpandTree, ExpandError> {
        let paths: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
        ExpandTree::parse(ObjectType::Customer, &paths, list)
    }

    #[test]
    fn no_paths_parse_to_the_empty_tree() {
        assert_eq!(parse(&[], false), Ok(ExpandTree::default()));
        assert_eq!(parse(&[], true), Ok(ExpandTree::default()));
        assert!(ExpandTree::default().child("customer").is_none());
    }

    #[test]
    fn unknown_paths_are_rejected() {
        let unknown = |p: &str| Err(ExpandError::Unknown(p.to_owned()));
        assert_eq!(parse(&["discount"], false), unknown("discount"));
        assert_eq!(parse(&[""], false), unknown(""));
        // A list's paths must start with `data.`.
        assert_eq!(parse(&["discount"], true), unknown("discount"));
        assert_eq!(parse(&["data"], true), unknown("data"));
        assert_eq!(parse(&["data.discount"], true), unknown("data.discount"));
    }

    #[test]
    fn paths_deeper_than_four_levels_are_rejected() {
        let deep = "a.b.c.d.e";
        assert_eq!(
            parse(&[deep], false),
            Err(ExpandError::TooDeep(deep.to_owned()))
        );
        let deep = "data.a.b.c.d.e";
        assert_eq!(
            parse(&[deep], true),
            Err(ExpandError::TooDeep(deep.to_owned()))
        );
        // Four levels pass the depth check and fail on the first unknown segment.
        assert_eq!(
            parse(&["a.b.c.d"], false),
            Err(ExpandError::Unknown("a.b.c.d".to_owned()))
        );
    }

    /// Synthetic expand tables, with object types standing in for made-up types: a customer
    /// has `a` (to a product), `a.b` (to a price) and `x` (to itself); then
    /// product `c` → subscription `d` → invoice `e` → charge `f` → refund.
    fn synthetic(ty: ObjectType) -> &'static [ExpandPath] {
        use ObjectType::*;
        const fn p(path: &'static str, target: ObjectType) -> ExpandPath {
            ExpandPath {
                path,
                target: Some(target),
            }
        }
        static CUSTOMER: [ExpandPath; 3] = [p("a", Product), p("a.b", Price), p("x", Customer)];
        static PRODUCT: [ExpandPath; 1] = [p("c", Subscription)];
        static SUBSCRIPTION: [ExpandPath; 1] = [p("d", Invoice)];
        static INVOICE: [ExpandPath; 1] = [p("e", Charge)];
        static CHARGE: [ExpandPath; 1] = [p("f", Refund)];
        match ty {
            Customer => &CUSTOMER,
            Product => &PRODUCT,
            Subscription => &SUBSCRIPTION,
            Invoice => &INVOICE,
            Charge => &CHARGE,
            _ => &[],
        }
    }

    fn parse_synthetic(paths: &[&str], list: bool) -> Result<ExpandTree, ExpandError> {
        let paths: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
        ExpandTree::parse_with(synthetic, |_| &[], ObjectType::Customer, &paths, list)
    }

    /// The tree's paths, each as its nodes' keys joined by `/`, depth first.
    fn flatten(tree: &ExpandTree) -> Vec<String> {
        let mut out = Vec::new();
        for (key, child) in &tree.children {
            out.push(key.clone());
            out.extend(flatten(child).into_iter().map(|p| format!("{key}/{p}")));
        }
        out
    }

    #[test]
    fn a_none_target_is_accepted_with_any_nested_path() {
        use ObjectType::*;
        static OWNER: [ExpandPath; 1] = [ExpandPath {
            path: "gone",
            target: None,
        }];
        let of =
            |ty: ObjectType| -> &'static [ExpandPath] { if ty == Customer { &OWNER } else { &[] } };
        let parse = |paths: &[&str], list: bool| {
            let paths: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
            ExpandTree::parse_with(of, |_| &[], Customer, &paths, list)
        };
        // One segment.
        let tree = parse(&["gone"], false).unwrap();
        assert_eq!(tree.child("gone"), Some(&ExpandTree::default()));
        // Nested segments are not checked.
        let tree = parse(&["gone.anything.at_all"], false).unwrap();
        assert_eq!(flatten(&tree), ["gone"]);
        let tree = parse(&["data.gone.x"], true).unwrap();
        assert_eq!(flatten(&tree), ["gone"]);
        // The depth limit still applies.
        assert_eq!(
            parse(&["gone.a.b.c.d"], false),
            Err(ExpandError::TooDeep("gone.a.b.c.d".to_owned()))
        );
        // Other names stay unknown.
        assert_eq!(
            parse(&["other"], false),
            Err(ExpandError::Unknown("other".to_owned()))
        );
    }

    /// A path with no target stops the parse, but when the type declares a longer path
    /// below it, a path that goes on below it must be that longer path.
    #[test]
    fn a_targetless_path_with_a_longer_path_below_it_refuses_other_paths() {
        use ObjectType::*;
        static OWNER: [ExpandPath; 2] = [
            ExpandPath {
                path: "p",
                target: None,
            },
            ExpandPath {
                path: "p.q",
                target: Some(Price),
            },
        ];
        let of =
            |ty: ObjectType| -> &'static [ExpandPath] { if ty == Customer { &OWNER } else { &[] } };
        let parse =
            |path: &str| ExpandTree::parse_with(of, |_| &[], Customer, &[path.to_owned()], false);
        assert_eq!(flatten(&parse("p").unwrap()), ["p"]);
        assert_eq!(flatten(&parse("p.q").unwrap()), ["p.q"]);
        for path in ["p.r", "p.q.r"] {
            assert_eq!(
                parse(path),
                Err(ExpandError::Unknown(path.to_owned())),
                "{path}"
            );
        }
    }

    #[test]
    fn a_single_segment_path_parses() {
        let tree = parse_synthetic(&["x"], false).unwrap();
        assert_eq!(flatten(&tree), ["x"]);
        assert_eq!(tree.child("x"), Some(&ExpandTree::default()));
        assert_eq!(tree.child("a"), None);
    }

    #[test]
    fn a_multi_segment_descriptor_path_is_one_node() {
        // `a.b` is one descriptor path; it wins over its prefix `a`.
        let tree = parse_synthetic(&["a.b"], false).unwrap();
        assert_eq!(flatten(&tree), ["a.b"]);
        assert!(tree.child("a.b").is_some());
        assert!(tree.child("a").is_none());
    }

    #[test]
    fn paths_follow_the_target_type() {
        let tree = parse_synthetic(&["a.c"], false).unwrap();
        assert_eq!(flatten(&tree), ["a", "a/c"]);
        let a = tree.child("a").unwrap();
        assert_eq!(a.child("c"), Some(&ExpandTree::default()));
        assert_eq!(a.child("b"), None);
        // `c` belongs to the product, not the customer.
        assert_eq!(
            parse_synthetic(&["c"], false),
            Err(ExpandError::Unknown("c".to_owned()))
        );
        // `x` targets the customer itself, so it nests.
        let tree = parse_synthetic(&["x.x.a"], false).unwrap();
        assert_eq!(flatten(&tree), ["x", "x/x", "x/x/a"]);
    }

    #[test]
    fn paths_sharing_a_prefix_merge() {
        let tree = parse_synthetic(&["a.c.d", "a", "a.c", "x", "a.b"], false).unwrap();
        assert_eq!(flatten(&tree), ["a", "a/c", "a/c/d", "a.b", "x"]);
    }

    #[test]
    fn list_paths_need_the_data_prefix() {
        let tree = parse_synthetic(&["data.a.c", "data.x"], true).unwrap();
        assert_eq!(flatten(&tree), ["a", "a/c", "x"]);
        assert_eq!(
            parse_synthetic(&["a"], true),
            Err(ExpandError::Unknown("a".to_owned()))
        );
        // Outside a list, `data` is an ordinary (here unknown) segment.
        assert_eq!(
            parse_synthetic(&["data.a"], false),
            Err(ExpandError::Unknown("data.a".to_owned()))
        );
    }

    #[test]
    fn four_levels_parse_and_five_are_too_deep() {
        let tree = parse_synthetic(&["a.c.d.e"], false).unwrap();
        assert_eq!(flatten(&tree), ["a", "a/c", "a/c/d", "a/c/d/e"]);
        let tree = parse_synthetic(&["data.a.c.d.e"], true).unwrap();
        assert_eq!(flatten(&tree).len(), 4);
        for (path, list) in [("a.c.d.e.f", false), ("data.a.c.d.e.f", true)] {
            assert_eq!(
                parse_synthetic(&[path], list),
                Err(ExpandError::TooDeep(path.to_owned()))
            );
        }
    }
}
