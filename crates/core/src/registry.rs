//! Static table describing how each synced Stripe entity type is retrieved and listed.

use crate::ids::EntityType;

/// How one entity is fetched by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retrieve {
    /// `GET` the path; `{id}` is replaced by the entity id.
    Direct { path: &'static str },
    /// Stripe has no retrieve endpoint for this type.
    None,
}

/// How entities of one type are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum List {
    /// A list endpoint of its own, with fixed query params.
    TopLevel {
        path: &'static str,
        params: &'static [(&'static str, &'static str)],
    },
    /// Listed per parent; `{parent}` in the path is replaced by the parent id.
    OfParent {
        parent: EntityType,
        embedded_field: &'static str,
        path: &'static str,
    },
}

/// Everything the engine needs to know about one entity type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityInfo {
    pub kind: EntityType,
    /// Stripe's `object` value.
    pub object: &'static str,
    pub retrieve: Retrieve,
    pub list: List,
    /// v1 event types that mean a real delete.
    pub delete_events: &'static [&'static str],
}

static REGISTRY: [EntityInfo; 7] = [
    EntityInfo {
        kind: EntityType::Customer,
        object: "customer",
        retrieve: Retrieve::Direct {
            path: "/v1/customers/{id}",
        },
        list: List::TopLevel {
            path: "/v1/customers",
            params: &[],
        },
        delete_events: &["customer.deleted"],
    },
    EntityInfo {
        kind: EntityType::Product,
        object: "product",
        retrieve: Retrieve::Direct {
            path: "/v1/products/{id}",
        },
        list: List::TopLevel {
            path: "/v1/products",
            params: &[],
        },
        delete_events: &["product.deleted"],
    },
    EntityInfo {
        kind: EntityType::Price,
        object: "price",
        retrieve: Retrieve::Direct {
            path: "/v1/prices/{id}",
        },
        list: List::TopLevel {
            path: "/v1/prices",
            params: &[],
        },
        delete_events: &["price.deleted"],
    },
    EntityInfo {
        kind: EntityType::Subscription,
        object: "subscription",
        retrieve: Retrieve::Direct {
            path: "/v1/subscriptions/{id}",
        },
        list: List::TopLevel {
            path: "/v1/subscriptions",
            params: &[("status", "all")],
        },
        // `customer.subscription.deleted` is a cancel, not a delete.
        delete_events: &[],
    },
    EntityInfo {
        kind: EntityType::SubscriptionItem,
        object: "subscription_item",
        retrieve: Retrieve::Direct {
            path: "/v1/subscription_items/{id}",
        },
        list: List::OfParent {
            parent: EntityType::Subscription,
            embedded_field: "items",
            path: "/v1/subscription_items?subscription={parent}",
        },
        delete_events: &[],
    },
    EntityInfo {
        kind: EntityType::Invoice,
        object: "invoice",
        retrieve: Retrieve::Direct {
            path: "/v1/invoices/{id}",
        },
        list: List::TopLevel {
            path: "/v1/invoices",
            params: &[],
        },
        delete_events: &["invoice.deleted"],
    },
    EntityInfo {
        kind: EntityType::InvoiceLineItem,
        object: "line_item",
        retrieve: Retrieve::None,
        list: List::OfParent {
            parent: EntityType::Invoice,
            embedded_field: "lines",
            path: "/v1/invoices/{parent}/lines",
        },
        delete_events: &[],
    },
];

/// The registry entry for `kind`.
pub fn info(kind: EntityType) -> &'static EntityInfo {
    REGISTRY
        .iter()
        .find(|e| e.kind == kind)
        .expect("every EntityType has a registry entry")
}

/// The entity type whose Stripe `object` value is `object`.
pub fn by_object(object: &str) -> Option<EntityType> {
    REGISTRY.iter().find(|e| e.object == object).map(|e| e.kind)
}

/// Types whose list is `OfParent { parent: kind }`.
pub fn children(kind: EntityType) -> Vec<EntityType> {
    REGISTRY
        .iter()
        .filter(|e| matches!(e.list, List::OfParent { parent, .. } if parent == kind))
        .map(|e| e.kind)
        .collect()
}

/// Whether `event_type` is a real delete of `kind`. `event_type` may carry the
/// thin-event prefix "v1.".
pub fn is_delete_event(kind: EntityType, event_type: &str) -> bool {
    let event_type = event_type.strip_prefix("v1.").unwrap_or(event_type);
    info(kind).delete_events.contains(&event_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_type_has_an_entry_and_objects_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for t in EntityType::all() {
            assert_eq!(info(*t).kind, *t);
            assert!(seen.insert(info(*t).object));
        }
        assert_eq!(by_object("line_item"), Some(EntityType::InvoiceLineItem));
        assert_eq!(by_object("charge"), None);
    }

    #[test]
    fn a_subscription_cancel_is_not_a_delete() {
        assert!(!is_delete_event(
            EntityType::Subscription,
            "customer.subscription.deleted"
        ));
        assert!(is_delete_event(EntityType::Customer, "customer.deleted"));
        assert!(is_delete_event(EntityType::Customer, "v1.customer.deleted"));
        assert!(!is_delete_event(EntityType::Customer, "customer.updated"));
    }

    #[test]
    fn parents_and_children() {
        assert_eq!(
            children(EntityType::Subscription),
            vec![EntityType::SubscriptionItem]
        );
        assert_eq!(
            children(EntityType::Invoice),
            vec![EntityType::InvoiceLineItem]
        );
        assert!(children(EntityType::Customer).is_empty());
        assert!(matches!(
            info(EntityType::InvoiceLineItem).retrieve,
            Retrieve::None
        ));
        assert!(
            matches!(info(EntityType::Subscription).list, List::TopLevel { params, .. } if params == [("status", "all")])
        );
    }
}
