//! Registry checks over every type descriptor.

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
];

#[test]
fn every_filter_judges_values_without_an_object() {
    for d in REGISTRY {
        for &param in d.filters {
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
        let Some(parent) = &d.parent else {
            assert!(
                d.sublists.is_empty(),
                "{}: a sub-list without a parent",
                d.object
            );
            continue;
        };
        let embedded: Vec<_> = descriptor(parent.ty)
            .embedded
            .iter()
            .filter(|e| e.child == d.ty)
            .collect();
        assert_eq!(embedded.len(), 1, "{} in its parent", d.object);
        for sub in d.sublists {
            assert_eq!(sub.parent, parent.ty, "{}", sub.path);
            assert_eq!(sub.child_order, embedded[0].order, "{}", sub.path);
        }
        // The embedded list has a URL: a sub-list, or a list that requires the parent.
        let by_list = d
            .list
            .as_ref()
            .is_some_and(|l| l.required.contains(&parent.field));
        assert!(
            !d.sublists.is_empty() || by_list,
            "{}: no list serves its embedded list",
            d.object
        );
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
