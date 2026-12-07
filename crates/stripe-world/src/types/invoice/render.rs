//! The invoice's renderers: one per distinct shape. Its lines are embedded as their own
//! renderers draw them, and its amounts are summed over its live lines. From dahlia its
//! payments are includable; acacia names the paying intent and charge instead. Fields the model does
//! not carry render as Stripe returns them for an invoice with no discount, tax, credit note
//! or shipping (values carried from v1).

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::{Expandable, List};
use serde_json::Value;

use super::model::{BillingReason, CollectionMethod, InvStatus, Invoice};
use crate::registry::{Model, ObjectType};
use crate::render::{ExpandTree, embedded_list, included_list, link, link_opt, linked, to_value};
use crate::time::SimTime;
use crate::types::customer::Customer;
use crate::types::invoice_line_item::{self, InvoiceLineItem};
use crate::types::invoice_payment::{self, InvoicePayment};
use crate::types::payment_intent::PaymentIntent;
use crate::types::subscription::render::issuer;
use crate::view::{Found, View};

/// The account the mock's invoices name (carried from v1).
const ACCOUNT_COUNTRY: &str = "US";
const ACCOUNT_NAME: &str = "ductkit mock";

pub(crate) fn render(view: &View, i: &Invoice, expand: &ExpandTree) -> Value {
    let customer = link(view, expand, "customer", ObjectType::Customer, &i.customer);
    match view.version {
        ApiVersion::Acacia => {
            let subscription = i
                .subscription
                .as_deref()
                .map(|id| link(view, expand, "subscription", ObjectType::Subscription, id));
            let payment = AcaciaPayment::of(view, i, expand);
            to_value(acacia(view, i, customer, subscription, payment))
        }
        ApiVersion::Dahlia => to_value(dahlia(view, i, customer, expand)),
        ApiVersion::Endive => to_value(endive(view, i, customer, expand)),
    }
}

/// Acacia's `payment_intent` and `charge`: the intent of the invoice's first invoice
/// payment and that intent's latest charge (spec 6.1). The newer versions list the
/// payments instead.
struct AcaciaPayment {
    payment_intent: Option<Expandable<Value>>,
    charge: Option<Expandable<Value>>,
}

impl AcaciaPayment {
    fn of(view: &View, i: &Invoice, expand: &ExpandTree) -> AcaciaPayment {
        let intent = view
            .children(ObjectType::Invoice, &i.id, ObjectType::InvoicePayment)
            .first()
            .and_then(|o| InvoicePayment::of(o.state()))
            .map(|p| linked::<PaymentIntent>(view, &p.payment_intent));
        AcaciaPayment {
            payment_intent: link_opt(
                view,
                expand,
                "payment_intent",
                ObjectType::PaymentIntent,
                intent.map(|p| p.id.as_str()),
            ),
            charge: link_opt(
                view,
                expand,
                "charge",
                ObjectType::Charge,
                intent.and_then(|p| p.latest_charge.as_deref()),
            ),
        }
    }
}

/// The includable `payments` (from dahlia): `None` unless the request expands it.
fn payments(view: &View, i: &Invoice, expand: &ExpandTree) -> Option<List<dahlia::InvoicePayment>> {
    included_list(
        view,
        expand,
        ObjectType::Invoice,
        &i.id,
        "payments",
        |o, sub| {
            invoice_payment::render::shape(view, InvoicePayment::of(o).expect("a payment"), sub)
        },
    )
}

/// The amounts of an invoice, which are not stored (spec 6.1). With no discount, tax or
/// credit note, `subtotal`, `total` and `amount_due` are the sum of the live lines;
/// `amount_paid` is the total once paid, else 0.
pub(crate) struct Amounts {
    pub(crate) subtotal: i64,
    pub(crate) total: i64,
    pub(crate) amount_due: i64,
    pub(crate) amount_paid: i64,
    pub(crate) amount_remaining: i64,
}

pub(crate) fn amounts(view: &View, i: &Invoice) -> Amounts {
    let subtotal: i64 = view
        .children(ObjectType::Invoice, &i.id, ObjectType::InvoiceLineItem)
        .iter()
        .filter_map(|o| InvoiceLineItem::of(o.state()))
        .map(|l| l.amount)
        .sum();
    let amount_paid = if i.status == InvStatus::Paid {
        subtotal
    } else {
        0
    };
    Amounts {
        subtotal,
        total: subtotal,
        amount_due: subtotal,
        amount_paid,
        amount_remaining: subtotal - amount_paid,
    }
}

