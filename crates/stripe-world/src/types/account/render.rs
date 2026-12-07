//! The account's renderer: a v1 Standard account (calibration J.4), the same at every
//! version but for the nested shapes the versions add. The body is built once and read
//! through each version's generated `Account`, which refuses any field the version lacks.
//!
//! Fixed values, the same for every account: `type: standard`, a Standard controller
//! (J.4), `card_payments` and `transfers` active, charges and payouts enabled, details
//! submitted, no requirements, `default_currency: usd`, `business_type: null`, the
//! settings Stripe returns for a new account with every value unset (dashboard timezone
//! `Etc/UTC`), an empty external accounts list and terms accepted at `created`.

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::model::Account;
use crate::render::ExpandTree;
use crate::view::View;

pub(crate) fn render(view: &View, a: &Account, _expand: &ExpandTree) -> Value {
    render_at(view.version, a)
}

/// The account at `version`.
pub(crate) fn render_at(version: ApiVersion, a: &Account) -> Value {
    let body = body(a);
    match version {
        ApiVersion::Acacia => through::<acacia::Account>(body),
        ApiVersion::Dahlia => through::<dahlia::Account>(body),
        ApiVersion::Endive => through::<endive::Account>(body),
    }
}

/// The platform's Connect application: the `data.object` of `account.application.*`. The
/// same shape at every version.
pub(crate) fn application() -> Value {
    through::<acacia::Application>(json!({
        "id": "ca_MockPlatformApplication",
        "object": "application",
        "name": "Mock platform",
    }))
}

/// `body` read as the generated shape `T` and written back: a field `T` lacks panics.
fn through<T: DeserializeOwned + Serialize>(body: Value) -> Value {
    let shape: T = serde_path_to_error::deserialize(&body).unwrap_or_else(|e| {
        panic!(
            "the account body does not fit {} at {}: {}",
            std::any::type_name::<T>(),
            e.path(),
            e.inner()
        )
    });
    serde_json::to_value(shape).expect("a generated shape serializes")
}

fn body(a: &Account) -> Value {
    let created = a.created.unix_seconds();
    let no_requirements = json!({
        "alternatives": [],
        "current_deadline": null,
        "currently_due": [],
        "disabled_reason": null,
        "errors": [],
        "eventually_due": [],
        "past_due": [],
        "pending_verification": [],
    });
    json!({
        "business_profile": {
            "annual_revenue": null,
            "estimated_worker_count": null,
            "mcc": null,
            "name": a.business_name,
            "product_description": null,
            "support_address": null,
            "support_email": null,
            "support_phone": null,
            "support_url": null,
            "url": null,
        },
        "business_type": null,
        "capabilities": {"card_payments": "active", "transfers": "active"},
        "charges_enabled": true,
        "controller": {
            "fees": {"payer": "account"},
            "is_controller": true,
            "losses": {"payments": "stripe"},
            "requirement_collection": "stripe",
            "stripe_dashboard": {"type": "full"},
            "type": "application",
        },
        "country": a.country,
        "created": created,
        "default_currency": "usd",
        "details_submitted": true,
        "email": a.email,
        "external_accounts": {
            "object": "list",
            "data": [],
            "has_more": false,
            "url": format!("/v1/accounts/{}/external_accounts", a.id),
        },
        "future_requirements": no_requirements,
        "id": a.id,
        "metadata": {},
        "object": "account",
        "payouts_enabled": true,
        "requirements": no_requirements,
        "settings": {
            "branding": {
                "icon": null,
                "logo": null,
                "primary_color": null,
                "secondary_color": null,
            },
            "card_payments": {
                "decline_on": {"avs_failure": false, "cvc_failure": false},
                "statement_descriptor_prefix": null,
                "statement_descriptor_prefix_kana": null,
                "statement_descriptor_prefix_kanji": null,
            },
            "dashboard": {"display_name": a.business_name, "timezone": "Etc/UTC"},
            "payments": {
                "statement_descriptor": null,
                "statement_descriptor_kana": null,
                "statement_descriptor_kanji": null,
            },
        },
        "tos_acceptance": {"date": created, "ip": null, "user_agent": null},
        "type": "standard",
    })
}
