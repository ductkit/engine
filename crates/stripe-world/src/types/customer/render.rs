//! The customer's renderers: one per distinct shape. Fields the internal model does not carry
//! render as Stripe returns them for a plain customer.

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::List;
use serde::Serialize;
use serde_json::Value;

use super::model::{Address, Customer};
use crate::render::{ExpandTree, empty_included_list};
use crate::view::View;

pub(crate) fn render(view: &View, c: &Customer, expand: &ExpandTree) -> Value {
    match view.version {
        ApiVersion::Acacia => to_value(acacia(c, expand)),
        ApiVersion::Dahlia => to_value(dahlia(c, expand)),
        ApiVersion::Endive => to_value(endive(c, expand)),
    }
}

/// `tax_ids`: absent unless the request expands it. The mock has no tax IDs, so the list
/// is empty.
fn tax_ids<T>(c: &Customer, expand: &ExpandTree) -> Option<List<T>> {
    empty_included_list(expand, "tax_ids", format!("/v1/customers/{}/tax_ids", c.id))
}

/// The `deleted: true` stub. One shape serves every version.
pub(crate) fn render_deleted(view: &View, c: &Customer) -> Value {
    match view.version {
        ApiVersion::Acacia | ApiVersion::Dahlia | ApiVersion::Endive => to_value(deleted(c)),
    }
}

fn to_value(shape: impl Serialize) -> Value {
    serde_json::to_value(shape).expect("a generated shape serializes")
}

fn acacia(c: &Customer, expand: &ExpandTree) -> acacia::Customer {
    acacia::Customer {
        address: Some(c.address.as_ref().map(address)),
        balance: Some(c.balance),
        cash_balance: None,
        created: c.created.unix_seconds(),
        currency: Some(c.currency.clone()),
        default_source: Some(None),
        delinquent: Some(Some(c.delinquent)),
        description: Some(c.description.clone()),
        discount: Some(None),
        email: Some(c.email.clone()),
        id: c.id.clone(),
        invoice_credit_balance: None,
        invoice_prefix: Some(Some(c.invoice_prefix.clone())),
        invoice_settings: Some(invoice_settings()),
        livemode: false,
        metadata: Some(c.metadata.clone()),
        name: Some(c.name.clone()),
        // Absent from every real customer (calibration B.1).
        next_invoice_sequence: None,
        object: acacia::CustomerObject::Customer,
        phone: Some(None),
        preferred_locales: Some(Some(Vec::new())),
        shipping: Some(None),
        sources: None,
        subscriptions: None,
        tax: None,
        tax_exempt: Some(Some(acacia::CustomerTaxExempt::None)),
        tax_ids: tax_ids(c, expand),
        test_clock: Some(None),
    }
}

fn dahlia(c: &Customer, expand: &ExpandTree) -> dahlia::Customer {
    dahlia::Customer {
        address: Some(c.address.as_ref().map(address)),
        balance: Some(c.balance),
        // Stripe omits the non-nullable names until they are set.
        business_name: None,
        cash_balance: None,
        created: c.created.unix_seconds(),
        currency: Some(c.currency.clone()),
        customer_account: Some(None),
        default_source: Some(None),
        delinquent: Some(Some(c.delinquent)),
        description: Some(c.description.clone()),
        discount: Some(None),
        email: Some(c.email.clone()),
        id: c.id.clone(),
        individual_name: None,
        invoice_credit_balance: None,
        invoice_prefix: Some(Some(c.invoice_prefix.clone())),
        invoice_settings: Some(invoice_settings()),
        livemode: false,
        metadata: Some(c.metadata.clone()),
        name: Some(c.name.clone()),
        next_invoice_sequence: None,
        object: dahlia::CustomerObject::Customer,
        phone: Some(None),
        preferred_locales: Some(Some(Vec::new())),
        shipping: Some(None),
        sources: None,
        subscriptions: None,
        tax: None,
        tax_exempt: Some(Some(dahlia::CustomerTaxExempt::None)),
        tax_ids: tax_ids(c, expand),
        test_clock: Some(None),
    }
}

fn endive(c: &Customer, expand: &ExpandTree) -> endive::Customer {
    endive::Customer {
        address: Some(c.address.as_ref().map(address)),
        balance: Some(c.balance),
        business_name: None,
        cash_balance: None,
        created: c.created.unix_seconds(),
        currency: Some(c.currency.clone()),
        customer_account: Some(None),
        default_source: Some(None),
        delinquent: Some(Some(c.delinquent)),
        description: Some(c.description.clone()),
        discount: Some(None),
        email: Some(c.email.clone()),
        id: c.id.clone(),
        individual_name: None,
        invoice_credit_balance: None,
        invoice_prefix: Some(Some(c.invoice_prefix.clone())),
        invoice_settings: Some(invoice_settings()),
        livemode: false,
        metadata: Some(c.metadata.clone()),
        name: Some(c.name.clone()),
        next_invoice_sequence: None,
        object: endive::CustomerObject::Customer,
        phone: Some(None),
        preferred_locales: Some(Some(Vec::new())),
        shipping: Some(None),
        sources: None,
        subscriptions: None,
        tax: None,
        tax_exempt: Some(Some(endive::CustomerTaxExempt::None)),
        tax_ids: tax_ids(c, expand),
        test_clock: Some(None),
    }
}

/// Shared by every version.
fn deleted(c: &Customer) -> acacia::DeletedCustomer {
    acacia::DeletedCustomer {
        deleted: true,
        id: c.id.clone(),
        object: acacia::DeletedCustomerObject::Customer,
    }
}

/// Shared by every version. Every key is present, `null` when unset.
pub(crate) fn address(a: &Address) -> acacia::Address {
    acacia::Address {
        city: Some(a.city.clone()),
        country: Some(a.country.clone()),
        line1: Some(a.line1.clone()),
        line2: Some(a.line2.clone()),
        postal_code: Some(a.postal_code.clone()),
        state: Some(a.state.clone()),
    }
}

/// Shared by every version: a customer with no invoice settings.
fn invoice_settings() -> acacia::InvoiceSettingCustomerSetting {
    acacia::InvoiceSettingCustomerSetting {
        custom_fields: Some(None),
        default_payment_method: Some(None),
        footer: Some(None),
        rendering_options: Some(None),
    }
}