/// The embedded `lines`, each rendered by the line's renderer of the shape `line`.
fn lines<T>(view: &View, i: &Invoice, line: impl Fn(&View, &InvoiceLineItem) -> T) -> List<T> {
    embedded_list(view, ObjectType::Invoice, &i.id, "lines", |o| {
        line(view, InvoiceLineItem::of(o).expect("a line"))
    })
}

fn secs(t: Option<SimTime>) -> Option<i64> {
    t.map(SimTime::unix_seconds)
}

/// Once finalized, an invoice is effective and has an ending balance (carried from v1).
fn effective_at(i: &Invoice) -> Option<i64> {
    secs(i.finalized_at)
}

/// The invoice's `customer_email` and `customer_name`: a draft's are its customer's current
/// values, as of the view (T.11 for the name; a deleted customer's last state, assumed);
/// once it leaves `draft` (finalized, or marked uncollectible in the customer-delete
/// cascade), the copies frozen then (spec 6.1).
struct CustomerCopies {
    email: Option<String>,
    name: Option<String>,
}

impl CustomerCopies {
    fn of(view: &View, i: &Invoice) -> CustomerCopies {
        if i.status == InvStatus::Draft
            && let Some(Found::Live(c) | Found::Deleted(c)) =
                view.find(ObjectType::Customer, &i.customer)
            && let Some(c) = Customer::of(c.state())
        {
            return CustomerCopies {
                email: c.email.clone(),
                name: c.name.clone(),
            };
        }
        CustomerCopies {
            email: i.customer_email.clone(),
            name: i.customer_name.clone(),
        }
    }
}

fn ending_balance(i: &Invoice) -> Option<i64> {
    i.finalized_at.map(|_| 0)
}

fn acacia(
    view: &View,
    i: &Invoice,
    customer: Expandable<Value>,
    subscription: Option<Expandable<Value>>,
    payment: AcaciaPayment,
) -> acacia::Invoice {
    use acacia::{
        AutomaticTax, InvoiceBillingReason as Reason, InvoiceCollectionMethod as Method,
        InvoiceCustomerTaxExempt, InvoiceObject, InvoiceStatus as Status, InvoicesPaymentSettings,
        SubscriptionDetailsData,
    };
    let a = amounts(view, i);
    let copies = CustomerCopies::of(view, i);
    acacia::Invoice {
        account_country: Some(Some(ACCOUNT_COUNTRY.into())),
        account_name: Some(Some(ACCOUNT_NAME.into())),
        account_tax_ids: Some(None),
        amount_due: a.amount_due,
        amount_paid: a.amount_paid,
        amount_remaining: a.amount_remaining,
        amount_shipping: 0,
        application: Some(None),
        application_fee_amount: Some(None),
        attempt_count: i64::from(i.attempt_count),
        attempted: i.attempt_count > 0,
        auto_advance: Some(i.auto_advance),
        automatic_tax: AutomaticTax {
            disabled_reason: Some(None),
            enabled: false,
            liability: Some(None),
            status: Some(None),
        },
        automatically_finalizes_at: Some(secs(i.automatically_finalizes_at)),
        billing_reason: Some(Some(match i.billing_reason {
            BillingReason::SubscriptionCreate => Reason::SubscriptionCreate,
            BillingReason::SubscriptionCycle => Reason::SubscriptionCycle,
            BillingReason::Manual => Reason::Manual,
        })),
        charge: Some(payment.charge),
        collection_method: match i.collection_method {
            CollectionMethod::ChargeAutomatically => Method::ChargeAutomatically,
            CollectionMethod::SendInvoice => Method::SendInvoice,
        },
        created: i.created.unix_seconds(),
        currency: i.currency.clone(),
        custom_fields: Some(None),
        customer: Some(Some(customer)),
        customer_address: Some(None),
        customer_email: Some(copies.email.clone()),
        customer_name: Some(copies.name.clone()),
        customer_phone: Some(None),
        customer_shipping: Some(None),
        customer_tax_exempt: Some(Some(InvoiceCustomerTaxExempt::None)),
        customer_tax_ids: Some(Some(Vec::new())),
        default_payment_method: Some(None),
        default_source: Some(None),
        default_tax_rates: Vec::new(),
        description: Some(None),
        discount: Some(None),
        discounts: Vec::new(),
        due_date: Some(None),
        effective_at: Some(effective_at(i)),
        ending_balance: Some(ending_balance(i)),
        footer: Some(None),
        from_invoice: Some(None),
        hosted_invoice_url: Some(None),
        id: Some(i.id.clone()),
        invoice_pdf: Some(None),
        issuer: issuer(),
        last_finalization_error: Some(None),
        latest_revision: Some(None),
        lines: lines(view, i, invoice_line_item::render::acacia),
        livemode: false,
        metadata: Some(Some(i.metadata.clone())),
        next_payment_attempt: Some(i.next_payment_attempt.map(|t| t.unix_seconds())),
        number: Some(i.number.clone()),
        object: InvoiceObject::Invoice,
        on_behalf_of: Some(None),
        // Acacia's (spec 7.3); the mock never marks an invoice paid outside Stripe.
        paid: i.status == InvStatus::Paid,
        paid_out_of_band: false,
        payment_intent: Some(payment.payment_intent),
        payment_settings: InvoicesPaymentSettings {
            default_mandate: Some(None),
            payment_method_options: Some(None),
            payment_method_types: Some(None),
        },
        period_end: i.period_end.unix_seconds(),
        period_start: i.period_start.unix_seconds(),
        post_payment_credit_notes_amount: 0,
        pre_payment_credit_notes_amount: 0,
        quote: Some(None),
        receipt_number: Some(None),
        rendering: Some(None),
        shipping_cost: Some(None),
        shipping_details: Some(None),
        starting_balance: 0,
        statement_descriptor: Some(None),
        status: Some(Some(match i.status {
            InvStatus::Draft => Status::Draft,
            InvStatus::Open => Status::Open,
            InvStatus::Paid => Status::Paid,
            InvStatus::Void => Status::Void,
            InvStatus::Uncollectible => Status::Uncollectible,
        })),
        status_transitions: status_transitions(i),
        subscription_details: Some(subscription.as_ref().map(|_| SubscriptionDetailsData {
            metadata: Some(Some(BTreeMap::new())),
        })),
        subscription: Some(subscription),
        subscription_proration_date: None,
        subtotal: a.subtotal,
        subtotal_excluding_tax: Some(Some(a.subtotal)),
        tax: Some(None),
        test_clock: Some(None),
        threshold_reason: None,
        total: a.total,
        total_discount_amounts: Some(Some(Vec::new())),
        total_excluding_tax: Some(Some(a.total)),
        total_pretax_credit_amounts: Some(Some(Vec::new())),
        total_tax_amounts: Vec::new(),
        transfer_data: Some(None),
        webhooks_delivered_at: Some(secs(i.webhooks_delivered_at)),
    }
}

