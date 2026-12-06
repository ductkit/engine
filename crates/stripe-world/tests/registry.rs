//! Registry checks over every type descriptor.

use ductkit_stripe_world::REGISTRY;

/// Filters whose value is free text: any non-empty string is acceptable.
const FREE_TEXT: &[(&str, &str)] = &[
    ("customer", "email"),
    ("price", "product"),
    ("price", "currency"),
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
