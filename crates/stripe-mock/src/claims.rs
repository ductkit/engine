//! The behavioural claims of the HTTP layer, each with its tag (spec 13.4).

use ductkit_stripe_world::{Claim, Tag};

/// The snapshot event types with no thin twin (spec 5.4), each with its evidence. Must name
/// the same types as the world's `SNAPSHOT_ONLY`, which decides `EventRecord::thin`.
const SNAPSHOT_ONLY: &[(&str, &str, Tag)] = &[
    (
        "account.application.authorized",
        "account.application.authorized has no thin twin",
        Tag::Calibrated("D.7"),
    ),
    (
        "account.application.deauthorized",
        "account.application.deauthorized has no thin twin",
        Tag::Assumed("as its authorized pair (D.7); not observed"),
    ),
    (
        "invoice.upcoming",
        "invoice.upcoming has no thin twin",
        Tag::Assumed("it announces no object that exists; not observed"),
    ),
];

/// Every tagged claim the mock's REST layer makes.
pub fn claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
    let snapshot_only = SNAPSHOT_ONLY
        .iter()
        .map(|&(_, what, tag)| claim("events.thin", what, tag));
    vec![
        claim(
            "rest.request",
            "an unknown or missing bearer key is 401",
            Tag::Documented("https://docs.stripe.com/api/authentication"),
        ),
        claim(
            "rest.request",
            "a method other than GET is 400: the mock is read-only",
            Tag::Assumed("the mock's own rule; Stripe serves writes"),
        ),
        claim(
            "rest.request",
            "an unsupported Stripe-Version is 400 and lists the supported versions",
            Tag::Assumed("Stripe answers 400 for an unknown version; the message is ours"),
        ),
        claim(
            "rest.request",
            "every response carries Request-Id: req_ and 14 alphanumerics",
            Tag::Documented("https://docs.stripe.com/api/request_ids"),
        ),
        claim(
            "rest.request",
            "errors use the envelope {error: {type, code, message, param}}",
            Tag::Documented("https://docs.stripe.com/api/errors"),
        ),
        claim(
            "rest.request",
            "a /v1/ error carries no doc_url and no request_log_url",
            Tag::Assumed(
                "known deviation: G.5 and the T.2 fixture show Stripe's errors carry both; the mock has no error documentation or request log to point at",
            ),
        ),
        claim(
            "rest.request",
            "an unknown query parameter is 400 parameter_unknown",
            Tag::Assumed("seen on Stripe for POST bodies; not calibrated for list queries"),
        ),
        claim(
            "rest.expand",
            "expanding a field the mock never sets (one that always renders null, such as a charge's review or a customer's test_clock) is accepted as a no-op; nested paths under it are not checked",
            Tag::Assumed(
                "Stripe can expand the field; the mock never sets it, so it renders null either way",
            ),
        ),
        claim(
            "rest.expand",
            "expand[]=discounts and expand[]=account_tax_ids on an invoice are accepted, discounts [] and account_tax_ids null",
            Tag::Calibrated("T.12"),
        ),
        claim(
            "rest.expand",
            "expand[]=discounts on a subscription, a subscription item, an invoice line item and an invoice item is accepted as a no-op on the always-empty array",
            Tag::Assumed("as an invoice's (T.12); the mock models no discounts; not observed"),
        ),
        claim(
            "rest.expand",
            "expanding a charge's balance_transaction is 400 with the standard expand error, nested paths under it too, on retrieve and on lists, although the charge carries a txn_ ID once its fill-in has run",
            Tag::Assumed(
                "known deviation: Stripe expands it to a balance transaction object; balance transactions are not modelled in the core (spec 5.1)",
            ),
        ),
        claim(
            "rest.expand",
            "an expand path a type does not declare is 400, on a list too, before the list is read: an empty list does not excuse it",
            Tag::Assumed(
                "known deviation: T.8 saw Stripe answer 200 with an empty list for expand[]=data.nonsense; the mock judges expand[] before it lists",
            ),
        ),
        claim(
            "rest.expand",
            "expand paths are judged per type, not per version: a path of one version's shape (acacia's invoice.payment_intent, invoice.charge, invoice.subscription and charge.invoice) is accepted at every version and expands nothing where the field is absent",
            Tag::Assumed("not observed: whether Stripe refuses a path its version lacks"),
        ),
        claim(
            "rest.expand",
            "expand[]=tax_ids on a customer, on retrieve and on the list (data.tax_ids), renders tax_ids as an empty list: data [], has_more false, total_count 0, url /v1/customers/{id}/tax_ids; tax_ids is absent unless expand[] names it",
            Tag::Assumed(
                "the mock has no tax IDs; the shape is the spec's TaxIDsList plus total_count, as the mock's other embedded lists; not observed",
            ),
        ),
        claim(
            "rest.expand",
            "expand[]=amount_details.line_items on a payment intent, on retrieve and on the list (data.amount_details.line_items), renders amount_details.line_items at dahlia and endive as an empty list: data [], has_more false, total_count 0, url /v1/payment_intents/{id}/amount_details_line_items; the field is absent unless expand[] names it, and at acacia, where the field does not exist, the path is accepted and expands nothing",
            Tag::Assumed(
                "the mock has no line items; the shape is the spec's PaymentFlowsAmountDetailsResourceLineItemsList plus total_count, as the mock's other embedded lists; not observed",
            ),
        ),
        claim(
            "rest.expand",
            "expand[]=line_items on a Checkout session, on retrieve and on the list (data.line_items), embeds the items in the order of the lines, with has_more and url /v1/checkout/sessions/{id}/line_items and no total_count; line_items is absent unless expand[] names it or a path below it (line_items.data.price.product); T.28 saw 3 items, and the cut at 10 is the assumed claim below",
            Tag::Calibrated("T.28"),
        ),
        claim(
            "rest.expand",
            "the line_items that a Checkout session embeds are cut at nested_list_page_size (10), with has_more true",
            Tag::Assumed(
                "the cap of 10 is the page of invoice.lines (H.10); T.28 had 3 lines, so no cut was observed",
            ),
        ),
        claim(
            "rest.expand",
            "a Checkout line item is an item: amount_subtotal and amount_total the unit amount times the quantity; amount_discount and amount_tax 0; currency the session's; description the product's name; price the whole price, its product expandable; quantity; at dahlia and endive adjustable_quantity null and metadata {}; discounts and taxes absent unless expand[] names them, then empty arrays",
            Tag::Calibrated("T.28"),
        ),
        claim(
            "rest.expand",
            "the amounts and the description of a Checkout line item are fixed when the session opens, and its price is rendered as the read sees it; the item fields at acacia are those of the spec",
            Tag::Assumed(
                "T.28 changed nothing after the session opened, and read the items at dahlia and endive only",
            ),
        ),
        claim(
            "rest.expand",
            "a Checkout line item ID is li_ and 24 letters or digits, drawn when the session opens",
            Tag::Calibrated("T.28"),
        ),
        claim(
            "rest.list",
            "GET /v1/checkout/sessions/{id}/line_items lists every item of the session in the order of the lines, paged by limit, starting_after and ending_before, with no total_count; a session that does not exist is 404 resource_missing on session, No such checkout session; a starting_after or ending_before that names nothing is 400 resource_missing on the cursor, No such lineitem, and the cursor is judged first, also when the session does not exist; expand[] takes data.price, data.price.product, data.discounts and data.taxes, and refuses a path below data. that names no field of an item with 400, no code and no param, and the message This property cannot be expanded (<path>).",
            Tag::Calibrated("T.28"),
        ),
        claim(
            "rest.list",
            "on GET /v1/checkout/sessions/{id}/line_items, a session of another scope is 404 as one that does not exist; a cursor that is an item of another session is refused as one that names nothing; expand[] takes the paths below data.discounts and data.taxes",
            Tag::Assumed(
                "as the mock's other sub-lists; T.28 tried one scope, cursors that name an item of the session or nothing, and the paths named in the calibrated claim only",
            ),
        ),
        claim(
            "rest.expand",
            "on the line items sub-list, a path that does not start with data., a path below data.price that names no field, and a path deeper than 4 levels are 400 invalid_request_error with param expand and the message Invalid expand path: <path>. …",
            Tag::Assumed(
                "the mock's errors of the other routes; T.28 tried only a path below data. that names no field of an item",
            ),
        ),
        claim(
            "rest.expand",
            "on every route but the line items sub-list, an expand path that names no expandable field is 400 invalid_request_error with param expand and the message Invalid expand path: <path>. It is not an expandable field here.",
            Tag::Assumed(
                "known deviation: on the line items sub-list T.28 saw 400 with no code and no param, and the message This property cannot be expanded (<path>).; the other routes were not tried, and T.8 saw a list answer 200; a consumer keys on the status and the type",
            ),
        ),
        claim(
            "rest.expand",
            "expand[]=data.price on the line items sub-list is accepted and changes nothing, as the price of an item is always whole",
            Tag::Calibrated("T.28"),
        ),
        claim(
            "rest.expand",
            "expand[]=line_items.data.price on a Checkout session is accepted and changes nothing, as the price of an item is always whole",
            Tag::Assumed("as data.price on the sub-list (T.28); not tried on a session"),
        ),
        claim(
            "rest.expand",
            "the discounts and taxes of a Checkout line item are includable: absent by default, and an empty array when expand[] names line_items.data.discounts or line_items.data.taxes on a session, or data.discounts or data.taxes on the line items sub-list",
            Tag::Calibrated("T.28"),
        ),
        claim(
            "rest.expand",
            "both line item routes accept a path below discounts or taxes (discounts.discount, taxes.rate) and expand nothing, as the arrays are empty; both refuse any other path below line_items with 400",
            Tag::Assumed(
                "the spec's item lists discounts and taxes in x-expandableFields; the mock has no discounts and no tax; T.28 did not try these paths",
            ),
        ),
        claim(
            "rest.list",
            "newest first by creation",
            Tag::Calibrated("H.1"),
        ),
        claim(
            "rest.list",
            "objects created in the same second are ordered by creation, the newer first",
            Tag::Assumed("H.1 found the order stable across pages; it did not record which tie order Stripe uses"),
        ),
        claim(
            "rest.list",
            "a filter naming an object that does not exist is resource_missing, No such <object>, param the filter: 400 on subscriptions (customer, price), invoices (customer), invoiceitems (customer, invoice), charges, payment_intents, payment_methods and checkout/sessions (customer), prices (product), refunds (charge) and invoice_payments (invoice); 404 on invoices?subscription= (param id) and refunds?payment_intent=",
            Tag::Calibrated("T.21, T.25"),
        ),
        claim(
            "rest.list",
            "charges?payment_intent=, checkout/sessions?payment_intent= and ?subscription=, and invoice_payments?payment[payment_intent]= naming nothing list nothing, 200",
            Tag::Calibrated("T.21"),
        ),
        claim(
            "rest.list",
            "a filter by a value (email=) that matches nothing lists nothing, 200; a status value outside the type's statuses is 400",
            Tag::Assumed("not observed"),
        ),
        claim(
            "rest.list",
            "a deleted customer as a filter is 200 on invoices, charges, subscriptions, invoiceitems and payment_intents; payment_methods?customer= and checkout/sessions?customer= refuse it, 400 resource_missing",
            Tag::Calibrated("T.22, T.25"),
        ),
        claim(
            "rest.list",
            "charges and payment_intents filtered by a deleted customer list that customer's objects",
            Tag::Calibrated("T.26"),
        ),
        claim(
            "rest.list",
            "invoices, subscriptions and invoiceitems filtered by a deleted customer list that customer's objects",
            Tag::Assumed("T.22 saw 200 with an empty list only; T.26 tried charges and payment intents"),
        ),
        claim(
            "rest.list",
            "a deleted product as prices?product= is refused as an unknown one, 400 resource_missing, param product; only a product without prices can be deleted",
            Tag::Calibrated("T.27"),
        ),
        claim(
            "rest.list",
            "when a filter's or parent's object and the cursor both name nothing, the error names the parent on subscriptions, subscription_items, an invoice's lines and a charge's refunds sub-list, and the cursor on the other lists",
            Tag::Calibrated("T.23"),
        ),
        claim(
            "rest.list",
            "on /v1/ a repeated paging parameter (limit, starting_after, ending_before) takes its last value; a repeated filter applies every value, so two different values list nothing",
            Tag::Assumed("Stripe's answer to a repeated v1 query parameter is unchecked"),
        ),
        claim(
            "rest.list",
            "on /v1/ every created bound given is kept, in any order: repeated bounds and a bare created= mixed with created[gt|gte|lt|lte] intersect (the larger lower bound, the smaller upper bound)",
            Tag::Assumed(
                "T.13 read a bare created= alone; Stripe's answer to repeated bounds and to a bare value mixed with brackets was not observed",
            ),
        ),
        claim(
            "rest.list",
            "an empty filter value (email=, customer=) is 400 invalid_request_error naming the filter, with no code",
            Tag::Assumed("Stripe's answer to an empty filter value is unchecked"),
        ),
        claim(
            "rest.list",
            "limit defaults to 10 and ranges over 1 to 100",
            Tag::Calibrated("H.1"),
        ),
        claim(
            "rest.list",
            "a limit outside 1 to 100 is clamped into the range",
            Tag::Assumed("H.1 saw Stripe accept such limits but did not record the page size"),
        ),
        claim(
            "rest.list",
            "a cursor naming no object is 400 resource_missing (404 on invoice_payments, param invoice_payment)",
            Tag::Calibrated("E.3, T.24, T.25"),
        ),
        claim(
            "rest.list",
            "a cursor naming a deleted object still pages",
            Tag::Calibrated("H.4"),
        ),
        claim(
            "rest.list",
            "deleted objects leave lists; archived ones stay",
            Tag::Calibrated("H.2"),
        ),
        claim(
            "rest.list",
            "created[gt|gte|lt|lte] filters the customers list",
            Tag::Calibrated("H.7"),
        ),
        claim(
            "rest.list",
            "created[gt|gte|lt|lte] filters every list of a type with created",
            Tag::Assumed("H.7 tried customers and events only"),
        ),
        claim(
            "rest.list",
            "a bare integer created=<t> on the customers list means equality",
            Tag::Calibrated("T.13"),
        ),
        claim(
            "rest.list",
            "every list that takes created[...] (and /v1/events) takes a bare integer created=<t> as equality",
            Tag::Assumed(
                "T.13 tried the customers list only; the vendored specs type created as an integer or a range object",
            ),
        ),
        claim(
            "rest.list",
            "a list's url is its bare path",
            Tag::Calibrated("H.16"),
        ),
        claim(
            "rest.list",
            "subscriptions hide canceled ones unless status=all; invoices hide none",
            Tag::Calibrated("H.3"),
        ),
        claim(
            "rest.list",
            "status=canceled and status=ended on subscriptions show canceled ones",
            Tag::Assumed("H.3 recorded status=all only"),
        ),
        claim(
            "rest.list",
            "subscriptions show incomplete_expired ones by default",
            Tag::Assumed("H.3 saw canceled hidden; no incomplete_expired subscription was listed"),
        ),
        claim(
            "rest.list",
            "status=ended lists canceled and incomplete_expired subscriptions; status=all lists every one",
            Tag::Documented("https://docs.stripe.com/api/subscriptions/list"),
        ),
        claim(
            "rest.list",
            "invoice.lines holds the first 10 lines with has_more, the url of the sub-list and total_count",
            Tag::Calibrated("H.10"),
        ),
        claim(
            "rest.list",
            "invoice.lines is cut at the page in event payloads as in a retrieve: with 11 lines, invoice.created's lines hold 10, has_more true, total_count 11, so a line past the page is in no retrieve body and no event payload, only in the lines list",
            Tag::Calibrated("T.17"),
        ),
        claim(
            "rest.list",
            "the lines left out past the page are the oldest, as the lines list newest first",
            Tag::Assumed("T.17 did not read which line was left out"),
        ),
        claim(
            "rest.list",
            "charge.refunds and invoice.payments, when expanded, are cut at the page as invoice.lines, with has_more and total_count the full count",
            Tag::Assumed("not observed past a page; T.17 tried invoice.lines only"),
        ),
        claim(
            "rest.list",
            "subscription.items is not cut at the page: at 2026-11-18.endive a retrieve with 11 or 12 items and customer.subscription.created with 11 items embed every item with has_more false and total_count the number of items, and a customer.subscription.updated's items.data holds all 12 items",
            Tag::Calibrated("T.16"),
        ),
        claim(
            "rest.list",
            "subscription.items embeds every item at any count and at every version, in creation order, with the url of their list",
            Tag::Assumed(
                "T.16 tried 11 and 12 items at endive only; of the order it read only that an added item is last, in an event the mock never sends",
            ),
        ),
        claim(
            "events.snapshot",
            "no flow adds an item to a live subscription, so the mock never sends the customer.subscription.updated whose previous_attributes is the one key items",
            Tag::Assumed(
                "known deviation: T.16 saw Stripe send it when an item was added; the mock's flows set a subscription's items when it starts",
            ),
        ),
        claim(
            "events.snapshot",
            "a changed embedded list in previous_attributes holds only the list's keys that differ (data with the earlier items, and total_count when the count changed), as any object diffed one level deep",
            Tag::Assumed(
                "T.16 recorded that previous_attributes.items.data held the earlier items, not which other keys of items it held",
            ),
        ),
        claim(
            "rest.list",
            "invoice lines are newest first, embedded and in /v1/invoices/{id}/lines",
            Tag::Calibrated("H.11"),
        ),
        claim(
            "rest.list",
            "/v1/subscription_items requires subscription",
            Tag::Calibrated("H.9"),
        ),
        claim(
            "rest.list",
            "/v1/subscription_items takes no created",
            Tag::Assumed(
                "the vendored OpenAPI specs list no created parameter on GET /v1/subscription_items; not run",
            ),
        ),
        claim(
            "rest.list",
            "/v1/subscription_items lists in creation order, as the embedded items",
            Tag::Assumed("H.10 recorded the embedded order only"),
        ),
        claim(
            "rest.list",
            "the invoice items list's created filter reads date",
            Tag::Assumed("invoice items have no created; H.7 tried created on other lists"),
        ),
        claim(
            "rest.list",
            "a required parent parameter naming nothing is 400 resource_missing, No such <parent>, param the parameter",
            Tag::Calibrated("T.8, T.25"),
        ),
        claim(
            "rest.list",
            "a sub-list path naming no parent is 404 resource_missing, No such <parent>, param the parent's object (an invoice's lines, a charge's refunds), or id (a customer's payment methods)",
            Tag::Calibrated("T.8, T.20, T.25"),
        ),
        claim(
            "rest.list",
            "subscription_items and an invoice's lines refuse a cursor that is not one of their members, naming an object or not: 400 invalid_request_error with no code, param the cursor, Subscription <s> does not have a subscription item with ID <id> / Invoice <i> does not have a line item <id>",
            Tag::Calibrated("T.19, T.25"),
        ),
        claim(
            "rest.list",
            "/v1/charges/{id}/refunds refuses a refund of another charge as a cursor naming nothing, 400 resource_missing, No such refund; /v1/refunds?charge= takes it as a position",
            Tag::Calibrated("T.19"),
        ),
        claim(
            "rest.list",
            "a deleted customer's payment methods sub-list is 404 on id, like an unknown customer's",
            Tag::Calibrated("T.20"),
        ),
        claim(
            "rest.list",
            "a deleted invoice's lines and a deleted subscription's items are refused like a parent naming nothing",
            Tag::Assumed("T.8 and T.20 tried IDs that never existed for these parents"),
        ),
        claim(
            "rest.list",
            "/v1/invoice_payments: a payment[...] key without payment[type] is 400 parameter_missing, param payment[type]; a key payment does not have is parameter_unknown",
            Tag::Assumed(
                "the vendored OpenAPI specs mark type required inside the payment filter; not run",
            ),
        ),
        claim(
            "rest.list",
            "a sub-key on a filter that takes none (status[x]) is 400 parameter_unknown",
            Tag::Assumed("a parameter the spec does not have, as any unknown parameter"),
        ),
        claim(
            "rest.list",
            "/v1/invoice_payments needs no filter",
            Tag::Calibrated("H.8"),
        ),
        claim(
            "rest.list",
            "/v1/payment_methods does not require customer",
            Tag::Calibrated("H.9"),
        ),
        claim(
            "rest.list",
            "/v1/payment_methods and /v1/customers/{id}/payment_methods take no created",
            Tag::Assumed(
                "the vendored OpenAPI specs list no created parameter on either path; not run",
            ),
        ),
        claim(
            "rest.list",
            "a payment method type filter accepts the newest spec's types",
            Tag::Assumed("Stripe's check of type values was not calibrated"),
        ),
        claim(
            "rest.list",
            "/v1/customers/{id}/payment_methods lists the customer's attached cards newest first",
            Tag::Assumed("not run; the order of /v1/payment_methods"),
        ),
        claim(
            "rest.list",
            "charge.refunds and invoice.payments are absent unless expand[] names them",
            Tag::Calibrated("H.12"),
        ),
        claim(
            "rest.list",
            "charge.refunds has url /v1/charges/{id}/refunds, served as a sub-list taking paging only",
            Tag::Documented("the vendored OpenAPI specs' GET /v1/charges/{charge}/refunds"),
        ),
        claim(
            "rest.list",
            "charge.refunds and /v1/charges/{id}/refunds are newest first; invoice.payments oldest first with url /v1/invoice_payments?invoice=<id>, which lists oldest first too (unfiltered, /v1/invoice_payments is newest first)",
            Tag::Assumed("H.12 recorded presence only, not order or the payments url"),
        ),
        claim(
            "rest.list",
            "a cursor longer than 255 bytes is 400",
            Tag::Assumed("Stripe IDs are at most 255 characters"),
        ),
        claim(
            "rest.retrieve",
            "a deleted product is 404 resource_missing, not a stub",
            Tag::Calibrated("T.2"),
        ),
        claim(
            "render",
            "charge.receipt_url, invoice.hosted_invoice_url and invoice.invoice_pdf are always null",
            Tag::Assumed(
                "known deviation: S.h saw Stripe set them and change them on every read, receipt_url even in previous_attributes; a consumer comparing reads of Stripe must ignore them",
            ),
        ),
        claim(
            "render",
            "an object carries only the fields its version's vendored schema has: legacy keys Stripe returns outside the spec (a subscription's plan and quantity, a charge's source) are absent",
            Tag::Assumed(
                "known deviation: M.1 saw Stripe return them; the shapes come from the vendored specs",
            ),
        ),
        claim(
            "rest.retrieve",
            "a deleted customer retrieves as {id, object, deleted: true}",
            Tag::Calibrated("I.1"),
        ),
        claim(
            "events.snapshot",
            "data.object is the subject at the end of the emitting step, not at the event",
            Tag::Calibrated("D.2"),
        ),
        claim(
            "events.snapshot",
            "data.object of customer.deleted and invoiceitem.deleted is the last live object, with no deleted flag",
            Tag::Calibrated("D.1"),
        ),
        claim(
            "events.snapshot",
            "data.object of product.deleted is the last live product, with no deleted flag",
            Tag::Assumed("T.2 recorded that product.deleted is sent, not its payload; as D.1's"),
        ),
        claim(
            "events.snapshot",
            "data.object of invoice.deleted is the last live draft, status draft",
            Tag::Assumed(
                "known deviation: D.1 saw invoice.deleted show status deleted, which no vendored version's invoice status enum has",
            ),
        ),
        claim(
            "events.snapshot",
            "previous_attributes holds the changed fields, object fields diffed one level deep, \
             anything else given whole, a key the previous version lacked as null",
            Tag::Calibrated("D.3"),
        ),
        claim(
            "events.snapshot",
            "previous_attributes is on *.updated and charge.refunded only; named state events \
             carry none",
            Tag::Calibrated("D.4"),
        ),
        claim(
            "events.snapshot",
            "refund.created carries no previous_attributes",
            Tag::Assumed(
                "known deviation: A.14's log saw previous_attributes {} on refund.created; the mock gives a creating event none",
            ),
        ),
        claim(
            "events.snapshot",
            "request {id, idempotency_key} is filled for API-caused events and empty for \
             time-caused ones; livemode false",
            Tag::Calibrated("D.5"),
        ),
        claim(
            "events.snapshot",
            "a request-caused event's request.id is its step's request ID: one per request \
             step of a run, shared by a step that continues the previous step's request",
            Tag::Assumed(
                "the mock's model of which events one request causes; D.5 records only that \
                 the ID is filled",
            ),
        ),
        claim(
            "events.snapshot",
            "/v1/events renders at the account's default API version",
            Tag::Calibrated("D.5"),
        ),
        claim(
            "events.snapshot",
            "/v1/events renders at the account's default API version even when the request \
             names another Stripe-Version",
            Tag::Assumed("D.5 read /v1/events without naming a version"),
        ),
        claim(
            "events.snapshot",
            "request.idempotency_key is always null: the mock takes no idempotency keys",
            Tag::Assumed("the mock serves no writes, so no request carries a key"),
        ),
        claim(
            "events.snapshot",
            "the platform's own events carry context, its account ID, and no account, at the \
             versions whose event schema has context",
            Tag::Calibrated("T.4"),
        ),
        claim(
            "events.snapshot",
            "at 2025-02-24.acacia events carry no context: its event schema has no such field",
            Tag::Assumed("read from the acacia spec; not observed on Stripe"),
        ),
        claim(
            "events.list",
            "a cursor naming an unknown event ID is 400 resource_missing",
            Tag::Calibrated("E.3, T.25"),
        ),
        claim(
            "events.list",
            "a cursor naming an event that exists but is not listed (another scope's, or one \
             not visible yet) is 400 resource_missing, as an unknown one",
            Tag::Assumed("E.3 tried unknown IDs only"),
        ),
        claim(
            "events.list",
            "an unknown event cursor says No such notification, with the cursor's name as param",
            Tag::Calibrated("T.6"),
        ),
        claim(
            "events.list",
            "an empty type or types[] value, a * anywhere but the end of a pattern, and a \
             repeated type are each 400 with param type or types",
            Tag::Assumed("Stripe's answer to malformed type patterns is unchecked"),
        ),
        claim(
            "events.list",
            "filters type, types[] (wildcards allowed), created and delivery_success; type \
             with types is 400",
            Tag::Calibrated("E.4"),
        ),
        claim(
            "events.list",
            "at most 20 types[]",
            Tag::Documented("https://docs.stripe.com/api/events/list"),
        ),
        claim(
            "events.list",
            "delivery_success=true lists the events no snapshot destination still has to \
             deliver (pending_webhooks 0, so every event when there is no destination); false \
             lists the others, pending or given up",
            Tag::Assumed(
                "the spec's description of the parameter; the case of no destination is unchecked",
            ),
        ),
        claim(
            "events.snapshot",
            "pending_webhooks counts the snapshot destinations that take the event and have not \
             delivered it, given-up deliveries included, from the moment the event exists; a \
             removed destination no longer counts",
            Tag::Assumed(
                "known deviation: F.13 saw Stripe's count lag, 0 right after a refusal and 1 later; the mock counts exactly, and a consumer must not rely on the count either way",
            ),
        ),
        claim(
            "events.list",
            "events are scoped: a scope lists and retrieves only its own",
            Tag::Calibrated("E.5"),
        ),
        claim(
            "events.retrieve",
            "an unknown event ID is 404 resource_missing, No such notification, param id",
            Tag::Calibrated("T.6"),
        ),
        claim(
            "rest.retrieve",
            "an unknown ID is 404 resource_missing, No such <object>, param id",
            Tag::Calibrated("T.6"),
        ),
        claim(
            "rest.list",
            "an unknown cursor says No such <object>, with the cursor's name as param; invoice_payments name invoice_payment; the noun is Stripe's: PaymentMethod, paymentintent, invoice item, checkout session, webhook endpoint",
            Tag::Calibrated("T.6, T.24"),
        ),
        claim(
            "rest.request",
            "on /v2/ errors are {error: {code, message}} with no type",
            Tag::Calibrated("G.5"),
        ),
        claim(
            "rest.request",
            "/v2/ errors: an unknown ID is 404 not_found, No such event: '<id>'; limit=0 is 400 invalid_fields with message Some fields in the request were invalid: 'limit: Value must be greater than 0' and invalid_fields [{field: limit, message: Value must be greater than 0}]; a bad page token is the same shape with field page and message Invalid value for page token parameter.",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "rest.request",
            "/v2/ errors carry no request_log_url",
            Tag::Assumed("known deviation: Stripe's carry one (T.7); the mock has no request log"),
        ),
        claim(
            "rest.request",
            "on /v2/ a negative limit says Value must be greater than 0, as limit=0 does; a limit above 100, a non-integer limit, a bad created time, an empty types value and more than 20 types are each 400 invalid_fields naming the field, with messages of the mock's own",
            Tag::Assumed("T.7 read only limit=0 and a bad page token"),
        ),
        claim(
            "rest.request",
            "a /v2/ error without a code of its own takes one by status (bad_request, unauthorized, not_found); a v1 code (parameter_unknown, ...) is kept",
            Tag::Assumed("the v2.error schema requires a code; Stripe's v2 codes are unchecked"),
        ),
        claim(
            "events.thin",
            "GET /v2/core/events and GET /v2/core/events/{id} are served at every Stripe-Version, 2025-02-24.acacia included, though the acacia spec has no /v2/ paths",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "events.thin",
            "every snapshot event type has a thin twin v1.<type> with the same created, but the snapshot-only ones",
            Tag::Calibrated("D.7"),
        ),
        claim(
            "events.thin",
            "thin-only event types such as v1.product.deactivated are not modelled",
            Tag::Assumed(
                "known deviation: real Stripe sends them (T.7, C.12); the mock has no model of thin-only types",
            ),
        ),
        claim(
            "events.thin",
            "a delivered thin notification has id, object v2.core.event, type, created, livemode, related_object {id, type, url} with url the object's retrieve path, reason for a request-caused event, and no object data; a connected account's has context, a platform event's has none",
            Tag::Calibrated("D.8, F.2"),
        ),
        claim(
            "events.thin",
            "a delivered notification of a time-caused event has no reason",
            Tag::Assumed("D.8 read reason on request-caused events only"),
        ),
        claim(
            "events.thin",
            "as the API serves it, a thin event's shape follows the request's version, the same for list items and the retrieve: at every version id, object, context, created (RFC 3339 with milliseconds), data: null, reason, related_object, type, livemode; changes: null from dahlia; snapshot_event from endive; in that key order",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "events.thin",
            "at a version with snapshot_event, the key is left out when the account's default version (the one /v1/events serves) has no such snapshot event (its type or its object's type is newer), so it never names an event /v1/events/{id} answers 404 for",
            Tag::Assumed(
                "T.7 saw the key absent only at versions before endive, never for this case; the specs do not let it be null; not observed",
            ),
        ),
        claim(
            "events.thin",
            "reason is null for a time-caused event and {request: {id, idempotency_key}, type: request} for a request-caused one; idempotency_key is \"\" as the mock's requests send none",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "events.thin",
            "snapshot_event is the snapshot twin's ID; changes and data are null",
            Tag::Calibrated("D.9"),
        ),
        claim(
            "events.thin",
            "the platform's thin events, as the API lists and retrieves them, carry context, its account ID",
            Tag::Calibrated("D.9"),
        ),
        claim(
            "events.thin",
            "thin event IDs are evt_test_ and 55 characters, apart from the snapshot twin's evt_",
            Tag::Calibrated("E.8"),
        ),
        claim(
            "events.thin_list",
            "the same thin events are listed whatever Stripe-Version names",
            Tag::Assumed("T.7 read the shape per version, not which events are listed"),
        ),
        claim(
            "events.thin",
            "thin events are listed on /v2/core/events and delivered to thin destinations whatever the account's API version, including events about a type that version lacks (v1.invoice_payment.paid on an acacia account)",
            Tag::Assumed("not observed: T.7 records the per-version shapes only"),
        ),
        claim(
            "events.thin_list",
            "GET /v2/core/events lists every thin event with no filter needed; types and object_id filter; it pages by next_page_url",
            Tag::Calibrated("E.6"),
        ),
        claim(
            "events.thin_list",
            "GET /v2/core/events lists newest first",
            Tag::Calibrated("E.6"),
        ),
        claim(
            "events.thin_list",
            "the order is by created in milliseconds, ties in timeline order (with events.same_second_shuffle off)",
            Tag::Assumed("E.6's log records newest first, not the resolution or the ties"),
        ),
        claim(
            "rest.request",
            "on /v2/ a repeated parameter other than types (limit, page, object_id, a created bound) is 400 invalid_fields naming it, message Value must be given only once",
            Tag::Assumed("Stripe's answer to a repeated v2 parameter is unchecked"),
        ),
        claim(
            "events.thin_list",
            "a types value naming no thin event type, unknown or snapshot-only (v1.invoice.upcoming), matches nothing and is not refused",
            Tag::Assumed("Stripe's answer to an unknown types value is unchecked"),
        ),
        claim(
            "events.thin_list",
            "at most 20 types",
            Tag::Documented("https://docs.stripe.com/api/v2/core/events/list"),
        ),
        claim(
            "events.thin_list",
            "types takes exact names, created takes RFC 3339 times, limit defaults to 10",
            Tag::Assumed("F.3 shows exact names for destinations only; the rest is unchecked"),
        ),
        claim(
            "events.thin_list",
            "next_page_url is a path /v2/core/events?page=page_<token>&limit=<n>; previous_page_url is null on the first page",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "events.thin_list",
            "the page URLs carry the request's filters after the limit; the token names the cursor event and its position in the list's order, and one that does not decode, names no event listed now or names it at another position is 400",
            Tag::Assumed("T.7 read a page URL of an unfiltered list only"),
        ),
    ]
    .into_iter()
    .chain(webhook_claims())
    .chain(connect_claims())
    .chain(fault_claims())
    .chain(settle_claims())
    .chain(snapshot_only)
    .collect()
}

