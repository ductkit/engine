//! The subscription's renderers: one per distinct shape. Its items are embedded as their own
//! renderers draw them. Fields the model does not carry render as Stripe returns them for a
//! plain subscription that charges automatically (values carried from v1).

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::{Expandable, List};
use serde_json::Value;

use super::model::{SubStatus, Subscription};
use crate::registry::{Model, ObjectType};
use crate::render::{ExpandTree, embedded_list, link, link_opt, to_value};
use crate::types::subscription_item::{self, SubscriptionItem};
use crate::view::View;

pub(crate) fn render(view: &View, s: &Subscription, expand: &ExpandTree) -> Value {
    let links = Links::of(view, s, expand);
    match view.version {
        ApiVersion::Acacia => to_value(acacia(view, s, links)),
        ApiVersion::Dahlia => to_value(dahlia(view, s, links)),
        ApiVersion::Endive => to_value(endive(view, s, links)),
    }
}

/// The subscription's links, expanded as the request asks.
struct Links {
    customer: Expandable<Value>,
    latest_invoice: Option<Expandable<Value>>,
    default_payment_method: Option<Expandable<Value>>,
}

impl Links {
    fn of(view: &View, s: &Subscription, expand: &ExpandTree) -> Links {
        Links {
            customer: link(view, expand, "customer", ObjectType::Customer, &s.customer),
            latest_invoice: s
                .latest_invoice
                .as_deref()
                .map(|id| link(view, expand, "latest_invoice", ObjectType::Invoice, id)),
            default_payment_method: link_opt(
                view,
                expand,
                "default_payment_method",
                ObjectType::PaymentMethod,
                s.default_payment_method.as_deref(),
            ),
        }
    }
}

/// The embedded `items`, each rendered by the item's renderer of the shape `item`.
fn items<T>(
    view: &View,
    s: &Subscription,
    item: impl Fn(&View, &SubscriptionItem) -> T,
) -> List<T> {
    embedded_list(view, ObjectType::Subscription, &s.id, "items", |o| {
        item(view, SubscriptionItem::of(o).expect("an item"))
    })
}

/// Acacia's period (spec 7.3): the earliest start and the latest end of its live items. A
/// subscription without live items (in its creating step, before they are written) shows
/// its billing cycle anchor as both bounds.
fn acacia_period(view: &View, s: &Subscription) -> (i64, i64) {
    let items = view.children(
        ObjectType::Subscription,
        &s.id,
        ObjectType::SubscriptionItem,
    );
    let items: Vec<&SubscriptionItem> = items
        .iter()
        .filter_map(|o| SubscriptionItem::of(o.state()))
        .collect();
    let anchor = s.billing_cycle_anchor;
    let start = items.iter().map(|i| i.period_start).min().unwrap_or(anchor);
    let end = items.iter().map(|i| i.period_end).max().unwrap_or(anchor);
    (start.unix_seconds(), end.unix_seconds())
}