fn dahlia(
    view: &View,
    i: &Invoice,
    customer: Expandable<Value>,
    expand: &ExpandTree,
) -> dahlia::Invoice {
    use dahlia::{
        InvoiceBillingReason as Reason, InvoiceCollectionMethod as Method,
        InvoiceCustomerTaxExempt, InvoiceObject, InvoiceStatus as Status, InvoicesPaymentSettings,
    };
    let a = amounts(view, i);
    let copies = CustomerCopies::of(view, i);
    dahlia::Invoice {
        account_country: Some(Some(ACCOUNT_COUNTRY.into())),
        account_name: Some(Some(ACCOUNT_NAME.into())),
        account_tax_ids: Some(None),
        amount_due: a.amount_due,
        amount_overpaid: 0,
        amount_paid: a.amount_paid,
        amount_paid_off_stripe: 0,
        amount_remaining: a.amount_remaining,
        amount_shipping: 0,
        application: Some(None),
        attempt_count: i64::from(i.attempt_count),
        attempted: i.attempt_count > 0,
        auto_advance: i.auto_advance,
        automatic_tax: automatic_tax(),
        automatically_finalizes_at: Some(secs(i.automatically_finalizes_at)),
        billing_reason: Some(Some(match i.billing_reason {
            BillingReason::SubscriptionCreate => Reason::SubscriptionCreate,
            BillingReason::SubscriptionCycle => Reason::SubscriptionCycle,
            BillingReason::Manual => Reason::Manual,
        })),
        collection_method: match i.collection_method {
            CollectionMethod::ChargeAutomatically => Method::ChargeAutomatically,
            CollectionMethod::SendInvoice => Method::SendInvoice,
        },
        confirmation_secret: None,
        created: i.created.unix_seconds(),
        currency: i.currency.clone(),
        custom_fields: Some(None),
        customer,
        customer_account: Some(None),
        customer_address: Some(None),
        customer_email: Some(copies.email.clone()),
        customer_name: Some(copies.name.clone()),
        customer_phone: Some(None),
        customer_shipping: Some(None),
        customer_tax_exempt: Some(Some(InvoiceCustomerTaxExempt::None)),
        customer_tax_ids: Some(Some(Vec::new())),
        default_payment_method: Some(None),
        default_source: Some(None),
        default_tax_rates: Vec::new(),
        description: Some(None),
        discounts: Vec::new(),
        due_date: Some(None),
        effective_at: Some(effective_at(i)),
        ending_balance: Some(ending_balance(i)),
        footer: Some(None),
        from_invoice: Some(None),
        hosted_invoice_url: Some(None),
        id: i.id.clone(),
        invoice_pdf: Some(None),
        issuer: issuer(),
        last_finalization_error: Some(None),
        latest_revision: Some(None),
        lines: lines(view, i, invoice_line_item::render::dahlia_endive),
        livemode: false,
        metadata: Some(Some(i.metadata.clone())),
        next_payment_attempt: Some(i.next_payment_attempt.map(|t| t.unix_seconds())),
        number: Some(i.number.clone()),
        object: InvoiceObject::Invoice,
        on_behalf_of: Some(None),
        parent: Some(parent(i)),
        payment_settings: InvoicesPaymentSettings {
            default_mandate: Some(None),
            payment_method_options: Some(None),
            payment_method_types: Some(None),
        },
        // Includable only.
        payments: payments(view, i, expand),
        period_end: i.period_end.unix_seconds(),
        period_start: i.period_start.unix_seconds(),
        post_payment_credit_notes_amount: 0,
        pre_payment_credit_notes_amount: 0,
        receipt_number: Some(None),
        rendering: Some(None),
        shipping_cost: Some(None),
        shipping_details: Some(None),
        starting_balance: 0,
        statement_descriptor: Some(None),
        status: Some(Some(match i.status {
            InvStatus::Draft => Status::Draft,
            InvStatus::Open => Status::Open,
            InvStatus::Paid => Status::Paid,
            InvStatus::Void => Status::Void,
            InvStatus::Uncollectible => Status::Uncollectible,
        })),
        status_transitions: status_transitions(i),
        subtotal: a.subtotal,
        subtotal_excluding_tax: Some(Some(a.subtotal)),
        test_clock: Some(None),
        threshold_reason: None,
        total: a.total,
        total_discount_amounts: Some(Some(Vec::new())),
        total_excluding_tax: Some(Some(a.total)),
        total_pretax_credit_amounts: Some(Some(Vec::new())),
        total_taxes: Some(Some(Vec::new())),
        webhooks_delivered_at: Some(secs(i.webhooks_delivered_at)),
    }
}

