//! The product and price flows. Archiving sets `active: false`; the object stays listed.
//! A change that leaves the object as it was emits nothing.

use super::{Ev, FlowDecl, FlowError, Request, Run, StepDecl};
use crate::registry::ObjectType;
use crate::tags::Claim;
use crate::tags::Tag;
use crate::truth::Origin;
use crate::types::price::{Interval, Price, Recurring};
use crate::types::product::Product;
use crate::write::Announce;

/// The created and updated events A.19 saw for products and prices.
const A19: Tag = Tag::Calibrated("A.19");
/// An archive: an update setting `active: false`.
const ARCHIVE: Tag = Tag::Assumed(
    "A.19's mock column has archiving as an update and H.2 archived a product, but neither \
     records the event an archive sends",
);

/// A single-step request flow.
const fn request(name: &'static str, events: &'static [Ev], tag: Tag) -> [StepDecl; 1] {
    [StepDecl {
        name,
        origin: Origin::Request,
        request: Request::Own,
        events,
        tag,
        otherwise: &[],
    }]
}

pub(crate) static CREATE_PRODUCT: FlowDecl = FlowDecl {
    name: "create_product",
    steps: &request("create", &[Ev::One("product.created")], A19),
};

pub(crate) static UPDATE_PRODUCT: FlowDecl = FlowDecl {
    name: "update_product",
    steps: &request("update", &[Ev::Opt("product.updated")], A19),
};

pub(crate) static ARCHIVE_PRODUCT: FlowDecl = FlowDecl {
    name: "archive_product",
    steps: &request("archive", &[Ev::Opt("product.updated")], ARCHIVE),
};

/// Only a product no price names; afterwards a retrieve answers 404.
pub(crate) static DELETE_PRODUCT: FlowDecl = FlowDecl {
    name: "delete_product",
    steps: &request(
        "delete",
        &[Ev::One("product.deleted")],
        Tag::Calibrated("T.2"),
    ),
};

pub(crate) static CREATE_PRICE: FlowDecl = FlowDecl {
    name: "create_price",
    steps: &request("create", &[Ev::One("price.created")], A19),
};

/// A recurring price's longest interval, the refusal's evidence.
const INTERVAL_LIMIT: Tag = Tag::Assumed(
    "the vendored specs describe the limit for `POST /v1/plans` `interval_count` (\"Maximum of three years interval allowed (3 years, 36 months, or 156 weeks)\"), not for a price's `recurring.interval_count`; a day interval's limit (1,095 days), the refusal of 0 and the message are ours; not observed",
);

/// The catalog flows' claims besides their event orders.
pub(crate) fn claims() -> Vec<Claim> {
    vec![Claim {
        area: "create_price",
        what: "a recurring price whose interval_count is 0 or makes an interval longer than three years (36 months, 3 years, 156 weeks or 1,095 days) is refused before any write",
        tag: INTERVAL_LIMIT,
    }]
}

/// Whether `r`'s interval is at least one unit and at most three years.
fn interval_allowed(r: &Recurring) -> bool {
    let most = match r.interval {
        Interval::Day => 1_095,
        Interval::Week => 156,
        Interval::Month => 36,
        Interval::Year => 3,
    };
    (1..=most).contains(&r.interval_count)
}

pub(crate) static UPDATE_PRICE: FlowDecl = FlowDecl {
    name: "update_price",
    steps: &request("update", &[Ev::Opt("price.updated")], A19),
};

pub(crate) static ARCHIVE_PRICE: FlowDecl = FlowDecl {
    name: "archive_price",
    steps: &request("archive", &[Ev::Opt("price.updated")], ARCHIVE),
};

const PRODUCT_CREATED: Announce = Announce::Events(&["product.created"]);
const PRODUCT_UPDATED: Announce = Announce::Events(&["product.updated"]);
const PRODUCT_DELETED: Announce = Announce::Events(&["product.deleted"]);
const PRICE_CREATED: Announce = Announce::Events(&["price.created"]);
const PRICE_UPDATED: Announce = Announce::Events(&["price.updated"]);

pub(crate) fn create_product(run: &mut Run, name: String) -> Result<(), FlowError> {
    let id = run.new_id(ObjectType::Product);
    let now = run.now();
    let product = Product {
        id: id.clone(),
        created: now,
        updated: now,
        name,
        active: true,
    };
    run.step(1, |s| s.create(id, product, PRODUCT_CREATED));
    Ok(())
}

pub(crate) fn update_product(run: &mut Run, id: &str, name: String) -> Result<(), FlowError> {
    run.live::<Product>(id)?;
    run.step(1, |s| {
        let now = s.now();
        s.update::<Product>(
            id,
            |p| {
                if p.name != name {
                    p.name = name;
                    p.updated = now;
                }
            },
            PRODUCT_UPDATED,
        )
    });
    Ok(())
}

pub(crate) fn archive_product(run: &mut Run, id: &str) -> Result<(), FlowError> {
    run.live::<Product>(id)?;
    run.step(1, |s| {
        let now = s.now();
        s.update::<Product>(
            id,
            |p| {
                if p.active {
                    p.active = false;
                    p.updated = now;
                }
            },
            PRODUCT_UPDATED,
        )
    });
    Ok(())
}

pub(crate) fn delete_product(run: &mut Run, id: &str) -> Result<(), FlowError> {
    run.live::<Product>(id)?;
    if run.any::<Price>(|p| p.product == id) {
        return Err(FlowError::Refused("product has prices"));
    }
    run.step(1, |s| s.delete(ObjectType::Product, id, PRODUCT_DELETED));
    Ok(())
}

pub(crate) fn create_price(
    run: &mut Run,
    product: String,
    unit_amount: i64,
    currency: String,
    recurring: Option<Recurring>,
) -> Result<(), FlowError> {
    run.live::<Product>(&product)?;
    if recurring.as_ref().is_some_and(|r| !interval_allowed(r)) {
        return Err(FlowError::Refused(
            "a recurring interval must be at least 1 and at most three years",
        ));
    }
    let id = run.new_id(ObjectType::Price);
    let price = Price {
        id: id.clone(),
        created: run.now(),
        product,
        active: true,
        currency,
        unit_amount,
        recurring,
        nickname: None,
    };
    run.step(1, |s| s.create(id, price, PRICE_CREATED));
    Ok(())
}

pub(crate) fn update_price(run: &mut Run, id: &str, nickname: String) -> Result<(), FlowError> {
    run.live::<Price>(id)?;
    run.step(1, |s| {
        s.update::<Price>(id, |p| p.nickname = Some(nickname), PRICE_UPDATED)
    });
    Ok(())
}

pub(crate) fn archive_price(run: &mut Run, id: &str) -> Result<(), FlowError> {
    run.live::<Price>(id)?;
    run.step(1, |s| {
        s.update::<Price>(id, |p| p.active = false, PRICE_UPDATED)
    });
    Ok(())
}