/// The claims of `settle` and `resume` (spec 11.2): the mock's own machinery, with no
/// Stripe counterpart.
fn settle_claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
    let own = Tag::Assumed("the mock's own control operation (spec 11.2), not a Stripe behaviour");
    vec![
        claim(
            "settle",
            "settle turns activity off, then moves simulated time to the next pending fill-in or \
             the quiet time, whichever is earlier, until no fill-in is pending and the quiet \
             time is reached: max(last truth change + stale_read.max_lag, the latest stored \
             visible_at, the latest due time of a queued first attempt) + 1 ms, read again \
             each turn; with none of these, the clock does not move",
            own,
        ),
        claim(
            "settle",
            "settle ends: fill-ins queue nothing and scheduled tasks and the generator are \
             frozen, so with n fill-ins pending it moves the clock at most 2n + 1 times: each \
             move runs a fill-in or reaches the quiet time, after which the next goes to a \
             fill-in or ends; the clock moves at most to the last fill-in's due time or the \
             quiet time, whose terms the fault caps bound; the 2n + 1 holds when nothing \
             changes during the settle: each concurrent update_faults widening the stale \
             window can add a move",
            own,
        ),
        claim(
            "settle",
            "settle's final pass sends every pending delivery's next attempt at once, in send \
             order; one that fails is given up as AbandonedAtSettle and counts toward no \
             disabling, one delivered ends the destination's run of failures; a destination \
             in an outage or disabled gets no request, its deliveries given up the same way",
            own,
        ),
        claim(
            "settle",
            "during a settle, the first attempt to a destination that gets no answer (a \
             connection failure or a timeout, not a status) marks it dead until the settle \
             ends: its later attempts are not sent and the final pass gives them up, so a \
             settle spends at most one slow failure per dead destination; a destination \
             removed during the settle takes its set-aside attempts and its mark with it",
            own,
        ),
        claim(
            "settle",
            "after settle no fill-in is pending, every event inside retention is listed on \
             both event APIs of its scope, every read equals the truth though a stale read \
             fires, no delivery is pending or held, and the fault and delivery logs are \
             complete",
            own,
        ),
        claim(
            "settle",
            "while settling or settled, run, connect_account and disconnect_account are \
             refused as Settled, and so is a fault update under which a stale read could reach \
             before the last change; reads, other fault updates, rate and destination changes \
             are allowed and change no truth",
            own,
        ),
        claim(
            "settle",
            "step and advance_to after settle end the settled state and leave activity off; \
             resume turns activity on whether settled or stepped since, running the scheduled \
             tasks that fell due; resume with activity on is NotSettled",
            own,
        ),
        claim(
            "settle",
            "settle waits for a running step, advance_to, settle or wall-clock delivery, and \
             a second settle while settled does nothing; in wall-clock mode settle jumps the \
             clock, which follows real time from there",
            own,
        ),
    ]
}

