# Stripe mock calibration: working log of the first run

Raw notes from the sandbox run of 2026-12-05, in the order the checks were made. Row IDs refer to `docs/stripe-mock-calibration.md`, whose Result columns hold the summary. MATCH and DIFFERS compare Stripe with the mock.

# raw findings (working notes)
- D.1 customer.deleted data.object has no `deleted` flag: MATCH. Retrieve after delete: 200 {id,object,deleted:true}: MATCH (I.1). Deleted customer leaves list: MATCH.
- D.3 previous_attributes metadata: only changed keys, null for a key that was absent: MATCH.
- A.3 DIFFERS: deleting a customer does NOT detach its payment methods; pm.customer still names the deleted customer; only customer.deleted is sent (no payment_method.detached).
- D.8 thin notification: has `reason {type: request, request {id, idempotency_key}}`; `created` is an ISO-8601 string with ms, not unix seconds; no context for platform. Thin id format evt_test_...
- D.9 GET /v2/core/events/{id}: `changes: null`, `data: null` present as null (mock leaves them out); `context` = platform's own acct id even for platform events; snapshot_event present.
- D.5 snapshot event.request = {id: req_..., idempotency_key}; /v1/events renders at account default api version (2026-09-30), deliveries via listen -l at 2026-11-18.
- deliveries arrive within ~0.5 s; thin twin for every customer/payment_method event.
- D.3 nested: updating address[city] REPLACES the whole address (other keys become null); previous_attributes.address lists the keys that changed, one level deep: MATCH with mock's diff rule.
- L.1 DIFFERS: payment_intent.created shows status requires_payment_method, payment_method null (create+confirm in one call). Mock: requires_confirmation.
- B.6/C.1 DIFFERS (confirmed suspect): charge.succeeded has balance_transaction: null; ~3 s later charge.updated with previous_attributes {balance_transaction: null, receipt_url}. Every successful charge gets this.
- charge.receipt_url changes on every read and appears in previous_attributes of charge.updated / charge.refunded: a volatile field (new finding).
- A.13: paying with a customer and an unattached card does NOT attach it (no payment_method.attached; customer has no PMs). Mock attaches the customer's first card at payment.
- A.6 MATCH: decline -> charge.failed, payment_intent.payment_failed; intent requires_payment_method, payment_method null, last_payment_error.payment_method names the card. A.7 MATCH: confirming again makes a NEW charge on the same intent.
- K.1 country: fee 183 on 5000 EUR; available_on 6.3 days after; status pending. (mock 2.9%+30, 2 days)
- thin-only event seen: v2.signals.account_signal.customer_risk_ready (no snapshot twin) after a decline.
- A.14/C.2 DIFFERS: refund -> refund.created (previous_attributes {} not null), charge.refunded, then ~1 s later refund.updated AND charge.refund.updated (destination_details.card.reference_status pending -> ...). Refund's balance transaction is `pending`, not available at once. payment_intent gets no event on refund.
- H.12 MATCH: charge.refunds absent without expand, present with.
- S.c: delivery order can invert vs created (1 in 5 here); deliveries <1.2 s.
- A.18: dispute test card: charge.dispute.created + funds_withdrawn arrive BEFORE payment_intent.succeeded (test-card artifact). Withdrawal bt: adjustment/dispute, -amount, fee 2000 (EUR), available at once: MATCH in shape (fee is country-specific). Evidence -> charge.dispute.updated (prev evidence, evidence_details, status) MATCH. Close: lost -> closed; won -> funds_reinstated THEN closed (mock: closed, funds_reinstated order - check); inquiry -> closed only. MATCH mostly.
- K.2 DIFFERS: won dispute reinstatement bt: dispute_reversal +amount, fee 0 (dispute fee NOT returned). Mock: fee -1500.
- L.4 MATCH: lost -> is_charge_refundable false, refund refused (charge_disputed); won/inquiry -> true.
- B.4: charge.disputed never appears in a previous_attributes; no charge.updated for it. The later charge.updated (balance_transaction) snapshot already shows it. MATCH (no event for it).
- C.4: balance.available IS sent (delivered by listen) during ordinary payments; mock never sends it.
- thin-only v1 event with no snapshot twin: v1.charge.dispute.under_review (new finding: thin and snapshot are not 1:1).
- D.4 DIFFERS partly: charge.dispute.closed, payment_intent.succeeded, setup_intent.succeeded have previous_attributes null; charge.refunded has it.
- S.e NEW: setup_intent.created event object showed status `succeeded` (create+confirm in one call) - the event object is not always the state at creation. Second run showed requires_confirmation. So `created` events can carry a later state.
- A.16 MATCH otherwise (payment_method.attached, setup_intent.succeeded; decline: setup_failed, requires_payment_method, last_setup_error).
- A.17 MATCH: payment_method.detached, prev {customer}, customer null, leaves list.
- H.9 DIFFERS: GET /v1/payment_methods without customer is allowed (returns a list). /v1/subscription_items without subscription: error (MATCH).
- A.4 DIFFERS: subscription with a default card is created already `active`. Events, all in ONE second, in list order: payment_intent.created, charge.succeeded, payment_intent.succeeded, customer.updated (prev currency), invoice.created, invoice.finalized, invoice_payment.paid, invoice.paid, invoice.payment_succeeded, customer.subscription.created (LAST, status active). No customer.subscription.updated, no incomplete state. (charge.updated follows seconds later.)
- S.e NEW, important: invoice.created and invoice.finalized carry data.object.status = `paid`: for a synchronous request every event's object is the state at the END of the request, not at the event. previous_attributes null on invoice.finalized/paid.
- NEW: customer.updated (currency set) fires on a customer's first invoice.
- NEW silent/volatile: invoice.webhooks_delivered_at set after events with no event; hosted_invoice_url / invoice_pdf differ on every read (like charge.receipt_url).
- B.1: customer.next_invoice_sequence is ABSENT from the customer at this version (not returned). Mock's most common silent change may not exist. (recheck)
- invoice line parent.type subscription_item_details; invoice payment id inpay_, status paid, payment {payment_intent, type}: MATCH (H.12 payments needs expand: yes).
- A.20 MATCH: coupon.created (unprefixed 8-char id: MATCH L.6), promotion_code.created, tax_rate.created. Customer update rejects `coupon` and `discounts` params at this version: could not create a customer-level discount (A.21 customer half / B.2 unverified; the `discount` key still exists on customer).
- A.5 DIFFERS: renewal = invoice.upcoming (object has no id), invoice.created (draft), customer.subscription.updated (prev items, latest_invoice). Invoice stays DRAFT ~1 h (automatically_finalizes_at). Then: invoice.updated (prev: status, number, amount_paid, attempt_count, hosted_invoice_url, ...), invoice.finalized, payment_intent.created, charge.succeeded, payment_intent.succeeded, invoice_payment.paid, invoice.paid, invoice.payment_succeeded. Mock: no invoice.upcoming, no invoice.updated, no draft hour.
- S.b NEW, important: `created` within one action is not causal: charge.succeeded/payment_intent.succeeded created 1 s BEFORE payment_intent.created; payment_intent.payment_failed before payment_intent.created.
- B.10 MATCH: pending invoiceitem joins the renewal invoice; its `invoice` is set with no event.
- K.10: the pending item's line comes FIRST, before the subscription line (mock: after). Line ids il_ random (mock derives from item id).
- K.7 DIFFERS: line tax taxability_reason `not_available` (mock standard_rated). Decision 40 DIFFERS: a subscription invoice's default_tax_rates = [the rate] (mock []).
- K.4/K.6: 33% of 4000 = 1320; tax 8.875% of 2680 = 238, of 2468 = 219: same as mock for these amounts (need a discriminating amount for 888 bp).
- B.3 DIFFERS: redeeming a coupon sends coupon.updated (prev times_redeemed, valid). Not silent.
- A.21 (subscription) MATCH + coupon.updated first: coupon.updated, customer.discount.created, customer.subscription.updated (prev discounts).
- D.10 DIFFERS: thin discount event related_object = {id: null, type: "discount", url: "/v1/customers/{cus}/discount"} even for a subscription's discount.
- A.6 (renewal) DIFFERS in extras: charge.failed, payment_intent.payment_failed, payment_intent.created, invoice.updated, invoice.finalized, customer.updated (prev delinquent) NEW, customer.subscription.updated (past_due), invoice.updated (next_payment_attempt), invoice.payment_failed. Invoice payment stays open: MATCH.
- test clocks emit test_helpers.test_clock.advancing/ready events.
- A.7 MATCH: retry reuses the payment intent and invoice payment, makes a new failed charge; + invoice.updated (attempt_count), invoice.updated (next_payment_attempt), invoice.payment_failed. Recovery (pay): customer.updated (delinquent), charge.succeeded, payment_intent.succeeded, invoice_payment.paid, invoice.updated, invoice.paid, invoice.payment_succeeded, customer.subscription.updated (past_due->active).
- A.8 MATCH: cancel_at_period_end -> customer.subscription.updated (prev cancel_at, cancel_at_period_end, canceled_at, cancellation_details); at the end customer.subscription.deleted, status canceled. Cancel now -> customer.subscription.deleted. H.3 MATCH: default list hides canceled, status=all shows.
- Decision 39 DIFFERS + NEW silent change: after cancellation the subscription's `discounts` becomes [] with NO event (customer.subscription.deleted still showed the discount; no customer.discount.deleted). Mock keeps the discount.
- subscription items remain listable after the subscription is canceled.
- A.9 DIFFERS: order is invoice.created (draft) first, then per item invoiceitem.created + invoice.updated (prev amounts, lines). Mock: items first, then invoice.created, no invoice.updated. Updating an item: no invoiceitem event (B.10 MATCH) but invoice.updated. Deleting an item: invoiceitem.deleted + invoice.updated.
- Finalize: payment_intent.created happens AT FINALIZATION (not at pay), then invoice.updated, invoice.finalized. Pay: charge.succeeded, payment_intent.succeeded, invoice.updated, invoice.paid, invoice.payment_succeeded; invoice_payment.paid arrived 9 s LATER than invoice.paid in one run (same second in others).
- I.2: deleted invoice item retrieve -> 404 resource_missing; deleted draft invoice retrieve -> 404 resource_missing (delete response is {id, object, deleted: true}).
- A.10 MATCH: deleting a draft deletes its items (invoiceitem.deleted, then invoice.deleted). D.1 nuance: invoice.deleted's data.object has status "deleted" (not the last live state).
- A.25 DIFFERS in order: pre-payment note: invoice.updated THEN credit_note.created. Void: invoice.updated THEN credit_note.voided (with previous_attributes status, voided_at). Post-payment: refund.created, charge.refunded, invoice.updated, credit_note.created (+ refund.updated, charge.refund.updated). K.9: number {invoice}-CN-01 MATCH; a note created by amount has NO line items (lines: []) - mock always makes one per invoice line.
- A.11 DIFFERS: void after failed attempt: invoice.updated, invoice.voided, then payment_intent.canceled (void_invoice); the invoice payment STAYS `open` (mock: canceled). Uncollectible leaves both open: MATCH.
- A.12 MATCH (+ invoice.updated): zero invoice paid at finalize, no payment objects, payments [].
- thin-only seen: v1.invoice.line_item_added (no snapshot twin).
- Every invoice state change also sends invoice.updated with previous_attributes; the named event (finalized/paid/voided) has previous_attributes null. (D.4)
- A.26: schedule start now: customer.subscription.created (active), invoice.created (DRAFT - a schedule-created subscription's first invoice waits the draft hour), subscription_schedule.created (active). Order subscription then schedule: MATCH. First payment an hour later.
- A.27 DIFFERS: phase change sends customer.subscription.updated (prev items, latest_invoice, plan, quantity) and NO subscription_schedule.updated; the schedule's current_phase moves silently (NEW silent change). Item swap is announced via the subscription event (old item id replaced by a new one).
- A.28 release: subscription_schedule.expiring IS sent (mock never), then subscription_schedule.updated (prev released_at, released_subscription, status, subscription) + subscription_schedule.released, then customer.subscription.updated (prev schedule). Order MATCH; extra events.
- A.28 cancel schedule: customer.subscription.deleted THEN subscription_schedule.canceled (mock: schedule first) DIFFERS; plus invoiceitem.created + invoice.created (proration draft).
- A.3 DIFFERS: customer delete: customer.deleted FIRST, then the subscription's draft invoices -> invoice.updated + invoice.marked_uncollectible, then customer.subscription.deleted. No invoiceitem.deleted, no payment_method.detached (pm.customer keeps the deleted id), a manually created draft invoice stays draft, no schedule event.
- CONNECT SETUP: POST /v1/accounts is REFUSED in this sandbox ("Stripe no longer recommends Accounts v1 ... enable Accounts v1 support in the Dashboard"). v1 account creation (Standard/Express/Custom) not testable without that setting. Only v2 creation tested.
- E.6 MATCH (suspect wrong): GET /v2/core/events lists all thin events with no filter, newest first; pagination by next_page_url/previous_page_url (page token), limit param.
- J.1: v2-created account in /v1/accounts has type "none": MATCH. A dashboard-created "standard" account shows in v2 list with applied_configurations [customer, merchant] (mock says [merchant]) and has controller.type application/is_controller true (mock: Standard = {type: account}).
- A.35 (v2 create): snapshot, labelled with the account: account.application.authorized (suspect wrong - it IS sent for platform-created accounts; object = application ca_...: MATCH), capability.updated x2 (mock never, C.10). No account.updated at creation.
- D.11 DIFFERS: thin v2 account events are many and bracketed: v2.core.account.created, v2.core.account[identity].updated, [defaults].updated, [configuration.merchant].updated, [configuration.recipient].updated, [configuration.*].capability_status_updated, v2.core.account_person.created. related_object.url carries ?include=... No plain v2.core.account.updated seen. They have no context (platform scope): MATCH.
- D.7 DIFFERS: account.application.authorized has NO thin twin (no v1.account.application.authorized delivered). v1.capability.updated thin exists with context, url /v1/account/capabilities/{id}.
- J.4: v2 account's v1 controller: {type application, is_controller true, fees.payer application, losses.payments application, requirement_collection application, stripe_dashboard.type none}; external_accounts key present: MATCH in shape.
- A.36 MATCH: account.updated labelled with the account, listed only in the account's scope (E.5 MATCH), thin v1.account.updated exists. D.6 DIFFERS: on a connected account's snapshot event `account` = acct_x but `context` = "acct_platform/acct_x" (a path), not the bare account id.
- A.37 mostly MATCH: account.external_account.created/.updated/.deleted labelled with the account. Order when replacing the default: created (new) THEN updated (old default) - mock does updated then created. B.15 DIFFERS: account.updated also fires around external-account changes (prev details_submitted/payouts_enabled/requirements, once with empty prev).
- I.2: retrieving a deleted external account -> error invalid_request_error "has been deleted and can no longer be used" (not 404, not a stub). Delete response: {id, object, currency, deleted: true}.
- G.3: /v1/accounts with a connected header -> error "You cannot access the connected accounts of your platform's connected accounts" (MATCH: refused). /v1/webhook_endpoints in a connected scope -> error "not permitted" (mock: empty list) DIFFERS. G.4 MATCH.
- more thin-only types: v2.core.account[requirements].updated, v2.money_management.payout_method.created.
- A.30 MATCH + extra: account scope: payment_intent.created, charge.succeeded, payment_intent.succeeded, then charge.updated (prev application_fee, balance_transaction, receipt_url) - charge.application_fee is null in charge.succeeded. Platform: application_fee.created, unlabelled. J.7: bt fee_details has the application_fee entry {type application_fee, application ca_}; fee object fields MATCH (fee_source {charge, type charge}, originating_transaction null, embedded refunds list). Fee's platform bt: type application_fee, +amount. Fees list in account scope: empty (J.3 MATCH). application_fee.charge expands from platform (H.14 MATCH).
- A.31 MATCH: application_fee.refunded per refund (previous_attributes null); no fee_refund event. K.2 DIFFERS: account-side balance transaction type is `adjustment` (mock: application_fee_refund). Embedded refunds and sub-list newest first: MATCH (H.11).
- A.32: platform: payment_intent.created, charge.succeeded, payment_intent.succeeded, transfer.created, charge.updated (prev balance_transaction, receipt_url, transfer). B.5 DIFFERS: charge.transfer is announced by charge.updated. B.13 DIFFERS (suspect confirmed): the account gets `payment.created` (object py_..., snapshot only - no thin twin v1.payment.created). J.5 MATCH: transfer_group group_pi_..., transfer_data {amount null, destination}, py fields (source_transfer, payment_method_details {stripe_account: {}, type}, customer/payment_intent/payment_method/outcome null). transfer.destination_payment expands from platform: MATCH. H.14 DIFFERS: py.source_transfer does NOT expand from the account.
- A.34 MATCH: transfer.reversed (prev amount_reversed, reversals); reversal has destination_payment_refund pyr_, source_refund null; account gets no refund events for it, only balance.available. pyr_ has destination_details: null (mock omits the key).
- J.6 DIFFERS: a py_ payment CAN be refunded directly from the connected account: creates a pyr_, sends refund.created + charge.refunded in the account, and transfer.reversed on the platform (a matching trr_ is created). Refunding the platform charge with reverse_transfer also reverses.
- balance.available fires in both scopes after money moves (C.4).
- H.8: charges?transfer_group works. Transfers list in account scope empty (J.3 MATCH).
- NOTE: all delivery observations (dups, order, delays, retries) came through `stripe listen`, not a registered endpoint: UNCONFIRMED for section F.
- A.29: manual payout in sandbox is paid within the same second: payout.updated (prev status, trace_id), payout.paid, payout.updated (trace_id), payout.created - all showing status paid (end-of-request state), payout.created LAST in the list. arrival_date ~1.3 days out; reconciliation_status not_applicable (manual). bt type payout, negative. balance_transactions?payout= on a manual payout -> error "can only be filtered on automatic transfers" (H.8).
- A.29 failure: payout.updated (prev failure_code, failure_message, status pending), payout.paid (!) then payout.failed, account.external_account.updated (status new -> errored), payout.updated (trace_id); failure_balance_transaction type payout_failure, +amount; balance.available ~60 s later. failure_code no_account.
- A.38 MATCH: person.created / person.updated (prev changed keys) / person.deleted, labelled with the account; deleted person retrieve -> 404 resource_missing; relationship filter works. Extra: person.updated (prev relationship) right before delete. thin-only: v1.person.relationship_changed, v2.core.account_person.created/updated/deleted.
- E.1: events of one object in the same second listed in an order consistent with the final state in this run (12 updates, 6 concurrent); created non-increasing down the list; event IDs are NOT monotonic (cannot sort by id). No inversion seen, sample small.
- E.2: event visible in /v1/events by the first poll after the write returned (<0.7 s incl. CLI start). No late event seen.
- E.3: starting_after/ending_before with unknown event id -> 404 resource_missing "No such notification". No events older than 29 days exist (new sandbox): retention n/a.
- E.4: type, types[], wildcard type (customer.*, customer.subscription.*), delivery_success, created all work; type+types together -> 400. Event has `context` key and request {id, idempotency_key}.
- E.5 MATCH: cross-scope retrieve is 404 resource_missing both ways; platform list has no account-labelled events.
- G.1: Stripe-Context alone works on v1. Both headers, different accounts: NOT a 400 (returned a list) DIFFERS.
- G.2 DIFFERS in type: unknown account -> code account_invalid, type `api_error` (mock: invalid_request_error). /v1/accounts/acct_bogus gives the same account_invalid (not resource_missing).
- G.7 MATCH: resource_missing with param id (invoice: param `invoice`). Unknown URL: invalid_request_error without code. Unknown param: code parameter_unknown.
- G.6: 300 requests in 9.8 s (~30/s, 150 concurrent): no 429. Limit not reached.
- G.8: an older Stripe-Version is accepted by Stripe.
- E.6: v2 events: types filter, object_id filter work; with account Stripe-Context lists the account's events (context "acct_platform/acct_x"); Stripe-Account on v2 is NOT a 400 (returned data, context null) G.1 DIFFERS; unknown id -> error code not_found (v2 envelope has no `type`). Thin event id evt_test_... 55 chars; keys changes, context, created, data, id, livemode, object, reason, related_object, snapshot_event, type. /v2/core/accounts under an account context -> empty list, not 400 (G.3 DIFFERS).
- H.1: default limit 10 MATCH; newest first, cursors work; limit=101 and limit=0 were NOT rejected. H.16 url bare path MATCH.
- H.4: cursor naming a DELETED customer still works (continues after it); unknown id -> 404 resource_missing.
- H.2 MATCH: archived product stays in default list. I.7: a product without prices can be deleted (then 404) - mock leaves out.
- H.3: invoices default list includes void/uncollectible/paid (no hiding).
- H.8: filters accepted: invoiceitems?pending, invoice_payments?invoice (and no filter at all), promotion_codes?coupon, balance_transactions?type, credit_notes?invoice, charges/payment_intents/setup_intents?customer, customers?email, prices?product, subscriptions?price, tax_rates?active, transfers?destination, payouts?status, application_fees?charge. refunds?charge=unknown -> 404.
- H.10 MATCH: embedded invoice.lines holds 10, has_more true, url /v1/invoices/{id}/lines, has total_count. H.11 DIFFERS: invoice lines (embedded and sub-list) are NEWEST FIRST, not creation order.
- K.6 DIFFERS (suspect confirmed): Stripe uses the exact percentage: 100000 at 8.875% = 8875 (mock 888 bp = 8880).
- K.4: 33% over 3x1001: per line [330,330,331] sum 991 (rounded down, remainder on one line) MATCH in principle; tax per line on the discounted amount, rounded per line: MATCH. amount_off 500 over lines 1000/100/100 -> 416/42/42: PROPORTIONAL to line amount, not "in order". amount_off > subtotal -> capped at subtotal MATCH.
- K.5 DIFFERS: a coupon in another currency is REJECTED with an error (mock applies nothing).
- K.8 DIFFERS: default_tax_rates on a (draft) invoice is NOT a frozen copy - archiving/renaming the rate shows through.
- I.3 MATCH: deleted coupon retrieve 404. H.15: expanding discounts.source.coupon after delete gives {id, object, deleted: true}; discount keys include source {coupon, type}, customer_account, checkout_session, invoice_item, subscription_item.
- K.2: types/categories seen - platform: adjustment/dispute (fee 2000), adjustment/dispute_reversal (fee 0, pending), application_fee/platform_earning, application_fee_refund/platform_earning_refund (negative, PLATFORM side), charge, refund, transfer (-), transfer_refund/transfer_reversal (+). account: adjustment/fee (the fee refund credit), charge (fee = app fee), payment/charge, payment_refund/refund, payout, payout_failure/payout_reversal. Charge fee on 6000 EUR = 214 (not 2.9%+30). With pm_card_bypassPending funds are available at once.
- A.15 (partial): creating a Checkout session sends NO events and creates NO payment intent (payment_intent null while open); expires_at 24 h. Sandbox required managed_payments[enabled]=false (else a product tax code). Expire -> checkout.session.expired only, url null. Zero-total session completed in Chrome: customer.discount.created, checkout.session.completed; payment_status is `paid` (mock: no_payment_required) DIFFERS; no payment intent, no invoice. K.10: pending invoice item not swept by a payment-mode session.
- Paid payment-mode and subscription-mode sessions NOT completed: hosted page needs a typed card number (saved card not offered); left for the user.
- I.5 MATCH: closed v2 account: /v1/accounts/{id} -> account_invalid (type api_error; mock says 404), absent from /v1/accounts; /v2/core/accounts/{id} -> closed true; ?closed=true lists only closed; default v2 list omits it. Close needs applied_configurations in the body. E.7 MATCH: events of a closed account unreadable (account_invalid). Close sends account.application.deauthorized (snapshot, connect) + thin v2.core.account.closed.
- A v2 account with only the `customer` configuration cannot be used as a v1 connected account at all (v2_account_missing_configuration).
- A.22-24: a `once` coupon on a new subscription: subscription.discounts is [] right after creation (discount consumed by the first invoice). Repeating coupon end: customer.discount.deleted is sent; the subscription's discounts becomes [] but customer.subscription.updated does not list `discounts` in previous_attributes.
- K.11 not tested (the legacy Charges+token call was refused and triggered a Stripe warning email; do not use /v1/charges with tokens).
- During the run the platform account itself emitted account.updated / capability.updated / person.* (sandbox onboarding activity, not from the scripts).

## Real webhook endpoints (2026-12-05, through a temporary public tunnel)

Two snapshot endpoints (`/v1/webhook_endpoints`, one with `connect=true`) and two thin event destinations (`/v2/core/event_destinations`, `events_from` `self` and `other_accounts`).

- F.1 MATCH: the platform endpoint got the platform's event only; the `connect=true` endpoint got the connected account's event (`account` set; in a delivery `context` is the bare account ID, unlike `/v1/events` where it is a path).
- F.2 MATCH: the `self` destination got the platform's thin event (no `context`); the `other_accounts` destination got the account's (`context` = the account ID). The names are `self` and `other_accounts` in the API.
- F.3 DIFFERS: a thin destination rejects `*` and patterns such as `v1.customer.*` in `enabled_events` ("invalid Event type(s)"); every type must be listed. A snapshot endpoint accepts `*`.
- F.10 MATCH: `Stripe-Signature` verifies as HMAC-SHA256 over `t.body` for snapshot and thin deliveries. Sandbox snapshot deliveries also carry a `v0` value; thin ones have `t` and `v1` only. `t` is the delivery time and differs on each retry. User-Agent: `Stripe/1.0` (snapshot), `Stripe/2.0` (thin).
- F.5: burst of 36 events over 6 customers, 8 concurrent writers: snapshot deliveries arrived in `created` order (0 inversions at one-second resolution), and for every customer the last delivered `customer.updated` held the final state; but within one customer two updates did arrive swapped once (u7 before u1). Thin deliveries: 10 arrival-order inversions against their millisecond `created`. Arrival minus `created`: median 0.2–0.3 s, max 1.0 s.
- F.4: 0 duplicates in 72 deliveries. A 200 answered after 15 s was not redelivered.
- F.6 / F.8 MATCH: a 500 is retried. The first retry came about 15 s later, for both kinds, and carried the **original** body ("first (refused)") although the newer event ("second (accepted)") had been delivered 8 s earlier. So a consumer that applies snapshots in arrival order goes backwards.
- F.13 DIFFERS: `pending_webhooks` read 0 on the event both right after creation and while its delivery was being refused; `delivery_success=false` listed nothing at that moment.
- A snapshot delivery's `api_version` is the endpoint's (`2026-11-18.endive`).
- F.7 (suspicion right, sandbox): a delivery refused every time, watched for 50 minutes. Snapshot endpoint: attempts at +1 s and +1779 s (about 30 min); in the earlier test its first retry came after 15 s, so the quick retry is not always made. Thin destination: +1 s, +16 s, +917 s (about 15 min). The schedule beyond 50 minutes was not observed. The endpoint stayed `enabled`.
- F.8: a retry's body is identical to the first attempt's except `pending_webhooks` (3 then 1 in the snapshot body); a thin retry is byte-identical. The signature's `t` is new on each attempt.
- F.6 / F.4 MATCH: a 200 answered after 45 s counts as a failure and is delivered again: the thin destination resent at +36 s (while the first request was still open, so the timeout is under 36 s; 15 s was tolerated), the snapshot endpoint at +1854 s. A slow consumer therefore receives duplicates.
- F.13: after the failures the event showed `pending_webhooks: 1` and appeared under `delivery_success=false`; right after the first refusal it had read 0. So the count lags.
- F.11 MATCH: no event created before the endpoints existed was delivered to them.
- Not tested: automatic disabling (F.9), secret rotation, deliveries queued for an account that is then closed (F.12), the schedule after the first hour.

## v1 account kinds (2026-12-05, after "Accounts v1 support" was enabled in the sandbox)

A Standard, an Express and a Custom account created with `POST /v1/accounts`, updated, then removed with `DELETE /v1/accounts/{id}`.

- A.35 create: every kind sends `account.application.authorized` in the account's scope (object = the application `ca_…`), snapshot only (no thin twin). Express and Custom also send `capability.updated` ×2 and `person.created`; Custom with a bank account sends `account.external_account.created`, then about 10 s later `account.updated` and `capability.updated` ×2 as it becomes active. Standard sends nothing else. No `account.updated` at creation. Thin extras: `v2.money_management.payout_method.created`, and on the platform `v2.signals.account_signal.fraudulent_merchant_ready`.
- A.36 update: `account.updated` (prev `metadata`, `settings`) labelled with the account, with thin twin `v1.account.updated`; no v2 thin event for a v1 account.
- J.4 DIFFERS: every kind has `controller.type: application` and `is_controller: true`, Standard included (`fees.payer: account`, `losses.payments: stripe`, `requirement_collection: stripe`, `stripe_dashboard.type: full`). Express: `fees.payer: application_express`, dashboard `express`. Custom: `fees.payer: application_custom`, `requirement_collection: application`, dashboard `none`. The `external_accounts` key is present on all three.
- J.1 DIFFERS: a v1-created account is **not** readable through the v2 API: retrieve gives `account_not_yet_compatible_with_v2` ("in progress of making … available … try again shortly"), still so after 150 s, and the v2 list omits it. (Accounts made in the dashboard were in the v2 list.) `/v2/core/accounts` allows `limit` up to 20.
- J.2: all three kinds can be removed with `DELETE /v1/accounts/{id}` (response `{id, object, deleted: true}`); each sends `account.application.deauthorized` to the connect endpoint. A thin `v1.account.updated` also arrived for each at removal. No platform-scope event.
- I.5 DIFFERS for v1 accounts: after removal `/v1/accounts/{id}` and the account's events give `account_invalid`; `/v2/core/accounts/{id}` gives "Permission denied" (not a closed account), and `?closed=true` does not list it. Only the v2-created account appears as closed.
- J.8: IDs are `acct_` plus 16 characters for every kind.

## Paid Checkout sessions (2026-12-05, paid by hand with the 4242 test card)

- A.15 payment mode: the payment intent is created only when the customer pays: `payment_intent.created` (`requires_payment_method`), `charge.succeeded`, `payment_intent.succeeded`, `checkout.session.completed` (`complete`, `paid`), then `charge.updated` about 3 s later. No `payment_method.attached`: the card is **not** attached to the customer (no `setup_future_usage`). No invoice.
- A.15 subscription mode: `payment_intent.created`, `charge.succeeded`, `payment_method.attached`, `payment_intent.succeeded`, `invoice.created`, `invoice.finalized`, `invoice.paid`, `invoice.payment_succeeded` (all four already showing `paid`), `customer.subscription.created` (already `active`), `checkout.session.completed`; `invoice_payment.paid` followed about 20 s later (listed twice). No `charge.updated` for this charge had appeared when the events were read, a minute or so after payment. The card is attached and becomes the subscription's `default_payment_method`; the customer's own default is unchanged. The session has `subscription` and `invoice` set and `payment_intent` null.
- Order: `checkout.session.completed` is last of the main sequence in both modes: MATCH. As elsewhere the payment events precede the invoice and subscription events, and event objects show the end state.
- K.10 MATCH: the customer's pending invoice item was not taken by the Checkout subscription's first invoice (one line, 2000), nor by the payment-mode sessions.
- L.5: completed sessions have `url: null`, `customer_details` filled from the customer.

## Remaining scenarios (2026-12-05)

- A.33 separate charge and transfer: `transfer.created` on the platform (with `source_transaction`, `transfer_group`), and `payment.created` in the account. The charge's `transfer` stays null (it is only set for destination charges) and the `py_` payment has no `transfer_group`. Works even with a negative platform balance when `source_transaction` names an available charge.
- Trial (C.8): creating a trialing subscription with a default card sends `setup_intent.created` and `setup_intent.succeeded` (Stripe makes a setup intent), `customer.updated` (currency), a zero invoice (`invoice.created`, `.finalized`, `.paid`, `.payment_succeeded`, all `paid`), `customer.subscription.created` (`trialing`). Three days before the end: `invoice.upcoming`, `customer.subscription.trial_will_end`. At the end: `invoice.created` (draft), `customer.subscription.updated` (prev `items`, `latest_invoice`, `status`), then about an hour later the usual payment sequence.
- A.7 end of dunning (sandbox default retry settings): the first attempt plus 8 retries, each 1.6 to 1.9 days apart (9 attempts, about 14 days). Each retry: `charge.failed`, `payment_intent.payment_failed`, `invoice.updated` ×2, `invoice.payment_failed`. After the last: `customer.subscription.deleted` (status `canceled`, `cancellation_details.reason: payment_failed`). The invoice **stays `open`** (only `auto_advance` turns false, `next_payment_attempt` null); its invoice payment stays `open`, the intent `requires_payment_method`, the customer `delinquent: true`. No `invoice.marked_uncollectible`. What happens depends on the account's retry settings.
- A subscription whose default payment method is changed also gets a `setup_intent.created` / `setup_intent.succeeded` pair.
- Automatic payouts: the v2 account's schedule was set to `daily` (`delay_days: 7`); nothing to read until Stripe runs one.
- S.9 / H.5 / H.6: 20 customers created in 1.8 s by 10 writers, three then deleted, while two readers paged `/v1/customers` (10 full passes) and one polled `/v1/events` with `ending_before`. No pass saw a duplicate or missed a present customer; the event poll got all 20 `customer.created` once each, in non-decreasing `created` order. 25 write-then-read pairs: no stale read. Small sample.

## Field presence: the mock's objects against Stripe's (M.1, 2026-12-05)

The mock was run standalone (the spec's example config, 4 days of history, seed 42), its state dumped through `/control/state`, and the set of key paths of each type compared with real objects of that type from the sandbox (platform and the v2 account). Nested objects are compared through their parents. The Stripe samples are small (1 to 58 objects per type), so a key the mock has and Stripe "lacks" may just not have occurred; keys Stripe has and the mock lacks are solid.

Stripe returns, the mock never does:

- account: `company`, `individual`, `login_links`, `settings.bacs_debit_payments`, `settings.card_issuing`, `settings.invoices`, `settings.sepa_debit_payments`, `external_accounts.total_count`.
- charge: `destination`, `dispute`, `order`, `source`, `radar_options`, and under `payment_method_details.card`: `extended_authorization`, `incremental_authorization`, `multicapture`, `overcapture`, `stored_credential_usage`.
- payment_intent: `source`, `payment_details`, `shared_payment_granted_token`, `allowed_payment_method_types`, `amount_details.shipping`, `amount_details.tax`, `last_payment_error.advice_code`, `.network_decline_code`, `.payment_method_type`, and `payment_method_options` entries for the other enabled methods.
- subscription: `plan`, `quantity`, `items.data[].plan`, `billing_mode.updated_at`; price: `recurring.trial_period_days`; product: `attributes`, `type`; coupon: `type`.
- invoice: `status_details`, `total_pretax_credit_amounts`, `lines.data[].pretax_credit_amounts`.
- dispute: `balance_transaction`; refund: `destination_details.card.reference`; setup_intent: `last_setup_error.advice_code`, `.network_decline_code`, `.payment_method`; checkout session: `marketing_attributions`.
- embedded lists `application_fee.refunds`, `transfer.reversals`, `account.external_accounts` carry `total_count`.

Most of these are legacy or undocumented fields that the OpenAPI spec leaves out (`plan`, `quantity`, `source`, `order`, `destination`, `type`), so a consumer that stores unknown fields will see them only against real Stripe.

The mock returns, Stripe did not (in this sample):

- customer: `next_invoice_sequence` (confirmed absent on every real customer).
- account: `groups`, `business_profile.monthly_estimated_revenue`, `tos_acceptance.service_agreement`; bank_account: `customer`; person: the kana/kanji fields, `gender`, `nationality`, `political_exposure`, `registered_address`, `maiden_name`, `full_name_aliases`, `id_number_provided`, `ssn_last_4_provided`, `us_cfpb_data` (the real person was a German individual, so these may be country-dependent).
- invoice: `amount_paid_off_stripe`, `lines.data[].subscription`; checkout session: `optional_items`, `tax_id_collection`.
- credit_note: line items (the real notes were created by amount and have none).

No key differences: balance_transaction, invoice_payment, payout, promotion_code, tax_rate. Compared afterwards, fetched directly (21 real card payment methods, attached and unattached; 6 real schedules in the states `not_started`, `active`, `released` and `canceled`, against 5417 and 157 from the mock):

- payment_method: Stripe has `shared_payment_granted_token`, which the mock lacks; nothing the other way. `card.checks.cvc_check` is `"pass"` on every real card and always `null` in the mock.
- subscription_schedule: Stripe has `renewal_interval`, `billing_mode.updated_at`, `default_settings.default_source` and `phases[].items[].plan`, which the mock lacks. The mock has `phases[].automatic_tax`, `phases[].trial` and elements in `phases[].default_tax_rates`, which the real schedules did not (none of them used tax or trials, so this may be the sample). The mock's run produced only `active` and `canceled` schedules.

Still not compared on their own: the types only reachable through a parent (they are covered as nested objects of their parents above).

Side finding about the mock itself: with the spec's example config, 45 days of history did not finish generating in 8 minutes (debug build, 8 GB of memory), and after a 4-day start a `POST /control/step` of 48 h did not return within 10 minutes (9 GB). The 4-day state dump is 355 MB.

## Late additions (found when auditing this log, 2026-12-05)

- Objects that belong to a test clock (customers, subscriptions, schedules, invoices) are left out of the plain list endpoints; they come back only when the list is filtered by `test_clock` or by their customer, or when retrieved by ID. The mock has no test clocks, so this is not a mock difference, but it explains why some list checks returned few objects.
- API parameters that differ from what the mock spec's wording suggests, at `2026-11-18.endive` (the mock has no write API, so these are notes for whoever drives real Stripe, not mock differences): a promotion code is created with `promotion[type]=coupon` and `promotion[coupon]=…`; payment intents reject `payment_method_types` unless automatic payment methods are turned off, so the run used `automatic_payment_methods[enabled]=true` with `allow_redirects=never`; a customer update rejects `coupon` and `discounts`; closing a v2 account needs `applied_configurations` in the body; `/v2/core/accounts` allows `limit` up to 20.

## Silent-change checks that were still open (2026-12-05, after the first commit)

- B.17 MATCH: a payment method created without a customer sends no event.
- B.3 DIFFERS (promotion code half): redeeming a promotion code sends `promotion_code.updated` (prev `times_redeemed`), as the coupon does.
- A.22 (subscription): removing a subscription's discount sends `customer.subscription.updated`, then `customer.discount.deleted`: order MATCH. A `promotion_code.updated` also appears between them. The delete response is the discount with `deleted: true`.
- B.2 / A.21 customer half: a customer-level discount cannot be made through the API at this version at all: `coupon`, `discounts` and `promotion_code` are unknown parameters on customer create as well as update. So the mock's customer-level discounts (and their silent `customer.discount` change) have nothing to be compared with; whether they should exist in the mock is a spec question.
- A.20 DIFFERS, and two NEW silent changes: deleting a coupon sends only `coupon.deleted`. Its promotion code becomes `active: false` with **no** `promotion_code.updated`, and a live subscription discount made from it disappears (`discounts: []`) with **no** `customer.discount.deleted` and no `customer.subscription.updated`. Nothing further arrived within 60 s.
- B.16 DIFFERS: after a pre-payment credit note on an open invoice with a failed attempt, the payment intent's `amount` and the invoice payment's `amount_requested` change **at once** (5000 to 3500), not at the next attempt. Neither change has an event of its own (no payment intent event); only `invoice.updated` and `credit_note.created` are sent. So the staleness the mock models does not exist, but the silent change does.

## Fixtures (2026-12-07)

Payloads for T.1 to T.4 were captured with the Stripe CLI at `Stripe-Version: 2026-11-18.endive` and saved under `crates/stripe-schema/fixtures/calibration/`.

- T.3: the `customer.updated` sent before a customer's first pending item's `invoiceitem.created` has `previous_attributes: {"currency": null}` and the customer's `currency` `eur`: the change is the currency being set, as the mock assumed.

## Audit fix wave (2026-12-07, Stripe CLI, test sandbox, `Stripe-Version: 2026-11-18.endive` unless said)

Made for the fixes after the audit of the v2 mock. Rows T.9 to T.15.

- T.9 (one-off invoice and pending items): a customer with one pending invoice item (eur 1200); `POST /v1/invoices -d customer=…` with no other parameter. The draft: `lines.total_count: 0`, `subtotal: 0`, `amount_due: 0`; the item stays pending (`invoice: null`). A one-off invoice does not take up pending items by default (the mock joined them: DIFFERS). The draft showed `auto_advance: false`, `period_start == period_end == created`, and `webhooks_delivered_at` equal to `created` (the sandbox has no webhook endpoint).
- T.10 (mixed currencies): (a) a customer whose only pending invoice item is eur accepted a second invoice item in usd (200; the item has `currency: usd`). (b) A customer with an active eur subscription was refused a usd subscription: 400, message "You cannot combine currencies on a single customer. This customer has an active subscription, subscription schedule, discount, quote, or invoice item with currency eur."
- T.11 (a draft follows its customer): after `POST /v1/customers/{id} -d name=…`, a retrieve of the customer's existing draft invoice showed the new `customer_name`. Whether an `invoice.updated` was sent was not read.
- T.12 (always-empty expandable arrays): `expand[]=discounts` on an invoice retrieve: 200, `discounts: []`. `expand[]=account_tax_ids`: 200, `account_tax_ids: null`.
- T.13 (bare `created`): `GET /v1/customers?created=1&limit=1`: 200, an empty list; a bare integer `created` is accepted and means equality.
- T.14 (`cancel_at`): new subscription `cancel_at: null`. After `POST … -d cancel_at_period_end=true`: `cancel_at` equals the item's `current_period_end`, `canceled_at` is the time of the request, `cancel_at_period_end: true`. The same subscription read at `2025-02-24.acacia` shows the same `cancel_at` (and the top-level `current_period_end`). After `cancel_at_period_end=false`: `cancel_at: null` and `canceled_at: null`.
- T.15 (renewal invoice period; test clock advanced past one monthly renewal, card pays): the renewal invoice (`billing_reason: subscription_cycle`) has `created` = the old period's end, `period_start` = the old period's start, `period_end` = the old period's end (the period just ended). The first invoice (`subscription_create`): `period_start == period_end == created`. Both paid invoices show `auto_advance: false`. The subscription after renewal: `status: active`, `latest_invoice` the renewal invoice, item period moved on by one month.
- Not observed: a past-due subscription whose later invoice is paid (the sandbox's retry schedule ends dunning within the period); a Connect destination (the sandbox is not a Connect platform).

## Full embedded pages (2026-12-07, Stripe CLI, test sandbox, `Stripe-Version: 2026-11-18.endive`)

Made later the same day, for the question of embedded lists past a full page. Rows T.16 and T.17.

- T.16 (subscription with more than 10 items): a subscription created with 11 items. The create response and a retrieve embed all 11 in `items.data`, `has_more: false`, `total_count: 11`. The `customer.subscription.created` event's `data.object.items` is the same (11, `has_more: false`). After `POST /v1/subscription_items` added a 12th item: a retrieve embeds all 12 (`has_more: false`, `total_count: 12`); the `customer.subscription.updated` event's `data.object.items.data` has 12 entries with the new item last (index 11), and `previous_attributes` has the one key `items`, whose `data` has the 11 earlier items. So `subscription.items` is not cut at 10. More than 12 items was not tried.
- T.17 (invoice with more than 10 lines): the first invoice of that 11-item subscription. A retrieve embeds 10 lines in `lines.data`, `has_more: true`, `total_count: 11`. The `invoice.created` event's `data.object.lines` is the same (10, `has_more: true`, `total_count: 11`). So an invoice's 11th line is in no retrieve body and no event payload; it is reachable only through the lines list. Which line is left out was not read.

## Cursors and parents of lists (2026-12-12, Stripe CLI, test sandbox, `Stripe-Version: 2026-11-18.endive`)

Asked by the design of the Stripe client (`docs/2026-12-12-stripe-client-design.md`), section 8.1. Rows T.19 to T.24.

- Three customers A, B, C. A got four `pm_card_visa` cards, about 1 s apart; B one card; C one card, then C was deleted. Later B got a second card and, 1.5 s after it, A a fifth card.
- A's list: newest first. The second card was detached. `starting_after` it: the two older cards. `ending_before` it: the newest card. No error.
- B's first card (newer than all of A's cards at the time) as `starting_after` on A's list: all three of A's attached cards. B's second card (between A's fourth and fifth cards): `starting_after` gave A's three older cards, `ending_before` gave A's fifth card. So the cursor is a position by creation, also for a card of another customer.
- `starting_after=cus_…` (another type) on A's list: 400 (the status read later with `--show-headers`; this run did not read it), `param` `starting_after`, "No such PaymentMethod: 'cus_…'".
- C's list after the delete: no cursor gives 404 `param` `id` "No such customer"; with C's own card as `starting_after`, the same; with an unknown `pm_` as `starting_after`, `param` `starting_after` (cursor first). This run did not read the status; read later with `--show-headers`, the parent errors were 404 and the cursor error 400.
- Each filter was tried with an unknown ID (`<prefix>_NotARealId0000`), alone and with an unknown `starting_after` of the listed type; the results are in T.21 and T.23. With C (deleted) as `customer=` on seven lists: T.22.
- `invoice_payments?starting_after=inpay_unknown` and `?ending_before=`: 404, `param` `invoice_payment`.
- Later the same day: two subscriptions of A (two items each, about 1 s apart) and two charges (`pm_card_visa` payment intents) with refunds a1, b1, a2 about 1 s apart. An item of the second subscription as a cursor on the first's `subscription_items`, and a line of the second's first invoice on the first's `/lines`: refused (T.19). Refund b1 on `refunds?charge={a}`: a position, `starting_after` gave [a1], `ending_before` gave [a2]. On `/v1/charges/{a}/refunds`: 400 `resource_missing`.
- Every status in T.19 to T.25 was then read again with `stripe get --show-headers`. List errors are 400 except the ones T.25 names; retrieves are 404.
- Sandbox objects of this run: customers A, B (C deleted), their cards, the product "calib cursor product" with two monthly eur prices, two subscriptions of A, three payment intents with their charges and refunds.
- Read again with `--show-headers` after A and B were deleted: `/v1/customers/{C}/payment_methods` 404 `param` `id`; with an unknown `pm_` as `starting_after`, 400 `param` `starting_after`; A's list with B's card as `starting_after` (both customers deleted now), 404 `param` `id`.
- Clean-up: customers A and B deleted (their subscriptions canceled), the product archived. The payment intents, charges and refunds stay; Stripe cannot delete them.
- T.26: a new customer with one paid payment intent (`pm_card_visa`, eur 10.00). Before the delete, `charges?customer=` and `payment_intents?customer=` listed the charge and the intent. After the delete (and a 2 s wait), both lists gave the same objects, 200, and both retrieves still named the customer. The customer stays deleted; the charge and intent cannot be deleted.
- T.27: a product with one eur price; its `DELETE` answered 400 (read with `--show-headers`), "This product cannot be deleted because it has one or more user-created prices."; the product was then archived. A second product without prices was deleted; `/v1/prices?product=` naming it answered 400 `resource_missing`, `param` `product`.