fn acacia(view: &View, s: &Subscription, l: Links) -> acacia::Subscription {
    use acacia::{
        CancellationDetails, CancellationDetailsReason, SubscriptionCollectionMethod,
        SubscriptionObject, SubscriptionStatus, SubscriptionsResourcePaymentSettings,
        SubscriptionsResourcePaymentSettingsSaveDefaultPaymentMethod,
        SubscriptionsResourceSubscriptionInvoiceSettings, SubscriptionsTrialsResourceEndBehavior,
        SubscriptionsTrialsResourceEndBehaviorMissingPaymentMethod,
        SubscriptionsTrialsResourceTrialSettings,
    };
    let (current_period_start, current_period_end) = acacia_period(view, s);
    acacia::Subscription {
        application: Some(None),
        application_fee_percent: Some(None),
        automatic_tax: automatic_tax(),
        billing_cycle_anchor: s.billing_cycle_anchor.unix_seconds(),
        billing_cycle_anchor_config: Some(None),
        billing_thresholds: Some(None),
        cancel_at: Some(s.cancel_at.map(|t| t.unix_seconds())),
        cancel_at_period_end: s.cancel_at_period_end,
        canceled_at: Some(s.canceled_at.map(|t| t.unix_seconds())),
        cancellation_details: Some(Some(CancellationDetails {
            comment: Some(None),
            feedback: Some(None),
            reason: Some(s.cancellation_reason.as_deref().map(|r| match reason(r) {
                Reason::CancellationRequested => CancellationDetailsReason::CancellationRequested,
                Reason::PaymentDisputed => CancellationDetailsReason::PaymentDisputed,
                Reason::PaymentFailed => CancellationDetailsReason::PaymentFailed,
            })),
        })),
        collection_method: SubscriptionCollectionMethod::ChargeAutomatically,
        created: s.created.unix_seconds(),
        currency: s.currency.clone(),
        current_period_end,
        current_period_start,
        customer: l.customer,
        days_until_due: Some(None),
        default_payment_method: Some(l.default_payment_method),
        default_source: Some(None),
        default_tax_rates: Some(Some(Vec::new())),
        description: Some(None),
        discount: Some(None),
        discounts: Vec::new(),
        ended_at: Some(s.ended_at.map(|t| t.unix_seconds())),
        id: s.id.clone(),
        invoice_settings: SubscriptionsResourceSubscriptionInvoiceSettings {
            account_tax_ids: Some(None),
            issuer: issuer(),
        },
        items: items(view, s, subscription_item::render::acacia),
        latest_invoice: Some(l.latest_invoice),
        livemode: false,
        metadata: s.metadata.clone(),
        next_pending_invoice_item_invoice: Some(None),
        object: SubscriptionObject::Subscription,
        on_behalf_of: Some(None),
        pause_collection: Some(None),
        payment_settings: Some(Some(SubscriptionsResourcePaymentSettings {
            payment_method_options: Some(None),
            payment_method_types: Some(None),
            save_default_payment_method: Some(Some(
                SubscriptionsResourcePaymentSettingsSaveDefaultPaymentMethod::Off,
            )),
        })),
        pending_invoice_item_interval: Some(None),
        pending_setup_intent: Some(None),
        pending_update: Some(None),
        schedule: Some(None),
        start_date: s.start_date.unix_seconds(),
        status: match s.status {
            SubStatus::Incomplete => SubscriptionStatus::Incomplete,
            SubStatus::IncompleteExpired => SubscriptionStatus::IncompleteExpired,
            SubStatus::Active => SubscriptionStatus::Active,
            SubStatus::PastDue => SubscriptionStatus::PastDue,
            SubStatus::Canceled => SubscriptionStatus::Canceled,
        },
        test_clock: Some(None),
        transfer_data: Some(None),
        trial_end: Some(None),
        trial_settings: Some(Some(SubscriptionsTrialsResourceTrialSettings {
            end_behavior: SubscriptionsTrialsResourceEndBehavior {
                missing_payment_method:
                    SubscriptionsTrialsResourceEndBehaviorMissingPaymentMethod::CreateInvoice,
            },
        })),
        trial_start: Some(None),
    }
}