/// The claims of the fault framework and the transport faults (spec 10).
fn fault_claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
    vec![
        claim(
            "faults",
            "every fault is off by default: with the defaults nothing is drawn, nothing is \
             logged, and every response is the handler's",
            Tag::Assumed("the mock's own rule (spec 12.3)"),
        ),
        claim(
            "faults",
            "every firing is logged, in firing order, with the simulated time, the fault, the \
             request's Request-Id and what it did; the log is unbounded, as the truth log",
            Tag::Assumed("the mock's own record (spec 10)"),
        ),
        claim(
            "faults.transport",
            "a request's ordinal counts its scope's requests that passed the gate, from 0; which \
             request draws an error or a latency depends only on the seed, the scope, that \
             ordinal and the fault's name, never on time, the world or other scopes",
            Tag::Assumed("the mock's own determinism rule (spec 10)"),
        ),
        claim(
            "faults.transport",
            "faults are reproducible for requests sent one after another within each scope: \
             ordinals follow arrival order, so requests sent in parallel to one scope get \
             faults that depend on scheduling",
            Tag::Assumed("the mock's own determinism rule (spec 10, 12.2)"),
        ),
        claim(
            "faults.transport",
            "a request to a scope already disconnected is account_invalid and draws nothing; \
             in wall mode, a scope disconnected between the gate's check and the draw can \
             still draw a fault, which then answers instead of account_invalid",
            Tag::Assumed(
                "the mock's own rule; the window is the gate's check and the handler's lock",
            ),
        ),
        claim(
            "faults.transport",
            "faults apply only to a request that passed the gate's checks: a bad method, key, \
             version, scope or path is answered as without faults and takes no ordinal",
            Tag::Assumed("spec 10's order; the order Stripe checks in is not observed"),
        ),
        claim(
            "faults.transport",
            "order per request: forced storm, rate-limit bucket, drawn error, latency, handler; \
             a 429, 500 or 503 answers instead of the handler, after the latency; a dropped \
             connection ends the request with no latency",
            Tag::Assumed("the mock's own pipeline (spec 10)"),
        ),
        claim(
            "faults.transport",
            "the forced storm and the bucket run on real time and are not reproducible; a \
             request they refuse still takes its ordinal, so they never change which later \
             requests draw errors",
            Tag::Assumed("the mock's own rule (spec 10, 12.2)"),
        ),
        claim(
            "faults.transport",
            "the rate-limit bucket is per scope: a connected account's requests take no tokens \
             from the platform's; a forced storm refuses every scope",
            Tag::Assumed(
                "G.6 found no limit at about 30 requests a second; how Stripe counts Connect requests is not observed",
            ),
        ),
        claim(
            "faults.transport",
            "a 429 is invalid_request_error with code rate_limit and Stripe-Should-Retry: \
             true, with no Retry-After (Stripe documents none)",
            Tag::Assumed(
                "G.6 saw no 429 and G.5 did not read the headers; the spec's error type enum has no rate_limit_error",
            ),
        ),
        claim(
            "faults.transport",
            "a drawn 500 or 503 is api_error with no code and Stripe-Should-Retry: true",
            Tag::Assumed("no 500 or 503 was observed; G.5 did not read the headers"),
        ),
        claim(
            "faults.transport",
            "on /v2/ a fault's error has the v2 shape: code rate_limit for a 429, \
             internal_server_error for a 500, service_unavailable for a 503",
            Tag::Assumed(
                "G.5 and T.7 show the v2 shape for 400 and 404 only; these codes are not observed",
            ),
        ),
        claim(
            "faults.transport",
            "a timeout holds the connection timeout_hold of real time (2 s by default, at most \
             60 s), then closes it without a response; the client's other connections keep \
             working",
            Tag::Assumed("the mock's fault, not a Stripe observation"),
        ),
        claim(
            "faults.transport",
            "a reset closes the connection at once without a response: an ordinary close (a \
             FIN, the request having been read), not a TCP RST",
            Tag::Assumed("the mock's fault, not a Stripe observation; an RST is not sent"),
        ),
        claim(
            "faults.transport",
            "reset, timeout, 503 and 500 each have their own draw; when several fire for one \
             request, reset applies over timeout, timeout over 503, 503 over 500",
            Tag::Assumed("the mock's own rule"),
        ),
        claim(
            "faults.transport",
            "latency is a real-time sleep, drawn per request from its own stream, added to \
             every response sent after the gate's checks, a fault's 429, 500 or 503 included; \
             its cap is at most 60 s",
            Tag::Assumed("the mock's fault (spec 10); Stripe's latency is not calibrated"),
        ),
        claim(
            "faults.transport",
            "a fault's error response is not checked by payload validation, which checks 2xx \
             bodies only",
            Tag::Assumed("the mock's own rule (spec 13.1)"),
        ),
    ]
    .into_iter()
    .chain(consistency_claims())
    .chain(event_fault_claims())
    .chain(webhook_fault_claims())
    .collect()
}