fn endive(
    view: &View,
    i: &Invoice,
    customer: Expandable<Value>,
    expand: &ExpandTree,
) -> endive::Invoice {
    use endive::{
        InvoiceBillingReason as Reason, InvoiceCollectionMethod as Method,
        InvoiceCustomerTaxExempt, InvoiceObject, InvoiceStatus as Status, InvoicesPaymentSettings,
    };
    let a = amounts(view, i);
    let copies = CustomerCopies::of(view, i);
    endive::Invoice {
        account_country: Some(Some(ACCOUNT_COUNTRY.into())),
        account_name: Some(Some(ACCOUNT_NAME.into())),
        account_tax_ids: Some(None),
        amount_due: a.amount_due,
        amount_overpaid: 0,
        amount_paid: a.amount_paid,
        amount_paid_off_stripe: 0,
        amount_remaining: a.amount_remaining,
        amount_shipping: 0,
        application: Some(None),
        attempt_count: i64::from(i.attempt_count),
        attempted: i.attempt_count > 0,
        auto_advance: i.auto_advance,
        automatic_tax: automatic_tax(),
        automatically_finalizes_at: Some(secs(i.automatically_finalizes_at)),
        billing_reason: Some(Some(match i.billing_reason {
            BillingReason::SubscriptionCreate => Reason::SubscriptionCreate,
            BillingReason::SubscriptionCycle => Reason::SubscriptionCycle,
            BillingReason::Manual => Reason::Manual,
        })),
        collection_method: match i.collection_method {
            CollectionMethod::ChargeAutomatically => Method::ChargeAutomatically,
            CollectionMethod::SendInvoice => Method::SendInvoice,
        },
        confirmation_secret: None,
        created: i.created.unix_seconds(),
        currency: i.currency.clone(),
        custom_fields: Some(None),
        customer,
        customer_account: Some(None),
        customer_address: Some(None),
        customer_email: Some(copies.email.clone()),
        customer_name: Some(copies.name.clone()),
        customer_phone: Some(None),
        customer_shipping: Some(None),
        customer_tax_exempt: Some(Some(InvoiceCustomerTaxExempt::None)),
        customer_tax_ids: Some(Some(Vec::new())),
        default_payment_method: Some(None),
        default_source: Some(None),
        default_tax_rates: Vec::new(),
        description: Some(None),
        discounts: Vec::new(),
        due_date: Some(None),
        effective_at: Some(effective_at(i)),
        ending_balance: Some(ending_balance(i)),
        footer: Some(None),
        from_invoice: Some(None),
        hosted_invoice_url: Some(None),
        id: i.id.clone(),
        invoice_pdf: Some(None),
        issuer: issuer(),
        last_finalization_error: Some(None),
        latest_revision: Some(None),
        lines: lines(view, i, invoice_line_item::render::dahlia_endive),
        livemode: false,
        metadata: Some(Some(i.metadata.clone())),
        next_payment_attempt: Some(i.next_payment_attempt.map(|t| t.unix_seconds())),
        number: Some(i.number.clone()),
        object: InvoiceObject::Invoice,
        on_behalf_of: Some(None),
        parent: Some(parent(i)),
        payment_settings: InvoicesPaymentSettings {
            default_mandate: Some(None),
            payment_method_options: Some(None),
            payment_method_types: Some(None),
        },
        payments: payments(view, i, expand),
        period_end: i.period_end.unix_seconds(),
        period_start: i.period_start.unix_seconds(),
        post_payment_credit_notes_amount: 0,
        pre_payment_credit_notes_amount: 0,
        receipt_number: Some(None),
        rendering: Some(None),
        shipping_cost: Some(None),
        shipping_details: Some(None),
        starting_balance: 0,
        statement_descriptor: Some(None),
        status: Some(Some(match i.status {
            InvStatus::Draft => Status::Draft,
            InvStatus::Open => Status::Open,
            InvStatus::Paid => Status::Paid,
            InvStatus::Void => Status::Void,
            InvStatus::Uncollectible => Status::Uncollectible,
        })),
        // Only for a status the mock does not model.
        status_details: None,
        status_transitions: status_transitions(i),
        subtotal: a.subtotal,
        subtotal_excluding_tax: Some(Some(a.subtotal)),
        test_clock: Some(None),
        threshold_reason: None,
        total: a.total,
        total_discount_amounts: Some(Some(Vec::new())),
        total_excluding_tax: Some(Some(a.total)),
        total_pretax_credit_amounts: Some(Some(Vec::new())),
        total_taxes: Some(Some(Vec::new())),
        webhooks_delivered_at: Some(secs(i.webhooks_delivered_at)),
    }
}

