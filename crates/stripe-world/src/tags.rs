//! Behaviour tags (spec 13.4): every behavioural claim says where it comes from.

use crate::flows::flow_decls;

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
    /// What is claimed: the step whose event order is declared.
    pub what: &'static str,
    pub tag: Tag,
}

/// Every tagged claim: one per flow step's event order, and one per silent write's evidence
/// (none yet).
pub fn claims() -> Vec<Claim> {
    flow_decls()
        .into_iter()
        .flat_map(|flow| {
            flow.steps.iter().map(move |step| Claim {
                area: flow.name,
                what: step.name,
                tag: step.tag,
            })
        })
        .collect()
}