/// The claims of the webhook faults (spec 10): duplicates, the reorder window, outages,
/// disabling, signature skew and invalid signatures.
fn webhook_fault_claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
    vec![
        claim(
            "faults.webhooks",
            "with webhooks.duplicate_probability, a delivery is followed by a second delivery of the same event to the same destination, its first attempt due delivery_delay (drawn on its own) after the first's, with its own retries; off by default",
            Tag::Assumed(
                "F.4 saw no duplicate in 72 deliveries, and one caused by a response slower than the timeout (F.6); the rate is configured, not measured",
            ),
        ),
        claim(
            "faults.webhooks",
            "a duplicate is the same request: the same event ID and body bytes, pending_webhooks included (the body is rendered once for both); only the delivery log flags it",
            Tag::Assumed(
                "F.8 saw a retry's pending_webhooks differ from the first attempt's; a duplicate's body was not observed",
            ),
        ),
        claim(
            "faults.webhooks",
            "a duplicate is not another destination: pending_webhooks does not count it",
            Tag::Assumed("not observed; F.13 shows the count lags anyway"),
        ),
        claim(
            "faults.webhooks",
            "deliveries can arrive in another order than their events' created, two updates of one object swapped",
            Tag::Calibrated("F.5"),
        ),
        claim(
            "faults.webhooks",
            "with webhooks.reorder_window, each delivery's first attempt is due a further jitter uniform in whole milliseconds from 0 to the window, never before its event's created; its duplicate's is due after it; off by default",
            Tag::Assumed(
                "F.5 saw inversions within about 1 s; the mechanism and the window are the mock's",
            ),
        ),
        claim(
            "faults.webhooks",
            "during an outage (start_outage to end_outage) every attempt to the destination fails at its due time without a request, logged Failed with reason outage, and its retry is scheduled as for any failure; after end_outage the retries keep their schedule, the backlog sent as it falls due, in due order",
            Tag::Assumed(
                "the mock's fault, a consumer's server down; F.6 did not test a connection failure",
            ),
        ),
        claim(
            "faults.webhooks",
            "with webhooks.disable_after, a destination whose last `failures` attempts all failed (a refusal, a timeout, a connection failure or an outage), the first sent at most `within` of simulated time before the last, is disabled; a delivered attempt ends the run; off by default, and a destination is then never disabled",
            Tag::Assumed(
                "F.9 not run (N.4): the endpoint stayed enabled after repeated failures within the hour; Stripe's rule is not recorded",
            ),
        ),
        claim(
            "faults.webhooks",
            "a disabled destination gets no attempt and is matched to no new event; enable_destination makes its held attempts due again (at once if their time has passed) and delivers events created from then on, never those created while it was disabled",
            Tag::Assumed("not observed (F.9, N.4); resuming the held retries is the mock's choice"),
        ),
        claim(
            "faults.webhooks",
            "a held attempt made due again by enable_destination is sent even when that falls later than max_retry_duration after its delivery's first attempt: max_retry_duration is applied only when a failed attempt schedules its retry",
            Tag::Assumed("not observed (F.9, N.4); the mock's choice"),
        ),
        claim(
            "webhooks.view",
            "a disabled destination shows status disabled in /v1/webhook_endpoints and /v2/core/event_destinations, with status_details null, until enable_destination; an outage shows nowhere",
            Tag::Assumed(
                "the spec's status enums; no disabled endpoint was observed (F.9), and the spec's disabled reasons have none for repeated failures",
            ),
        ),
        claim(
            "faults.webhooks",
            "webhooks.signature_tolerance, the consumer's, defaults to 5 minutes; the mock verifies nothing and uses it only to put a skew outside it",
            Tag::Assumed(
                "the default of Stripe's libraries as we know it; their source not re-read",
            ),
        ),
        claim(
            "faults.webhooks",
            "with webhooks.clock_skew, an attempt is signed, validly, for a t shifted into the past by a whole number of seconds from just past signature_tolerance to max, so a verifying consumer refuses it as too old; always into the past, as a future t passes the libraries' check; the body is unchanged; off by default",
            Tag::Assumed("the mock's fault; F.10 saw t is the delivery time"),
        ),
        claim(
            "faults.webhooks",
            "with webhooks.invalid_signature_probability, every v1 of an attempt's signature is wrong and t is the true time; the body is unchanged; off by default",
            Tag::Assumed("the mock's fault, not a Stripe observation"),
        ),
        claim(
            "faults.webhooks",
            "the signature faults are drawn per attempt, so a refused attempt can be followed by a clean retry",
            Tag::Assumed("the mock's own rule"),
        ),
        claim(
            "faults.webhooks",
            "the webhook faults draw from streams named by the fault, the event's scope, its place among that scope's events and the destination's name (and for a signature fault the copy and the attempt's number): one fault, destination or scope never changes another's draws, nor the request or event faults'; a delivery's duplicate, jitter and signature odds are decided when it is scheduled, under the settings then in force; disable_after applies as in force when each outcome is recorded",
            Tag::Assumed("the mock's own determinism rule (spec 10)"),
        ),
        claim(
            "faults.webhooks",
            "the fault log records a Duplicate and a Reorder (a non-zero jitter) once per delivery, stamped with the event's created, before the call that created the event returns; an Outage, a SignatureSkew and an InvalidSignature per attempt, stamped with its send time; a Disabled once when it happens; the subject is the event ID the delivery carries, the detail names the destination and the values drawn",
            Tag::Assumed("the mock's own record (spec 10)"),
        ),
        claim(
            "faults.webhooks",
            "a connected account's deliveries take the webhook faults as the platform's; after a disconnect its deliveries already scheduled, their duplicates and retries still go out",
            Tag::Assumed("F.12 not run"),
        ),
    ]
}