fn dahlia(view: &View, s: &Subscription, l: Links) -> dahlia::Subscription {
    use dahlia::{
        SubscriptionCollectionMethod, SubscriptionObject, SubscriptionStatus,
        SubscriptionsResourcePaymentSettings,
        SubscriptionsResourcePaymentSettingsSaveDefaultPaymentMethod,
        SubscriptionsResourceTrialSettingsEndBehavior,
        SubscriptionsResourceTrialSettingsEndBehaviorMissingPaymentMethod,
        SubscriptionsResourceTrialSettingsTrialSettings,
    };
    dahlia::Subscription {
        application: Some(None),
        application_fee_percent: Some(None),
        automatic_tax: automatic_tax(),
        billing_cycle_anchor: s.billing_cycle_anchor.unix_seconds(),
        billing_cycle_anchor_config: Some(None),
        billing_mode: billing_mode(),
        billing_schedules: Vec::new(),
        billing_thresholds: Some(None),
        cancel_at: Some(s.cancel_at.map(|t| t.unix_seconds())),
        cancel_at_period_end: s.cancel_at_period_end,
        canceled_at: Some(s.canceled_at.map(|t| t.unix_seconds())),
        cancellation_details: Some(Some(cancellation_details(s))),
        collection_method: SubscriptionCollectionMethod::ChargeAutomatically,
        created: s.created.unix_seconds(),
        currency: s.currency.clone(),
        customer: l.customer,
        customer_account: Some(None),
        days_until_due: Some(None),
        default_payment_method: Some(l.default_payment_method),
        default_source: Some(None),
        default_tax_rates: Some(Some(Vec::new())),
        description: Some(None),
        discounts: Vec::new(),
        ended_at: Some(s.ended_at.map(|t| t.unix_seconds())),
        id: s.id.clone(),
        invoice_settings: invoice_settings(),
        items: items(view, s, subscription_item::render::dahlia),
        latest_invoice: Some(l.latest_invoice),
        livemode: false,
        managed_payments: Some(None),
        metadata: s.metadata.clone(),
        next_pending_invoice_item_invoice: Some(None),
        object: SubscriptionObject::Subscription,
        on_behalf_of: Some(None),
        pause_collection: Some(None),
        payment_settings: Some(Some(SubscriptionsResourcePaymentSettings {
            payment_method_options: Some(None),
            payment_method_types: Some(None),
            save_default_payment_method: Some(Some(
                SubscriptionsResourcePaymentSettingsSaveDefaultPaymentMethod::Off,
            )),
        })),
        pending_invoice_item_interval: Some(None),
        pending_setup_intent: Some(None),
        pending_update: Some(None),
        // Only for adaptive pricing.
        presentment_details: None,
        schedule: Some(None),
        start_date: s.start_date.unix_seconds(),
        status: match s.status {
            SubStatus::Incomplete => SubscriptionStatus::Incomplete,
            SubStatus::IncompleteExpired => SubscriptionStatus::IncompleteExpired,
            SubStatus::Active => SubscriptionStatus::Active,
            SubStatus::PastDue => SubscriptionStatus::PastDue,
            SubStatus::Canceled => SubscriptionStatus::Canceled,
        },
        test_clock: Some(None),
        transfer_data: Some(None),
        trial_end: Some(None),
        trial_settings: Some(Some(SubscriptionsResourceTrialSettingsTrialSettings {
            end_behavior: SubscriptionsResourceTrialSettingsEndBehavior {
                missing_payment_method:
                    SubscriptionsResourceTrialSettingsEndBehaviorMissingPaymentMethod::CreateInvoice,
            },
        })),
        trial_start: Some(None),
    }
}

fn endive(view: &View, s: &Subscription, l: Links) -> endive::Subscription {
    use endive::{
        SubscriptionCollectionMethod, SubscriptionObject, SubscriptionStatus,
        SubscriptionsResourcePaymentSettings,
        SubscriptionsResourcePaymentSettingsSaveDefaultPaymentMethod,
        SubscriptionsResourceTrialSettingsEndBehavior,
        SubscriptionsResourceTrialSettingsEndBehaviorMissingPaymentMethod,
        SubscriptionsResourceTrialSettingsTrialSettings,
    };
    endive::Subscription {
        application: Some(None),
        application_fee_percent: Some(None),
        automatic_tax: automatic_tax(),
        billing_cycle_anchor: s.billing_cycle_anchor.unix_seconds(),
        billing_cycle_anchor_config: Some(None),
        billing_mode: billing_mode(),
        billing_schedules: Vec::new(),
        billing_thresholds: Some(None),
        cancel_at: Some(s.cancel_at.map(|t| t.unix_seconds())),
        cancel_at_period_end: s.cancel_at_period_end,
        canceled_at: Some(s.canceled_at.map(|t| t.unix_seconds())),
        cancellation_details: Some(Some(cancellation_details(s))),
        collection_method: SubscriptionCollectionMethod::ChargeAutomatically,
        created: s.created.unix_seconds(),
        currency: s.currency.clone(),
        customer: l.customer,
        customer_account: Some(None),
        days_until_due: Some(None),
        default_payment_method: Some(l.default_payment_method),
        default_source: Some(None),
        default_tax_rates: Some(Some(Vec::new())),
        description: Some(None),
        discounts: Vec::new(),
        ended_at: Some(s.ended_at.map(|t| t.unix_seconds())),
        id: s.id.clone(),
        invoice_settings: invoice_settings(),
        items: items(view, s, subscription_item::render::endive),
        latest_invoice: Some(l.latest_invoice),
        livemode: false,
        managed_payments: Some(None),
        metadata: s.metadata.clone(),
        next_pending_invoice_item_invoice: Some(None),
        object: SubscriptionObject::Subscription,
        on_behalf_of: Some(None),
        pause_collection: Some(None),
        payment_settings: Some(Some(SubscriptionsResourcePaymentSettings {
            payment_method_options: Some(None),
            payment_method_types: Some(None),
            save_default_payment_method: Some(Some(
                SubscriptionsResourcePaymentSettingsSaveDefaultPaymentMethod::Off,
            )),
        })),
        pending_invoice_item_interval: Some(None),
        pending_setup_intent: Some(None),
        pending_update: Some(None),
        presentment_details: None,
        schedule: Some(None),
        start_date: s.start_date.unix_seconds(),
        status: match s.status {
            SubStatus::Incomplete => SubscriptionStatus::Incomplete,
            SubStatus::IncompleteExpired => SubscriptionStatus::IncompleteExpired,
            SubStatus::Active => SubscriptionStatus::Active,
            SubStatus::PastDue => SubscriptionStatus::PastDue,
            SubStatus::Canceled => SubscriptionStatus::Canceled,
        },
        // Only for a paused subscription, which the mock does not make.
        status_details: None,
        test_clock: Some(None),
        transfer_data: Some(None),
        trial_end: Some(None),
        trial_settings: Some(Some(SubscriptionsResourceTrialSettingsTrialSettings {
            end_behavior: SubscriptionsResourceTrialSettingsEndBehavior {
                billing_cycle_anchor: Some(None),
                missing_payment_method:
                    SubscriptionsResourceTrialSettingsEndBehaviorMissingPaymentMethod::CreateInvoice,
            },
        })),
        trial_start: Some(None),
    }
}