/// Shared by every version.
fn status_transitions(i: &Invoice) -> acacia::InvoicesResourceStatusTransitions {
    acacia::InvoicesResourceStatusTransitions {
        finalized_at: Some(secs(i.finalized_at)),
        marked_uncollectible_at: Some(secs(i.marked_uncollectible_at)),
        paid_at: Some(secs(i.paid_at)),
        voided_at: Some(secs(i.voided_at)),
    }
}

/// Shared by dahlia and endive: no automatic tax.
fn automatic_tax() -> dahlia::AutomaticTax {
    dahlia::AutomaticTax {
        disabled_reason: Some(None),
        enabled: false,
        liability: Some(None),
        provider: Some(None),
        status: Some(None),
    }
}

/// Shared by dahlia and endive: the subscription that generated the invoice, if one did.
/// Its `metadata` is empty, as v1 rendered it.
fn parent(i: &Invoice) -> Option<dahlia::BillingBillResourceInvoicingParentsInvoiceParent> {
    use dahlia::{
        BillingBillResourceInvoicingParentsInvoiceParent as Parent,
        BillingBillResourceInvoicingParentsInvoiceParentType as ParentType,
        BillingBillResourceInvoicingParentsInvoiceSubscriptionParent as SubscriptionParent,
    };
    let sub = i.subscription.as_ref()?;
    Some(Parent {
        quote_details: Some(None),
        subscription_details: Some(Some(SubscriptionParent {
            metadata: Some(Some(BTreeMap::new())),
            subscription: Expandable::Id(sub.clone()),
            subscription_proration_date: None,
        })),
        type_: ParentType::SubscriptionDetails,
    })
}