/// The claims of the event faults (spec 10): visibility lag, late tail, same-second shuffle
/// and retention.
fn event_fault_claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
    vec![
        claim(
            "faults.events",
            "with events.visibility_lag, an event is listed, usable as a cursor and retrievable on /v1/events and /v2/core/events from created plus a lag drawn per event; off by default, so every event is listed at its created",
            Tag::Assumed(
                "E.2 saw every event listed by the first poll, under 0.7 s; the lag is configured, not measured",
            ),
        ),
        claim(
            "faults.events",
            "with events.late_tail, a share of events is listed a further delay uniform in min to max after the lag, so an event can be listed after a newer one; off by default",
            Tag::Assumed("E.2 looked for late events and saw none in a small sample (N.2)"),
        ),
        claim(
            "faults.events",
            "an event listed late takes its place by created, behind events already listed: a consumer polling with ending_before from the newest event it has seen never lists it, while a created query does",
            Tag::Assumed("E.2's suspicion, not observed"),
        ),
        claim(
            "faults.events",
            "a snapshot event and its thin twin share their lag and late tail: they become listed at the same instant",
            Tag::Assumed("the mock's own rule; how Stripe lists the two is not observed"),
        ),
        claim(
            "faults.events",
            "with events.same_second_shuffle, events of one scope sharing a created second list on /v1/events in an order drawn per event rather than timeline order, and those sharing a created millisecond on /v2/core/events; the order is the same on every read, page size and cursor, so a snapshot event and its twin can order differently among their neighbours",
            Tag::Assumed(
                "E.1 saw no inversion in 12 same-second updates, and saw that event IDs are not monotonic",
            ),
        ),
        claim(
            "faults.events",
            "events older than 30 days leave /v1/events and /v2/core/events and are no longer retrievable; retention is always on and events.retention changes the period",
            Tag::Documented("https://docs.stripe.com/api/events"),
        ),
        claim(
            "faults.events",
            "an event older than retention is gone from the first request on, generated history included; a change of events.retention applies to every event at once",
            Tag::Assumed(
                "the mock's own rule; retention was not testable in a new sandbox (E.3, N.1)",
            ),
        ),
        claim(
            "faults.events",
            "a cursor naming an expired event is 400 resource_missing and its retrieve 404 on /v1/events, as an unknown one's; on /v2/core/events the retrieve is 404 not_found and a page token naming it is 400 invalid_fields on page",
            Tag::Assumed("E.3 checked unknown cursors only; retention was not testable"),
        ),
        claim(
            "faults.events",
            "an event not visible yet is not listed, not a cursor (400, as an unknown one) and not retrievable (404), on both APIs",
            Tag::Assumed("the mock's own rule: not observed, as no event was seen late (E.2)"),
        ),
        claim(
            "faults.events",
            "webhooks are delivered on their own schedule whatever the event's visibility, so a delivered event may not be listed yet",
            Tag::Assumed("spec 9.5 is silent; Stripe's lists and deliveries are separate systems"),
        ),
        claim(
            "faults.events",
            "the lag, the late tail and the tiebreak are drawn per event from streams named by the fault, the event's scope and its place among that scope's events, under the settings in force when the event was created, and kept: other scopes' activity never changes a scope's draws, and a settings change applies to later events only",
            Tag::Assumed("the mock's own determinism rule (spec 10)"),
        ),
        claim(
            "faults.events",
            "the fault log records a late tail, and a shuffle that lists an event below one of its scope created before it in its second (or millisecond on /v2/), once per event, subject its event ID, before the call that created the event returns; stamped with the event's created, raised to the last record's stamp when that is later (only in wall mode, after a request stamped a time the world had not caught up to); a plain lag is not logged",
            Tag::Assumed("the mock's own record (spec 10)"),
        ),
    ]
}

