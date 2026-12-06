//! The type registry checked against the vendored OpenAPI specs (spec 13.3).

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::{has_path, query_params, resolve_path, schema_fields};
use ductkit_stripe_world::{ObjectType, REGISTRY, TypeDescriptor};

/// The versions that have `d`'s type.
fn versions(d: &TypeDescriptor) -> impl Iterator<Item = ApiVersion> {
    ApiVersion::ALL.into_iter().filter(move |v| *v >= d.since)
}

/// The spec's template for a descriptor's template: the request gate resolves concrete
/// paths, so a descriptor's `{id}` stands in as a concrete ID.
fn spec_template(v: ApiVersion, template: &str) -> Option<&'static str> {
    resolve_path(v, &template.replace("{id}", "x_1"))
}

#[test]
fn every_endpoint_is_in_the_spec_or_declared_absent() {
    for d in REGISTRY {
        for v in versions(d) {
            let templates = d
                .retrieve
                .into_iter()
                .chain(d.list.as_ref().map(|l| l.path));
            for template in templates {
                let found = spec_template(v, template);
                assert!(
                    found.is_some_and(|t| has_path(v, t)),
                    "{} at {}: the spec has no path {template}",
                    d.object,
                    v.as_str()
                );
            }
        }
    }
}

#[test]
fn every_filter_is_in_the_spec() {
    for d in REGISTRY {
        let Some(list) = &d.list else { continue };
        for v in versions(d) {
            let Some(template) = spec_template(v, list.path) else {
                continue;
            };
            let params = query_params(v, template);
            for filter in d.filters {
                assert!(
                    params.iter().any(|p| p == filter),
                    "{} at {}: filter {filter} is not a query parameter of {template}: {params:?}",
                    d.object,
                    v.as_str()
                );
            }
        }
    }
}

/// Expandable fields of a registered type the mock does not expand, each with the reason.
/// A reason must hold for real Stripe or for what the mock models; entries are not added
/// to make a test pass.
const NOT_EXPANDABLE: &[(ObjectType, &str, &str)] = &[
    (
        ObjectType::Customer,
        "default_source",
        "the mock does not model sources (cards and bank accounts of the legacy Sources API), so the field is never set",
    ),
    (
        ObjectType::Customer,
        "test_clock",
        "the mock does not model test clocks (it has its own simulated clock), so the field is never set",
    ),
    (
        ObjectType::Product,
        "default_price",
        "the product model has no link to a default price, so the field is always null",
    ),
    (
        ObjectType::Product,
        "tax_code",
        "the mock does not model tax codes (Stripe Tax), so a product never has one",
    ),
];

#[test]
fn every_expandable_field_expands_or_is_excused() {
    let mut missing = std::collections::BTreeSet::new();
    for d in REGISTRY {
        let expands = |field: &str| {
            d.expand
                .iter()
                .any(|e| e.path.split('.').next() == Some(field))
        };
        for v in versions(d) {
            for f in schema_fields(v, d.object).iter().filter(|f| f.expandable) {
                let excused = NOT_EXPANDABLE
                    .iter()
                    .any(|(ty, field, _)| *ty == d.ty && *field == f.name);
                if !expands(&f.name) && !excused {
                    missing.insert(format!("{}.{}", d.object, f.name));
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "expandable in a spec, but neither expanded nor in NOT_EXPANDABLE: {missing:?}"
    );
}

#[test]
fn not_expandable_has_no_stale_entry() {
    for (ty, field, reason) in NOT_EXPANDABLE {
        assert!(!reason.is_empty(), "{field} has no reason");
        let d = ductkit_stripe_world::descriptor(*ty);
        assert!(
            !d.expand
                .iter()
                .any(|e| e.path.split('.').next() == Some(field)),
            "{}.{field} is listed in NOT_EXPANDABLE but the descriptor expands it",
            d.object
        );
        assert!(
            versions(d).any(|v| schema_fields(v, d.object)
                .iter()
                .any(|f| f.name == *field && f.expandable)),
            "{}.{field} is not expandable in any version's schema",
            d.object
        );
    }
}