/// The cancellation reasons the model names.
enum Reason {
    CancellationRequested,
    PaymentDisputed,
    PaymentFailed,
}

fn reason(r: &str) -> Reason {
    match r {
        "cancellation_requested" => Reason::CancellationRequested,
        "payment_disputed" => Reason::PaymentDisputed,
        "payment_failed" => Reason::PaymentFailed,
        other => panic!("unknown cancellation reason {other:?}"),
    }
}

/// Shared by dahlia and endive.
fn cancellation_details(s: &Subscription) -> dahlia::CancellationDetails {
    use dahlia::CancellationDetailsReason;
    dahlia::CancellationDetails {
        comment: Some(None),
        feedback: Some(None),
        feedback_option: Some(None),
        reason: Some(s.cancellation_reason.as_deref().map(|r| match reason(r) {
            Reason::CancellationRequested => CancellationDetailsReason::CancellationRequested,
            Reason::PaymentDisputed => CancellationDetailsReason::PaymentDisputed,
            Reason::PaymentFailed => CancellationDetailsReason::PaymentFailed,
        })),
    }
}

/// Shared by every version: no automatic tax.
fn automatic_tax() -> acacia::SubscriptionAutomaticTax {
    acacia::SubscriptionAutomaticTax {
        disabled_reason: Some(None),
        enabled: false,
        liability: Some(None),
    }
}

/// Shared by dahlia and endive: flexible billing, the default for new subscriptions at
/// these versions (carried from v1).
fn billing_mode() -> dahlia::SubscriptionsResourceBillingMode {
    use dahlia::{
        SubscriptionsResourceBillingModeFlexible,
        SubscriptionsResourceBillingModeFlexibleProrationDiscounts,
        SubscriptionsResourceBillingModeType,
    };
    dahlia::SubscriptionsResourceBillingMode {
        flexible: Some(Some(SubscriptionsResourceBillingModeFlexible {
            proration_discounts: Some(
                SubscriptionsResourceBillingModeFlexibleProrationDiscounts::Included,
            ),
        })),
        type_: SubscriptionsResourceBillingModeType::Flexible,
        updated_at: None,
    }
}

/// Shared by dahlia and endive.
fn invoice_settings() -> dahlia::SubscriptionsResourceSubscriptionInvoiceSettings {
    dahlia::SubscriptionsResourceSubscriptionInvoiceSettings {
        account_tax_ids: Some(None),
        custom_fields: Some(None),
        description: Some(None),
        footer: Some(None),
        issuer: issuer(),
    }
}

/// Shared by every version: the account itself issues the invoices.
pub(crate) fn issuer() -> acacia::ConnectAccountReference {
    acacia::ConnectAccountReference {
        account: None,
        type_: acacia::ConnectAccountReferenceType::Self_,
    }
}
