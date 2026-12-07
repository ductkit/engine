//! Behaviour tags (spec 13.4): every behavioural claim says where it comes from.

use crate::flows::{
    catalog_claims, checkout_claims, flow_decls, invoice_claims, payment_claims,
    subscription_claims,
};

/// The source of one behavioural claim.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tag {
    /// Observed on a real sandbox; cites a row of `docs/stripe-mock-calibration.md`.
    Calibrated(&'static str),
    /// Stated in Stripe's documentation; cites the URL.
    Documented(&'static str),
    /// Our guess. Each one is a to-do.
    Assumed(&'static str),
}

/// One tagged claim.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Claim {
    /// Where the claim is made: the flow's name.
    pub area: &'static str,
    /// What is claimed: the step (or step outcome) whose event order is declared, or a
    /// silent write.
    pub what: &'static str,
    pub tag: Tag,
}

/// Every tagged claim: one per outcome of each flow step (its event order), and the flows'
/// other claims: what an event shows, each silent write and what the switch does with it.
pub fn claims() -> Vec<Claim> {
    flow_decls()
        .into_iter()
        .flat_map(|flow| {
            flow.steps.iter().flat_map(move |step| {
                step.outcomes().into_iter().map(move |o| Claim {
                    area: flow.name,
                    what: o.name,
                    tag: o.tag,
                })
            })
        })
        .chain(catalog_claims())
        .chain(payment_claims())
        .chain(invoice_claims())
        .chain(subscription_claims())
        .chain(checkout_claims())
        .collect()
}