/// The claims of stale reads and pagination writes (spec 10).
fn consistency_claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
    vec![
        claim(
            "faults.stale_read",
            "a read can return an older state than one already written: with the configured \
             probability, drawn per request by its ordinal, the request reads the truth as of \
             the last seq at or before now minus a lag uniform in 1 ms to max_lag of \
             simulated time",
            Tag::Assumed(
                "H.6 saw no stale read in 25 write-then-read pairs; the mock's fault, off by default",
            ),
        ),
        claim(
            "faults.stale_read",
            "a stale response reads one seq throughout: the object, its embedded lists, \
             expansions of any type, list membership, has_more, sub-lists, filters and \
             total_count; rendering by version is unchanged",
            Tag::Assumed("spec 9.1's one view per response; Stripe's replicas are not observed"),
        ),
        claim(
            "faults.stale_read",
            "a stale view can hide an object created inside the lag (its retrieve is 404 \
             resource_missing) and show one deleted inside it as live; a cursor naming an \
             object the stale view does not have is 400 resource_missing, as an unknown one",
            Tag::Assumed(
                "a consequence of the mock's model (a stale read reads an older seq), not \
                 Stripe behaviour: Stripe's replicas were not observed (H.6)",
            ),
        ),
        claim(
            "faults.stale_read",
            "every object read can be stale, GET /v1/account and the accounts endpoints \
             included; the events APIs and the webhook destination views never are",
            Tag::Assumed("spec 10's rule; not observed (H.6)"),
        ),
        claim(
            "faults.stale_read",
            "the scope is judged on the current world, never a stale one: a disconnected \
             account is account_invalid whatever the lag, and a stale view never shows \
             another scope's objects",
            Tag::Assumed("the mock's own rule"),
        ),
        claim(
            "faults.stale_read",
            "in a connected account's scope a stale read never reaches before the account's \
             connection: its as_of is raised to the entry that created the account object, \
             so GET /v1/account answers with the account, never account_invalid, while the \
             scope's objects written since are absent; the fault log says when it was raised",
            Tag::Assumed(
                "the mock's own rule: the gate has just authorized the scope; Stripe's behaviour right after a connect is not observed",
            ),
        ),
        claim(
            "faults.stale_read",
            "the platform's stale view of an account connected inside the lag window has no \
             such account: GET /v1/accounts/{id} is 403 account_invalid, as for an unknown \
             account, and the list omits it; an account disconnected inside the window \
             still retrieves (200, the account as it was) and is still listed",
            Tag::Assumed("follows from reading an older seq; not observed"),
        ),
        claim(
            "faults.stale_read",
            "a lag reaching before the first truth entry reads the empty world of the start; \
             the platform's own account is fixed and the same stale or not",
            Tag::Assumed("the mock's own rule"),
        ),
        claim(
            "faults.stale_read",
            "each stale read is in the fault log with the request's Request-Id, the lag and \
             the seq it read as of",
            Tag::Assumed("the mock's own fault log (spec 10)"),
        ),
        claim(
            "faults.pagination_write",
            "with the configured probability, drawn per request by its ordinal, a list \
             request carrying starting_after or ending_before first runs one flow of the \
             listed type in its scope, which changes an object (customers, products, prices, \
             invoices, subscriptions), creates one (payments, refunds, invoice items, \
             Checkout sessions; a customer when none is live) or removes a card from its \
             customer's list (a detach); none deletes; a first page never runs one",
            Tag::Assumed(
                "H.5 saw no duplicate or missed customer in 10 passes during a burst; the mock's fault, off by default",
            ),
        ),
        claim(
            "rest.list",
            "on /v1/customers/{id}/payment_methods and /v1/refunds?charge= a cursor is a \
             position: one naming an object that left the list (a card detached between \
             pages), or that was never in it (another customer's card, a refund of another \
             charge), pages from where it sorts",
            Tag::Calibrated("T.19"),
        ),
        claim(
            "rest.list",
            "on the other lists that do not accept only their members, a cursor naming an \
             object of another parent (an invoice of another customer on invoices?customer=) \
             is a position too",
            Tag::Assumed("T.19 tried the two lists above only"),
        ),
        claim(
            "rest.list",
            "a cursor naming an object that no longer passes the list's filters or default view \
             (a subscription canceled while it is the cursor) pages from where it sorts",
            Tag::Assumed(
                "by analogy with H.4, where a cursor naming a deleted customer still pages; not observed",
            ),
        ),
        claim(
            "faults.pagination_write",
            "the listed type of a sub-list of children is the parent (an invoice's lines: \
             invoice), of a sub-list selected by a filter the type itself (a customer's \
             payment methods, a charge's refunds); a type with no flow (accounts, invoice \
             payments) writes and records nothing",
            Tag::Assumed("the mock's own rule"),
        ),
        claim(
            "faults.pagination_write",
            "the write runs before the page and before any stale view of the same request, \
             under the same world lock; a stale view (lag at least 1 ms) then predates it",
            Tag::Assumed("the mock's own rule"),
        ),
        claim(
            "faults.pagination_write",
            "the events APIs and the webhook destination views never run a pagination write, \
             cursors included",
            Tag::Assumed("spec 10 names lists of a listed type; the mock's own rule for the rest"),
        ),
        claim(
            "faults.pagination_write",
            "a pagination write is an ordinary flow: it emits its events, queues its tasks \
             and is delivered to webhook destinations; the same seed and request sequence \
             make the same writes",
            Tag::Assumed("the mock's own rule (spec 10, 12.2)"),
        ),
        claim(
            "faults.pagination_write",
            "each pagination write is in the fault log with the request's Request-Id and the \
             flow and run it ran",
            Tag::Assumed("the mock's own fault log (spec 10)"),
        ),
    ]
}

