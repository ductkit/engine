//! Registry checks over every type descriptor.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use ductkit_stripe_world::{REGISTRY, descriptor};

/// Filters whose value is free text: any non-empty string is acceptable.
const FREE_TEXT: &[(&str, &str)] = &[
    ("customer", "email"),
    ("price", "product"),
    ("price", "currency"),
    ("subscription", "customer"),
    ("subscription", "price"),
    ("subscription_item", "subscription"),
    ("invoice", "customer"),
    ("invoice", "subscription"),
    ("invoiceitem", "customer"),
    ("invoiceitem", "invoice"),
    ("payment_intent", "customer"),
    ("charge", "customer"),
    ("charge", "payment_intent"),
    ("refund", "charge"),
    ("refund", "payment_intent"),
    ("payment_method", "customer"),
    ("invoice_payment", "invoice"),
    ("invoice_payment", "payment[payment_intent]"),
    ("invoice_payment", "payment[payment_record]"),
    ("checkout.session", "customer"),
    ("checkout.session", "payment_intent"),
    ("checkout.session", "subscription"),
];

/// Values some filter accepts.
const GOOD: &[&str] = &[
    "true",
    "false",
    "one_time",
    "recurring",
    "a@example.com",
    "prod_1",
    "usd",
    "active",
    "paid",
    "1767225600",
    "card",
    "payment_intent",
    "open",
];

#[test]
fn every_filter_judges_values_without_an_object() {
    for d in REGISTRY {
        // A deep-object filter is judged per key (`payment[type]`).
        let deep = d.list.as_ref().map_or(&[][..], |l| l.deep);
        let params = d
            .filters
            .iter()
            .flat_map(|&f| match deep.iter().find(|x| x.name == f) {
                Some(x) => x.keys.iter().map(|k| format!("{f}[{k}]")).collect(),
                None => vec![f.to_owned()],
            });
        for param in params {
            let param = param.as_str();
            let free = FREE_TEXT.contains(&(d.object, param));
            assert!(
                GOOD.iter().any(|v| (d.filter_value)(param, v)),
                "{}.{param} accepts none of {GOOD:?}",
                d.object
            );
            assert!(
                !(d.filter_value)(param, ""),
                "{}.{param} accepts \"\"",
                d.object
            );
            assert_eq!(
                (d.filter_value)(param, "!!bogus!!"),
                free,
                "{}.{param}: free text accepts any non-empty value, others refuse garbage",
                d.object
            );
        }
        assert!(!(d.filter_value)("no_such_filter", "x"), "{}", d.object);
    }
}

#[test]
fn every_child_is_embedded_in_its_parent_in_its_sub_list_order() {
    for d in REGISTRY {
        // A sub-list of a type with no parent selects its members by one of its filters.
        let Some(parent) = &d.parent else {
            for sub in d.sublists {
                let by = sub
                    .by
                    .unwrap_or_else(|| panic!("{}: no parent, no `by`", sub.path));
                assert!(
                    d.filters.contains(&by),
                    "{}: `by` {by} is no filter",
                    sub.path
                );
                assert!(!sub.filters.contains(&by), "{}: {by} both ways", sub.path);
            }
            continue;
        };
        let embedded: Vec<_> = descriptor(parent.ty)
            .embedded
            .iter()
            .filter(|e| e.child == d.ty)
            .collect();
        assert_eq!(embedded.len(), 1, "{} in its parent", d.object);
        assert_eq!(embedded[0].by, None, "{} in its parent", d.object);
        for sub in d.sublists {
            assert_eq!(sub.parent, parent.ty, "{}", sub.path);
            assert_eq!(sub.by, None, "{}", sub.path);
            assert_eq!(sub.child_order, embedded[0].order, "{}", sub.path);
        }
    }
}

/// Every embedded list has a URL: a sub-list of its parent where there is one (a charge's
/// refunds, an invoice's lines), or the child's list filtered by the parent
/// (`Embedded::by`, or a child's parent field).
#[test]
fn every_embedded_list_is_served_by_a_list() {
    for d in REGISTRY {
        for e in d.embedded {
            let c = descriptor(e.child);
            let by =
                e.by.or_else(|| c.parent.as_ref().filter(|p| p.ty == d.ty).map(|p| p.field));
            let by =
                by.unwrap_or_else(|| panic!("{}.{}: neither a child nor `by`", d.object, e.field));
            let sub = c.sublists.iter().find(|s| s.parent == d.ty);
            let by_list = c.list.is_some() && c.filters.contains(&by);
            assert!(
                sub.is_some() || by_list,
                "{}.{}: no list serves its embedded list",
                d.object,
                e.field
            );
            // A sub-list of the parent is the list's url, and lists the same members in the
            // same order.
            if let Some(sub) = sub {
                let what = format!("{}.{}", d.object, e.field);
                assert_eq!(
                    d.embedded_url(e, "x_1"),
                    sub.path.replace("{id}", "x_1"),
                    "{what}"
                );
                assert_eq!(sub.by, e.by, "{what}");
                assert_eq!(sub.child_order, e.order, "{what}");
            } else {
                // The child's list filtered by the parent is the url, and lists the members
                // in the embedded list's order, so that paging the url continues the
                // embedded list.
                let what = format!("{}.{}", d.object, e.field);
                let path = &c.list.as_ref().unwrap().path;
                assert_eq!(
                    d.embedded_url(e, "x_1"),
                    format!("{path}?{by}=x_1"),
                    "{what}"
                );
                assert_eq!(
                    c.list_order(&[(by.to_string(), "x_1".to_string())]),
                    e.order,
                    "{what}: the order of {path}?{by}="
                );
            }
        }
    }
}

#[test]
fn a_list_bounds_created_only_on_a_type_that_has_it() {
    for d in REGISTRY {
        if d.list.as_ref().is_some_and(|l| l.created) {
            assert!(d.has_created, "{}", d.object);
            assert!(
                !d.filters.contains(&"created"),
                "{}: created both ways",
                d.object
            );
        }
    }
}
