//! What a consumer holds, and how it differs from the truth.

use std::collections::BTreeMap;
use std::fmt;

use ductkit_stripe_mock::{ObjectKey, ObjectType, TruthState};
use serde_json::Value;

/// A consumer's copy: one body per object, keyed by scope, type and ID. A consumer never
/// keeps a deleted object, a `deleted: true` stub included: gone is absent.
pub type Target = BTreeMap<ObjectKey, Value>;

/// One type the suite syncs and compares.
#[derive(Clone, Copy)]
pub struct Compared {
    pub ty: ObjectType,
    /// Its `object` value, as `data.object.object` and `related_object.type` carry it.
    pub object: &'static str,
    /// Its list and retrieve path.
    pub path: &'static str,
    /// Its full list: subscriptions with `status=all`, as the default hides canceled ones.
    pub list: &'static str,
}

/// The compared types; every other type is left out on both sides.
pub const COMPARED: [Compared; 5] = [
    Compared {
        ty: ObjectType::Customer,
        object: "customer",
        path: "/v1/customers",
        list: "/v1/customers",
    },
    Compared {
        ty: ObjectType::Product,
        object: "product",
        path: "/v1/products",
        list: "/v1/products",
    },
    Compared {
        ty: ObjectType::Price,
        object: "price",
        path: "/v1/prices",
        list: "/v1/prices",
    },
    Compared {
        ty: ObjectType::Subscription,
        object: "subscription",
        path: "/v1/subscriptions",
        list: "/v1/subscriptions?status=all",
    },
    Compared {
        ty: ObjectType::Invoice,
        object: "invoice",
        path: "/v1/invoices",
        list: "/v1/invoices",
    },
];

/// The compared type whose `object` value is `object`.
pub fn compared_type(object: &str) -> Option<ObjectType> {
    COMPARED.iter().find(|c| c.object == object).map(|c| c.ty)
}

/// How a target differs from the truth, key by key. Every body is compared whole, so
/// "stale" means any difference at all.
#[derive(Debug, Default, PartialEq)]
pub struct Diff {
    /// Live in the truth, absent from the target.
    pub missing: Vec<ObjectKey>,
    /// Live in both, with a different body.
    pub stale: Vec<ObjectKey>,
    /// Deleted in the truth (a customer's stub and a 404 type alike), present in the target.
    pub resurrected: Vec<ObjectKey>,
    /// In the target, never in the truth: a consumer that invents objects. Always a bug.
    pub unknown: Vec<ObjectKey>,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        *self == Diff::default()
    }
}

impl fmt::Display for Diff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "missing {}, stale {}, resurrected {}, unknown {}",
            self.missing.len(),
            self.stale.len(),
            self.resurrected.len(),
            self.unknown.len()
        )
    }
}

/// For a failure message: the top-level fields in which the first `n` of `keys` differ
/// between the target and the truth.
pub fn fields(
    target: &Target,
    truth: &BTreeMap<ObjectKey, TruthState>,
    keys: &[ObjectKey],
    n: usize,
) -> String {
    let mut out = String::new();
    for k in keys.iter().take(n) {
        let got = target.get(k);
        let want = match truth.get(k) {
            Some(TruthState::Live(v)) => Some(v),
            _ => None,
        };
        let differing: Vec<String> = match (got, want) {
            (Some(Value::Object(g)), Some(Value::Object(w))) => w
                .iter()
                .filter(|(f, v)| g.get(*f) != Some(*v))
                .map(|(f, v)| format!("{f}: {} -> {v}", g.get(f).unwrap_or(&Value::Null)))
                .collect(),
            _ => vec![format!("held {}, truth {:?}", got.is_some(), truth.get(k))],
        };
        out += &format!(
            "    {} {:?} {}: {}\n",
            k.scope.as_str(),
            k.ty,
            k.id,
            differing.join("; ")
        );
    }
    out
}

/// `target` against `truth` (`MockStripe::state` at the target's version), over the
/// compared types. An object deleted in the truth is `TruthState::Deleted` whatever its
/// type's delete style (a customer's retrieve answers a stub, a product's a 404): a target
/// holding it is a resurrection, whatever body it holds.
pub fn diff(target: &Target, truth: &BTreeMap<ObjectKey, TruthState>) -> Diff {
    let compared = |k: &ObjectKey| COMPARED.iter().any(|c| c.ty == k.ty);
    let mut d = Diff::default();
    for (key, state) in truth.iter().filter(|(k, _)| compared(k)) {
        match (state, target.get(key)) {
            (TruthState::Live(_), None) => d.missing.push(key.clone()),
            (TruthState::Live(want), Some(got)) if got != want => d.stale.push(key.clone()),
            (TruthState::Deleted, Some(_)) => d.resurrected.push(key.clone()),
            _ => {}
        }
    }
    d.unknown = target
        .keys()
        .filter(|k| !truth.contains_key(*k))
        .cloned()
        .collect();
    d
}