/// The claims of Connect scopes (spec 5.2, 9.2).
fn connect_claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
    vec![
        claim(
            "rest.scope",
            "on /v1/, Stripe-Account or Stripe-Context alone selects a connected account's scope",
            Tag::Calibrated("G.1"),
        ),
        claim(
            "rest.scope",
            "on /v1/, Stripe-Account and Stripe-Context naming different accounts are not refused; Stripe-Account wins",
            Tag::Assumed("G.1 saw no error, and did not read which account was served"),
        ),
        claim(
            "rest.scope",
            "on /v2/, only Stripe-Context selects the scope; Stripe-Account is ignored, not a 400",
            Tag::Calibrated("G.1"),
        ),
        claim(
            "rest.scope",
            "an empty Stripe-Account or Stripe-Context value is no header",
            Tag::Assumed("not observed"),
        ),
        claim(
            "rest.scope",
            "Stripe-Context takes an account ID or the path form <platform>/<account> its events' context shows",
            Tag::Assumed("the path form is D.6's context; sending it was not observed"),
        ),
        claim(
            "rest.scope",
            "Stripe-Account takes an account ID only: the path form in it is account_invalid",
            Tag::Assumed("Stripe defines the path form for Stripe-Context; not observed"),
        ),
        claim(
            "rest.scope",
            "a path form whose platform part is not this platform is account_invalid",
            Tag::Assumed("not observed"),
        ),
        claim(
            "rest.scope",
            "the platform's own ID in either header (or as the path form's account) selects the platform's scope",
            Tag::Assumed("not observed"),
        ),
        claim(
            "rest.scope",
            "the header names are case-insensitive",
            Tag::Assumed("HTTP header names are; not observed"),
        ),
        claim(
            "rest.scope",
            "a scope header given twice is read as its values joined by \", \" (RFC 9110's combined value), which names no account: account_invalid",
            Tag::Assumed("not observed"),
        ),
        claim(
            "rest.scope",
            "an unknown or disconnected account in the header is an error of type api_error, code account_invalid, on every path, events included",
            Tag::Calibrated("G.2"),
        ),
        claim(
            "rest.scope",
            "the account_invalid error is a 403",
            Tag::Assumed("G.2 did not read the status"),
        ),
        claim(
            "rest.scope",
            "the scope is judged after the method, the key and Stripe-Version, and before the path: a bad version wins over a bad scope, a bad scope over an unknown path",
            Tag::Assumed("not observed"),
        ),
        claim(
            "rest.scope",
            "an account disconnected after the scope was judged and before the request read the world (a wall clock's catch-up) is account_invalid, never its data",
            Tag::Assumed("the mock's own consistency; not a Stripe observation"),
        ),
        claim(
            "rest.scope",
            "GET /v1/accounts under a scope header is refused with \"You cannot access the connected accounts of your platform's connected accounts\"",
            Tag::Calibrated("G.3"),
        ),
        claim(
            "rest.scope",
            "that refusal is a 400",
            Tag::Assumed("G.3 did not read the status"),
        ),
        claim(
            "rest.scope",
            "GET /v1/accounts/{id} under a scope header is the same 400 and message",
            Tag::Assumed("G.3 read the list only"),
        ),
        claim(
            "rest.scope",
            "every path under /v1/accounts/ is that 400 under a scope header, before the path is judged: /v1/accounts/x/anything is a 400, not a 404",
            Tag::Assumed("not observed"),
        ),
        claim(
            "rest.scope",
            "GET /v1/webhook_endpoints in a connected scope is refused as not permitted",
            Tag::Calibrated("G.3"),
        ),
        claim(
            "rest.scope",
            "that refusal is a 400 whose message (beyond \"not permitted\") is the mock's, and GET /v2/core/event_destinations in a connected scope is one too",
            Tag::Assumed(
                "G.3 recorded \"not permitted\" only, not the status nor the whole message, and did not try the v2 destinations",
            ),
        ),
        claim(
            "rest.accounts",
            "GET /v1/account returns the calling scope's account",
            Tag::Calibrated("G.4"),
        ),
        claim(
            "rest.accounts",
            "the platform's own account is a Standard account with the platform's ID, created at the world's beginning (the clock's start minus history.duration)",
            Tag::Assumed("the platform's account fields were not compared"),
        ),
        claim(
            "rest.accounts",
            "GET /v1/accounts/{id} of an unknown account is account_invalid, not resource_missing",
            Tag::Calibrated("G.7"),
        ),
        claim(
            "rest.accounts",
            "a disconnected account's retrieve is account_invalid",
            Tag::Calibrated("I.5"),
        ),
        claim(
            "rest.accounts",
            "a disconnected account is gone from /v1/accounts",
            Tag::Assumed(
                "I.5 saw a closed v2 account absent from /v1/accounts; for a removed v1 account it read only the retrieve and the events",
            ),
        ),
        claim(
            "rest.accounts",
            "GET /v1/accounts/{id} of the platform's own ID is the platform's account",
            Tag::Assumed("not observed"),
        ),
        claim(
            "rest.accounts",
            "an account renders with a Standard controller (type application, is_controller, fees.payer account, losses.payments stripe, requirement_collection stripe, full dashboard) and an external_accounts list",
            Tag::Calibrated("J.4"),
        ),
        claim(
            "rest.accounts",
            "an account has no company, individual or groups",
            Tag::Assumed(
                "known deviation: M.1 saw Stripe return company and individual for an account; the mock has no business_type to fill them from",
            ),
        ),
        claim(
            "events.scope",
            "a connected account's snapshot event carries account (its ID) and context <platform>/<account>",
            Tag::Calibrated("D.6"),
        ),
        claim(
            "events.scope",
            "a connected account's thin event lists context <platform>/<account>",
            Tag::Calibrated("E.6"),
        ),
        claim(
            "events.scope",
            "a delivered thin notification of a connected account's event has context, the bare account ID",
            Tag::Calibrated("F.1"),
        ),
        claim(
            "events.scope",
            "events are listed and retrieved only in their own scope; another scope's is 404",
            Tag::Calibrated("E.5"),
        ),
        claim(
            "events.scope",
            "a disconnected account's events can no longer be read (account_invalid), and none is created in its scope after the disconnect",
            Tag::Calibrated("E.7"),
        ),
        claim(
            "events.scope",
            "an account's events from before its disconnect, account.application.deauthorized included, are still delivered after it",
            Tag::Assumed("J.2 saw deauthorized delivered; later retries were not observed"),
        ),
        claim(
            "events.scope",
            "account.application.* data.object is the platform's application ca_…",
            Tag::Calibrated("A.35"),
        ),
    ]
}

/// The claims of webhook delivery and the destination views (spec 9.5).
fn webhook_claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
    vec![
        claim(
            "webhooks",
            "a snapshot destination with connect = false receives the platform's events and \
             no connected account's; one with connect = true receives connected accounts' \
             events",
            Tag::Calibrated("F.1"),
        ),
        claim(
            "webhooks",
            "a snapshot destination with connect = true receives the platform's own events too",
            Tag::Assumed("F.1 recorded the connected account's event at that endpoint only"),
        ),
        claim(
            "webhooks",
            "a thin destination takes events_from @self and @accounts, @self by default",
            Tag::Calibrated("F.2"),
        ),
        claim(
            "webhooks",
            "a thin destination's enabled_events takes exact thin types only: * and patterns \
             such as v1.customer.* are refused",
            Tag::Calibrated("F.3"),
        ),
        claim(
            "webhooks",
            "a thin destination's enabled_events naming no thin type the mock has is refused",
            Tag::Assumed("F.3 tried patterns, not unknown names"),
        ),
        claim(
            "webhooks",
            "a snapshot destination's enabled_events takes *",
            Tag::Calibrated("F.3"),
        ),
        claim(
            "webhooks",
            "a snapshot destination's enabled_events otherwise takes exact types of its \
             version's enabled_events enum, including types the mock never sends; a pattern \
             such as customer.* or an unknown name is refused",
            Tag::Assumed(
                "the spec's enum for POST /v1/webhook_endpoints; F did not try a pattern or an unknown name",
            ),
        ),
        claim(
            "webhooks",
            "a destination never receives events created before it was added, history included",
            Tag::Calibrated("F.11"),
        ),
        claim(
            "webhooks",
            "a non-2xx answer, or no answer within response_timeout, fails the attempt and it \
             is retried",
            Tag::Calibrated("F.6"),
        ),
        claim(
            "webhooks",
            "a connection failure fails the attempt and it is retried",
            Tag::Assumed("F.6 did not test a connection failure"),
        ),
        claim(
            "webhooks",
            "a redirect is a non-2xx answer: the attempt fails, and the redirect is not followed",
            Tag::Assumed("F.6 tried a 500 and a slow 200, not a redirect"),
        ),
        claim(
            "webhooks",
            "connect_timeout defaults to 10 s of real time; a connection not made by then is a \
             connection failure",
            Tag::Assumed("the mock's setting; Stripe's connect timeout is not recorded"),
        ),
        claim(
            "webhooks",
            "in wall clock mode a background task sends each attempt once real time has brought \
             the simulated clock to it, with no step needed",
            Tag::Assumed("the mock's own timing model (spec 11.1), not a Stripe behaviour"),
        ),
        claim(
            "webhooks",
            "verify_signature refuses only a t older than the tolerance (a future t passes, a \
             zero tolerance checks no age) and needs one matching v1",
            Tag::Assumed("the rule of Stripe's libraries as we know it; their source not re-read"),
        ),
        claim(
            "webhooks",
            "response_timeout defaults to 30 s of real time",
            Tag::Assumed("F.6 puts Stripe's timeout between 15 s and 36 s"),
        ),
        claim(
            "webhooks",
            "the first attempt is due delivery_delay after the event, 0 by default",
            Tag::Assumed(
                "known deviation: F.5 recorded arrival minus the event's created at a median of 0.2 to 0.3 s, at most 1.0 s (F.7's +1 s is a retry time, not the first attempt's); the mock's default is 0, and delivery_delay sets another",
            ),
        ),
        claim(
            "webhooks",
            "a retry is due 1 min, 5 min, 30 min, 2 h, 5 h, then every 10 h after the failed \
             attempt, while it falls within 3 days of the first; then the delivery is given up",
            Tag::Assumed(
                "known deviation: F.7 saw other retry times in a sandbox's first 50 minutes: +1 s and about +30 min for snapshot, +1 s, +16 s and +15 min for thin; the mock's schedule, configurable as retry_schedule, is its own",
            ),
        ),
        claim(
            "webhooks",
            "a retry sends the first attempt's body: the event as it was, though a newer event \
             was delivered since",
            Tag::Calibrated("F.8"),
        ),
        claim(
            "webhooks",
            "a retry repeats the first attempt's bytes, pending_webhooks included",
            Tag::Assumed(
                "known deviation: F.8 saw a snapshot retry's pending_webhooks differ from the first attempt's (a thin retry was byte-identical); kept so a retry equals the first attempt",
            ),
        ),
        claim(
            "webhooks",
            "Stripe-Signature is t=<real unix seconds at the attempt>,v1=<hex HMAC-SHA256 of \
             \"{t}.{body}\">, snapshot and thin alike",
            Tag::Calibrated("F.10"),
        ),
        claim(
            "webhooks",
            "no v0 value is sent in Stripe-Signature",
            Tag::Assumed(
                "known deviation: F.10 saw a v0 on sandbox snapshot signatures; consumers verify v1 and no library checks v0",
            ),
        ),
        claim(
            "webhooks",
            "after a secret rotation each signing secret adds a v1, the new one first; the old \
             one signs for 24 simulated hours",
            Tag::Assumed("F.10 did not run a rotation; 24 h is our choice"),
        ),
        claim(
            "webhooks",
            "User-Agent is Stripe/1.0 (+https://stripe.com/docs/webhooks) for snapshot \
             deliveries and Stripe/2.0 (+https://stripe.com/docs/webhooks) for thin ones",
            Tag::Calibrated("F.10"),
        ),
        claim(
            "webhooks",
            "Content-Type is application/json",
            Tag::Assumed("not recorded by the calibration"),
        ),
        claim(
            "webhooks",
            "a removed destination's pending attempts are dropped; an updated one keeps them, \
             and its new enabled_events apply to events created after the update",
            Tag::Assumed("not checked on Stripe"),
        ),
        claim(
            "webhooks",
            "attempts are sent one at a time in due order, ties by destination, then event, then \
             the delivery before its duplicate: deliveries arrive in created order unless delays \
             differ",
            Tag::Assumed("F.5 saw occasional reordering, which webhooks.reorder_window adds"),
        ),
        claim(
            "webhooks",
            "destination URLs are plain http: the mock does not speak TLS",
            Tag::Assumed("the mock's own rule; Stripe's sandbox takes http and https"),
        ),
        claim(
            "webhooks.view",
            "GET /v1/webhook_endpoints lists snapshot destinations as webhook_endpoint objects, \
             newest first: status enabled, api_version null when unset, description and \
             application null, metadata empty",
            Tag::Assumed("the spec's shape; the values and the order are not calibrated"),
        ),
        claim(
            "webhooks.view",
            "a webhook endpoint's or an event destination's secret is never shown",
            Tag::Assumed(
                "the spec's descriptions: the secret is returned only at creation, and the mock creates nothing over HTTP",
            ),
        ),
        claim(
            "webhooks.view",
            "an unknown webhook endpoint ID is 404 resource_missing, param webhook_endpoint, and \
             an unknown cursor 400 resource_missing, param the cursor; both say No such webhook \
             endpoint",
            Tag::Calibrated("T.25"),
        ),
        claim(
            "webhooks.view",
            "webhook endpoint IDs are we_ and 24 alphanumerics; event destination IDs are \
             ed_test_ and 44",
            Tag::Assumed("F created destinations but did not record their IDs"),
        ),
        claim(
            "webhooks.view",
            "GET /v2/core/event_destinations lists thin destinations, newest first, paged by \
             page URL as the thin events list; webhook_endpoint is {} and holds the url only \
             with include=webhook_endpoint.url",
            Tag::Assumed("the spec's descriptions of include and webhook_endpoint; not calibrated"),
        ),
        claim(
            "webhooks.view",
            "an event destination's events_from says self and other_accounts",
            Tag::Calibrated("F.2"),
        ),
        claim(
            "webhooks.view",
            "the v1 webhook_endpoint shape has no field for connect: a snapshot destination's connect = true shows nowhere in /v1/webhook_endpoints",
            Tag::Assumed(
                "the spec's webhook_endpoint has no such field; Stripe's view of a Connect endpoint was not read",
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    #[test]
    fn snapshot_only_names_the_worlds_list() {
        let mut ours: Vec<&str> = SNAPSHOT_ONLY.iter().map(|(t, _, _)| *t).collect();
        let mut world = ductkit_stripe_world::SNAPSHOT_ONLY.to_vec();
        ours.sort();
        world.sort();
        assert_eq!(ours, world);
    }

    #[test]
    fn calibrated_claims_cite_rows_of_the_record() {
        let record = include_str!("../../../docs/stripe-mock-calibration.md");
        for c in claims() {
            if let Tag::Calibrated(rows) = c.tag {
                for row in rows.split(", ") {
                    assert!(
                        record.contains(&format!("| {row} |")),
                        "{} / {}: no calibration row {row}",
                        c.area,
                        c.what
                    );
                }
            }
        }
    }

    /// A lost `\` line continuation leaves a run of spaces in a claim: none in either
    /// crate's list.
    #[test]
    fn no_claim_text_has_two_spaces_in_a_row() {
        for c in claims().into_iter().chain(ductkit_stripe_world::claims()) {
            let (Tag::Calibrated(note) | Tag::Documented(note) | Tag::Assumed(note)) = c.tag;
            for text in [c.area, c.what, note] {
                assert!(
                    !text.contains("  "),
                    "{} / {}: two spaces in a row in {text:?}",
                    c.area,
                    c.what
                );
            }
        }
    }
}
