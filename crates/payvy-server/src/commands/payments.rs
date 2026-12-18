//! Payments: what Payvy asked the bank to do for a bill, and what the bank
//! did. A payment is sent once, under an idempotency key the bank honours,
//! so an unclear answer is resolved by asking again with the same key. The
//! bank's answer moves the bill: sent marks it paid; failed, cancelled or
//! rejected takes back the release so a person can look; an ACH return
//! reopens a paid bill.

use payvy_domain::bills::State;
use payvy_domain::workflow::AutoPayLimit;
use payvy_pay::{BankError, Mercury, Method, Mode, Observed, Payment, Status};
use payvy_store::{self as store, Bill, NewPayment, Payee, PaymentRow, PaymentUpdate};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::provider::{self, Capability, Provider};
use super::{CommandError, Cx, bank};

/// Going or gone: at most one per bill.
pub(super) fn is_live(status: &str) -> bool {
    matches!(
        status,
        "submitting" | "awaiting_bank_approval" | "pending" | "exported" | "sent"
    )
}

/// Still waiting on the bank (or on a NACHA batch to settle).
pub(super) fn is_open(status: &str) -> bool {
    matches!(
        status,
        "submitting" | "awaiting_bank_approval" | "pending" | "exported"
    )
}

/// The plan for what will actually be sent: the payable amount.
pub(super) fn plan_for(
    c: &store::BankConnection,
    p: &Payee,
    payable_cents: payvy_domain::Cents,
) -> Value {
    json!({
        "bank": c.provider, "connection_id": c.id, "from_account": c.account_name, "mode": c.mode,
        "to": p.recipient_name, "destination": p.destination, "method": p.method,
        "amount_cents": payable_cents,
        "then": match Provider::of(c) {
            Ok(Provider::Airwallex) => {
                "Airwallex sends it, or holds it for approval when the company's Airwallex approval rules apply"
            }
            _ if Mode::parse(&c.mode) == Some(Mode::Request) => {
                "waits in Mercury until a Mercury admin approves it"
            }
            _ => "sent at once",
        },
    })
}

/// Paying in another currency waits for #216: every provider refuses it
/// clearly rather than sending minor units as if they were USD.
pub(super) fn require_usd_bill(bill: &Bill) -> Result<(), CommandError> {
    if bill.currency != "USD" {
        return Err(CommandError::Conflict(format!(
            "Paying in {} is not supported yet: Payvy can't pay this bill through any bank yet. Release it with pay_elsewhere: true and pay it outside Payvy, then record it with bill.mark_paid",
            bill.currency
        )));
    }
    Ok(())
}

/// Checks a bank payment can go where the payee says, at release preview
/// and again at commit: Airwallex re-reads the beneficiary and refuses a
/// changed or missing one (and validates the transfer on preview). What
/// it found joins the plan. Other banks have nothing to check here.
pub(super) async fn check_destination(
    cx: &mut Cx<'_>,
    c: &store::BankConnection,
    p: &Payee,
    payable_cents: payvy_domain::Cents,
) -> Result<Option<Value>, CommandError> {
    match Provider::of(c)? {
        Provider::Airwallex => Ok(Some(
            super::airwallex::check_release(cx, c, p, payable_cents).await?,
        )),
        Provider::Mercury | Provider::Rho | Provider::Ramp | Provider::Nacha => Ok(None),
    }
}

/// Who authorized a payment: a person's release, or a workflow's automatic
/// pay step (which the auto-pay limit caps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Authority {
    Person,
    Workflow,
}

/// Refuses an automatic payment over the auto-pay limit in force now. Holds
/// the limit lock (shared) for the rest of the transaction, so a limit
/// lowered at this moment waits until this payment is decided.
pub(super) async fn within_auto_pay_limit(
    cx: &mut Cx<'_>,
    bill: &Bill,
) -> Result<(), CommandError> {
    require_usd_bill(bill)?;
    let (company, vendor) =
        store::auto_pay_limits_for_payment(&mut cx.tx, cx.org, bill.vendor_id).await?;
    let limit = AutoPayLimit::effective(company, vendor);
    let payable = super::bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    if !limit.allows(payable) {
        return Err(CommandError::Conflict(format!(
            "{}: a person releases this bill; it isn't paid automatically",
            limit.reason()
        )));
    }
    Ok(())
}

fn check_automatic_adjustments(amounts: &store::payables::Payable) -> Result<(), CommandError> {
    if let Some(number) = &amounts.credit_number {
        return Err(CommandError::Conflict(super::bills::credit_release_reason(
            number,
        )));
    }
    if amounts.disputed_cents > 0 {
        return Err(CommandError::Conflict(
            "part of this bill is disputed: a person releases it; it isn't paid automatically"
                .into(),
        ));
    }
    Ok(())
}

/// Creates the payment and sends it. Called by `bill.release` and
/// `bill.auto_pay` on commit.
pub(super) async fn submit(
    cx: &mut Cx<'_>,
    bill: &Bill,
    c: &store::BankConnection,
    payee: &Payee,
    authority: Authority,
    remittance_suppressed_by: Option<&str>,
) -> Result<PaymentRow, CommandError> {
    // Every new payment, however it was asked for, needs the plan.
    cx.require(crate::entitlements::Need::Payments).await?;
    require_usd_bill(bill)?;
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let amounts = super::bills::payable(cx, bill.id, bill.amount_cents).await?;
    if authority == Authority::Workflow {
        check_automatic_adjustments(&amounts)?;
        within_auto_pay_limit(cx, bill).await?;
    }
    let payable_cents = amounts.payable_cents;
    // Re-check pinned workflow rules under the payment advisory lock: honours
    // wait_until, no_transfer, and (for auto-pay) hold_for_person / eval errors.
    super::rules::check_payment_gate(cx, bill, payable_cents, authority == Authority::Workflow)
        .await?;
    // Funding changes take the same advisory lock, so this re-check is
    // settled: a bill that stopped being customer funded after it was
    // evaluated (a withdrawal, or a full-to-partial correction) is not
    // sent. A funding exception permitted by override was released
    // knowingly and is honoured inside funding_block_reason.
    if let Some(reason) = super::purchase_orders::funding_block_reason(cx, bill).await? {
        return Err(CommandError::Conflict(reason));
    }
    super::purchase_orders::ensure_no_outside_payment_for_submit(
        cx,
        bill,
        authority == Authority::Workflow,
    )
    .await?;
    let earlier = store::bill_payments(&mut cx.tx, bill.id).await?;
    if let Some(live) = earlier.iter().find(|p| is_live(&p.status)) {
        return Err(CommandError::Conflict(format!(
            "payment {} for this bill is already {}",
            live.id, live.status
        )));
    }
    // The key is the same on a retry of this attempt, and new for the next
    // attempt after a failure.
    let key = format!("payvy-{}-{}", bill.id.simple(), earlier.len() + 1);
    let row = store::insert_payment(
        &mut cx.tx,
        cx.org,
        &NewPayment {
            id: Uuid::new_v4(),
            bill_id: bill.id,
            connection_id: c.id,
            payee_id: payee.id,
            amount_cents: payable_cents,
            method: &payee.method,
            idempotency_key: &key,
            created_at: cx.now,
            created_by: &cx.actor.name,
        },
    )
    .await?;
    if let Some(by) = remittance_suppressed_by {
        store::set_payment_remittance_suppression(&mut cx.tx, row.id, by).await?;
    }
    cx.emit(
        "payment.created",
        bill.id,
        json!({ "payment_id": row.id, "bill_id": bill.id, "amount_cents": row.amount_cents, "currency": bill.currency,
                "to": payee.recipient_name, "destination": payee.destination, "method": payee.method }),
    )
    .await?;
    let outcome = send(cx, c, payee, &row, bill).await?;
    apply(cx, row, bill, outcome).await
}

/// What Payvy writes on every payment it asks for; it names the bill.
fn note(bill: &Bill) -> String {
    format!("Payvy bill {}", bill.id)
}

/// The bank note for a group names the group, never a bill.
fn group_note(group: &store::PaymentGroup) -> String {
    format!("Payvy payment group {}", group.id)
}

/// The bank memo for a group: the invoices it pays.
fn group_memo(bills: &[Bill]) -> String {
    let numbers: Vec<&str> = bills.iter().map(|b| b.invoice_number.as_str()).collect();
    format!("Invoices {}", numbers.join(", "))
}

// ── Paying several bills as one payment ─────────────────────────────────────

/// Creates a payment group and one member row per bill, then sends ONE
/// payment for the total. The caller (`bill.release_together`) has
/// already run every release check per bill and released them; this
/// re-checks the money facts under the same locks `submit` takes, in
/// the same order. Bills must arrive sorted by id.
///
/// The group's key is deterministic for the attempt: a short hash of
/// the sorted bill ids names the set, and the attempt number is the
/// anchor (first) bill's payment count + 1, in the spirit of
/// `payvy-{bill}-{attempt}`. A resend of this attempt reads the stored
/// key back, so it is always the same; a new attempt after a failure
/// counts the failed rows and gets a new key. Member keys derive from
/// it and are never sent.
pub(super) async fn submit_group(
    cx: &mut Cx<'_>,
    bills: &[Bill],
    c: &store::BankConnection,
    payee: &Payee,
    remittance_suppressed_by: Option<&str>,
) -> Result<store::PaymentGroup, CommandError> {
    cx.require(crate::entitlements::Need::Payments).await?;
    for b in bills {
        require_usd_bill(b)?;
    }
    if bills.windows(2).any(|w| w[0].currency != w[1].currency) {
        return Err(CommandError::Conflict(
            "these bills are in different currencies and can't be paid as one payment".into(),
        ));
    }
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    // Per-bill payable amounts, re-read now; every submit gate again.
    let mut payables: Vec<(Bill, payvy_domain::Cents)> = Vec::new();
    for bill in bills {
        if let Some(reason) = super::purchase_orders::funding_block_reason(cx, bill).await? {
            return Err(CommandError::Conflict(format!(
                "bill {} ({}): {reason}",
                bill.invoice_number, bill.id
            )));
        }
        super::purchase_orders::ensure_no_outside_payment_for_submit(cx, bill, false).await?;
        let earlier = store::bill_payments(&mut cx.tx, bill.id).await?;
        if let Some(live) = earlier.iter().find(|p| is_live(&p.status)) {
            return Err(CommandError::Conflict(format!(
                "payment {} for bill {} is already {}",
                live.id, bill.invoice_number, live.status
            )));
        }
        let payable = super::bills::payable(cx, bill.id, bill.amount_cents)
            .await?
            .payable_cents;
        super::rules::check_payment_gate(cx, bill, payable, false)
            .await
            .map_err(|e| super::bills::named_refusal(bill, e))?;
        payables.push((bill.clone(), payable));
    }
    let anchor = &payables[0].0;
    let attempt = store::bill_payments(&mut cx.tx, anchor.id).await?.len() + 1;
    let set = payables
        .iter()
        .map(|(b, _)| b.id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let group_key = format!(
        "payvy-together-{}-{}",
        &crate::hash_key(&set)[..16],
        attempt
    );
    let total: payvy_domain::Cents = payables.iter().map(|(_, p)| *p).sum();
    let group = store::insert_payment_group(
        &mut cx.tx,
        cx.org,
        &store::NewPaymentGroup {
            id: Uuid::new_v4(),
            connection_id: c.id,
            payee_id: payee.id,
            vendor_id: anchor.vendor_id,
            amount_cents: total,
            method: &payee.method,
            idempotency_key: &group_key,
            remittance_suppressed_by,
            created_at: cx.now,
            created_by: &cx.actor.name,
        },
    )
    .await?;
    let mut members: Vec<(PaymentRow, Bill)> = Vec::new();
    for (bill, payable) in &payables {
        let member_key = format!("{group_key}-{}", bill.id.simple());
        let row = store::insert_payment(
            &mut cx.tx,
            cx.org,
            &NewPayment {
                id: Uuid::new_v4(),
                bill_id: bill.id,
                connection_id: c.id,
                payee_id: payee.id,
                amount_cents: *payable,
                method: &payee.method,
                idempotency_key: &member_key,
                created_at: cx.now,
                created_by: &cx.actor.name,
            },
        )
        .await?;
        let row = store::assign_payment_group(&mut cx.tx, row.id, group.id).await?;
        cx.emit(
            "payment.created",
            bill.id,
            json!({ "payment_id": row.id, "bill_id": bill.id, "amount_cents": row.amount_cents,
                    "to": payee.recipient_name, "destination": payee.destination,
                    "method": payee.method, "group_id": group.id, "group_total_cents": total }),
        )
        .await?;
        members.push((row, bill.clone()));
    }
    cx.emit(
        "payment.group_created",
        group.id,
        json!({ "group_id": group.id, "vendor_id": group.vendor_id,
                "bill_ids": payables.iter().map(|(b, _)| b.id).collect::<Vec<_>>(),
                "amount_cents": total, "to": payee.recipient_name,
                "destination": payee.destination, "method": payee.method }),
    )
    .await?;
    let only_bills: Vec<Bill> = payables.iter().map(|(b, _)| b.clone()).collect();
    let outcome = send_group(cx, c, payee, &group, &only_bills).await?;
    apply_group(cx, group, members, outcome).await
}

async fn send_group(
    cx: &mut Cx<'_>,
    c: &store::BankConnection,
    payee: &Payee,
    group: &store::PaymentGroup,
    bills: &[Bill],
) -> Result<Result<Observed, BankError>, CommandError> {
    const WHAT: Capability = Capability::Pay;
    match provider::require(c, WHAT)? {
        Provider::Mercury => {
            let client = bank::mercury(cx, c, WHAT)?;
            send_group_mercury(&client, c, payee, group, bills).await
        }
        Provider::Airwallex => super::airwallex::send(cx, c, payee, &group_attempt(group)).await,
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => Err(p.unsupported(WHAT)),
    }
}

async fn send_group_mercury(
    client: &Mercury,
    c: &store::BankConnection,
    payee: &Payee,
    group: &store::PaymentGroup,
    bills: &[Bill],
) -> Result<Result<Observed, BankError>, CommandError> {
    let method = Method::parse(&payee.method)
        .ok_or_else(|| anyhow::anyhow!("payee {} has unknown method {}", payee.id, payee.method))?;
    let mode = Mode::parse(&c.mode)
        .ok_or_else(|| anyhow::anyhow!("connection {} has unknown mode {}", c.id, c.mode))?;
    Ok(client
        .pay(
            mode,
            &Payment {
                account_id: &c.account_id,
                recipient_id: &payee.recipient_id,
                amount_cents: group.amount_cents,
                method,
                idempotency_key: &group.idempotency_key,
                note: &group_note(group),
                memo: &group_memo(bills),
            },
        )
        .await)
}

/// Asks the bank where a group stands; a closed request is searched for
/// by the group's note, recipient and total, as for one bill.
async fn observe_group(
    cx: &mut Cx<'_>,
    c: &store::BankConnection,
    group: &store::PaymentGroup,
) -> Result<Result<Observed, BankError>, CommandError> {
    const WHAT: Capability = Capability::PaymentStatus;
    match provider::require(c, WHAT)? {
        Provider::Mercury => {
            let client = bank::mercury(cx, c, WHAT)?;
            observe_group_mercury(&client, cx, c, group).await
        }
        Provider::Airwallex => {
            let payee = store::get_payee(&mut cx.tx, group.payee_id).await?;
            super::airwallex::observe(cx, c, payee.as_ref(), &group_attempt(group)).await
        }
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => Err(p.unsupported(WHAT)),
    }
}

async fn observe_group_mercury(
    client: &Mercury,
    cx: &mut Cx<'_>,
    c: &store::BankConnection,
    group: &store::PaymentGroup,
) -> Result<Result<Observed, BankError>, CommandError> {
    let seen = client
        .status(
            &c.account_id,
            group.transaction_id.as_deref(),
            group.request_id.as_deref(),
        )
        .await;
    let closed_request =
        matches!(&seen, Ok(o) if o.status.did_not_pay() && o.transaction_id.is_none());
    if !closed_request {
        return Ok(seen);
    }
    let Some(payee) = store::get_payee(&mut cx.tx, group.payee_id).await? else {
        return Ok(seen);
    };
    Ok(
        match client
            .find_noted(
                &c.account_id,
                &group_note(group),
                &payee.recipient_id,
                group.amount_cents,
            )
            .await
        {
            Ok(Some(mut made)) => {
                made.request_id = made.request_id.or(group.request_id.clone());
                Ok(made)
            }
            Ok(None) => seen,
            Err(e) => Err(e),
        },
    )
}

/// Records the bank's answer on a group and moves every member's bill
/// to match — the group form of `apply`.
async fn apply_group(
    cx: &mut Cx<'_>,
    group: store::PaymentGroup,
    members: Vec<(PaymentRow, Bill)>,
    outcome: Result<Observed, BankError>,
) -> Result<store::PaymentGroup, CommandError> {
    let observed = match outcome {
        Ok(o) => o,
        Err(BankError::Refused(m) | BankError::Unauthorized(m)) => Observed {
            status: Status::Failed,
            transaction_id: None,
            request_id: None,
            failure: Some(m),
            link: None,
        },
        Err(BankError::Unclear(m)) => {
            tracing::warn!(group = %group.id, "bank unclear: {m}");
            store::touch_payment_group(&mut cx.tx, group.id, cx.now).await?;
            return store::get_payment_group(&mut cx.tx, group.id)
                .await?
                .ok_or(CommandError::NotFound("payment group"));
        }
    };
    let before = group.status.clone();
    let after = observed.status.as_str();
    let updated = store::update_payment_group(
        &mut cx.tx,
        group.id,
        &PaymentUpdate {
            status: after,
            request_id: observed.request_id.as_deref(),
            transaction_id: observed.transaction_id.as_deref(),
            failure: observed.failure.as_deref(),
            link: observed.link.as_deref(),
        },
        cx.now,
    )
    .await?;
    if before == "sent" && after != "sent" {
        store::mark_remittance_payment_later(
            &mut cx.tx,
            group.id,
            if after == "returned" {
                "returned"
            } else {
                "failed"
            },
        )
        .await?;
    }
    let fresh = store::payment_group_members(&mut cx.tx, group.id).await?;
    if before == after {
        for row in &fresh {
            super::ledger::on_bank_reference(cx, row).await?;
        }
        return Ok(updated);
    }
    for (row, bill) in &members {
        let member = fresh
            .iter()
            .find(|m| m.id == row.id)
            .cloned()
            .unwrap_or_else(|| row.clone());
        cx.emit(
            &format!("payment.{after}"),
            bill.id,
            json!({ "payment_id": member.id, "bill_id": bill.id, "from": before, "to": after,
                    "transaction_id": member.transaction_id, "failure": member.failure,
                    "group_id": group.id }),
        )
        .await?;
        match observed.status {
            Status::Sent if bill.state == State::Open => {
                let paid_on = cx.today();
                store::mark_paid(
                    &mut cx.tx,
                    bill.id,
                    paid_on,
                    &member.method,
                    member.transaction_id.as_deref(),
                )
                .await?;
                let amounts = super::bills::payable(cx, bill.id, bill.amount_cents).await?;
                cx.emit(
                    "bill.paid",
                    bill.id,
                    json!({ "bill_id": bill.id, "amount_cents": member.amount_cents,
                            "invoiced_cents": bill.amount_cents,
                            "disputed_cents": amounts.disputed_cents,
                            "credited_cents": amounts.credited_cents,
                            "paid_on": paid_on,
                            "method": member.method, "reference": member.transaction_id,
                            "payment_id": member.id, "via": "bank", "group_id": group.id }),
                )
                .await?;
                super::ledger::on_payment_sent(cx, &member, bill, paid_on).await?;
            }
            Status::Returned if bill.state == State::Paid => {
                store::reopen_returned_bill(&mut cx.tx, bill.id).await?;
                super::ledger::on_payment_returned(cx, bill.id).await?;
                cx.emit(
                    "bill.payment_returned",
                    bill.id,
                    json!({ "bill_id": bill.id, "payment_id": member.id, "failure": member.failure,
                            "group_id": group.id }),
                )
                .await?;
            }
            s if s.did_not_pay() && bill.state == State::Open => {
                store::unrelease_bill(&mut cx.tx, bill.id).await?;
                cx.emit(
                    "bill.payment_failed",
                    bill.id,
                    json!({ "bill_id": bill.id, "payment_id": member.id, "status": after,
                            "failure": member.failure,
                            "next": "the bill waits for release again", "group_id": group.id }),
                )
                .await?;
            }
            _ => {}
        }
    }
    if matches!(observed.status, Status::Sent) {
        // One remittance for the whole payment, when it settles.
        let lines: Vec<(Bill, payvy_domain::Cents)> = members
            .iter()
            .map(|(row, bill)| (bill.clone(), row.amount_cents))
            .collect();
        super::remittances::enqueue_group(cx, &updated, &lines).await?;
    }
    Ok(updated)
}

/// The group's members with their bills, in member (bill id) order.
async fn group_members_with_bills(
    cx: &mut Cx<'_>,
    group_id: Uuid,
) -> Result<Vec<(PaymentRow, Bill)>, CommandError> {
    let mut out = Vec::new();
    for row in store::payment_group_members(&mut cx.tx, group_id).await? {
        let bill = store::get_bill(&mut cx.tx, row.bill_id)
            .await?
            .ok_or(CommandError::NotFound("bill"))?;
        out.push((row, bill));
    }
    Ok(out)
}

/// Asks the bank where a payment it already has stands. A request the bank
/// closed (cancelled, rejected) with no transaction under its id is not
/// yet proof that nothing was paid: the money can go out as a transaction
/// that doesn't name the request. So before that answer is believed, the
/// account is searched for the one transaction carrying this payment's
/// note, recipient and amount; if it is there, it is the answer.
async fn observe(
    cx: &mut Cx<'_>,
    c: &store::BankConnection,
    row: &PaymentRow,
    bill: &Bill,
) -> Result<Result<Observed, BankError>, CommandError> {
    const WHAT: Capability = Capability::PaymentStatus;
    match provider::require(c, WHAT)? {
        Provider::Mercury => {
            let client = bank::mercury(cx, c, WHAT)?;
            observe_mercury(&client, cx, c, row, bill).await
        }
        Provider::Airwallex => {
            let payee = store::get_payee(&mut cx.tx, row.payee_id).await?;
            super::airwallex::observe(cx, c, payee.as_ref(), &attempt(row, bill)).await
        }
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => Err(p.unsupported(WHAT)),
    }
}

async fn observe_mercury(
    client: &Mercury,
    cx: &mut Cx<'_>,
    c: &store::BankConnection,
    row: &PaymentRow,
    bill: &Bill,
) -> Result<Result<Observed, BankError>, CommandError> {
    let seen = client
        .status(
            &c.account_id,
            row.transaction_id.as_deref(),
            row.request_id.as_deref(),
        )
        .await;
    let closed_request =
        matches!(&seen, Ok(o) if o.status.did_not_pay() && o.transaction_id.is_none());
    if !closed_request {
        return Ok(seen);
    }
    let Some(payee) = store::get_payee(&mut cx.tx, row.payee_id).await? else {
        return Ok(seen);
    };
    Ok(
        match client
            .find_noted(
                &c.account_id,
                &note(bill),
                &payee.recipient_id,
                row.amount_cents,
            )
            .await
        {
            Ok(Some(mut made)) => {
                made.request_id = made.request_id.or(row.request_id.clone());
                Ok(made)
            }
            Ok(None) => seen,
            Err(e) => Err(e),
        },
    )
}

/// One payment as an Airwallex transfer: its attempt key is the
/// transfer's `request_id`.
fn attempt<'a>(row: &'a PaymentRow, bill: &Bill) -> super::airwallex::Attempt<'a> {
    super::airwallex::Attempt {
        payment: Some(row.id),
        group: None,
        key: &row.idempotency_key,
        amount_cents: row.amount_cents,
        reference: note(bill),
        created_at: row.created_at,
        status: &row.status,
        transaction_id: row.transaction_id.as_deref(),
    }
}

fn group_attempt(group: &store::PaymentGroup) -> super::airwallex::Attempt<'_> {
    super::airwallex::Attempt {
        payment: None,
        group: Some(group.id),
        key: &group.idempotency_key,
        amount_cents: group.amount_cents,
        reference: group_note(group),
        created_at: group.created_at,
        status: &group.status,
        transaction_id: group.transaction_id.as_deref(),
    }
}

async fn send(
    cx: &mut Cx<'_>,
    c: &store::BankConnection,
    payee: &Payee,
    row: &PaymentRow,
    bill: &Bill,
) -> Result<Result<Observed, BankError>, CommandError> {
    const WHAT: Capability = Capability::Pay;
    match provider::require(c, WHAT)? {
        Provider::Mercury => {
            let client = bank::mercury(cx, c, WHAT)?;
            send_mercury(&client, c, payee, row, bill).await
        }
        Provider::Airwallex => super::airwallex::send(cx, c, payee, &attempt(row, bill)).await,
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => Err(p.unsupported(WHAT)),
    }
}

async fn send_mercury(
    client: &Mercury,
    c: &store::BankConnection,
    payee: &Payee,
    row: &PaymentRow,
    bill: &Bill,
) -> Result<Result<Observed, BankError>, CommandError> {
    let method = Method::parse(&payee.method)
        .ok_or_else(|| anyhow::anyhow!("payee {} has unknown method {}", payee.id, payee.method))?;
    let mode = Mode::parse(&c.mode)
        .ok_or_else(|| anyhow::anyhow!("connection {} has unknown mode {}", c.id, c.mode))?;
    Ok(client
        .pay(
            mode,
            &Payment {
                account_id: &c.account_id,
                recipient_id: &payee.recipient_id,
                amount_cents: row.amount_cents,
                method,
                idempotency_key: &row.idempotency_key,
                note: &note(bill),
                memo: &format!("Invoice {}", bill.invoice_number),
            },
        )
        .await)
}

/// Records the bank's answer on the payment and moves the bill to match.
async fn apply(
    cx: &mut Cx<'_>,
    row: PaymentRow,
    bill: &Bill,
    outcome: Result<Observed, BankError>,
) -> Result<PaymentRow, CommandError> {
    let observed = match outcome {
        Ok(o) => o,
        // Nothing was created: a definite failure.
        Err(BankError::Refused(m) | BankError::Unauthorized(m)) => Observed {
            status: Status::Failed,
            transaction_id: None,
            request_id: None,
            failure: Some(m),
            link: None,
        },
        // No clear answer: unchanged, asked again later under the same key.
        Err(BankError::Unclear(m)) => {
            tracing::warn!(payment = %row.id, "bank unclear: {m}");
            store::touch_payment(&mut cx.tx, row.id, cx.now).await?;
            return store::get_payment(&mut cx.tx, row.id)
                .await?
                .ok_or(CommandError::NotFound("payment"));
        }
    };
    let before = row.status.clone();
    let after = observed.status.as_str();
    let updated = store::update_payment(
        &mut cx.tx,
        row.id,
        &PaymentUpdate {
            status: after,
            request_id: observed.request_id.as_deref(),
            transaction_id: observed.transaction_id.as_deref(),
            failure: observed.failure.as_deref(),
            link: observed.link.as_deref(),
        },
        cx.now,
    )
    .await?;
    if before == "sent" && after != "sent" {
        // The vendor may already have been told this was paid: record it
        // on the remittance, and send nothing more.
        store::mark_remittance_payment_later(
            &mut cx.tx,
            row.id,
            if after == "returned" {
                "returned"
            } else {
                "failed"
            },
        )
        .await?;
    }
    if before == after {
        // A reference can arrive without a status change; the ledger
        // still wants it.
        super::ledger::on_bank_reference(cx, &updated).await?;
        return Ok(updated);
    }
    cx.emit(
        &format!("payment.{after}"),
        bill.id,
        json!({ "payment_id": row.id, "bill_id": bill.id, "from": before, "to": after,
                "transaction_id": updated.transaction_id, "failure": updated.failure }),
    )
    .await?;
    match observed.status {
        Status::Sent if bill.state == State::Open => {
            let paid_on = cx.today();
            store::mark_paid(
                &mut cx.tx,
                bill.id,
                paid_on,
                &updated.method,
                updated.transaction_id.as_deref(),
            )
            .await?;
            // What the bank sent, from the payment itself.
            let amounts = super::bills::payable(cx, bill.id, bill.amount_cents).await?;
            cx.emit(
                "bill.paid",
                bill.id,
                json!({ "bill_id": bill.id, "amount_cents": updated.amount_cents,
                        "invoiced_cents": bill.amount_cents,
                        "disputed_cents": amounts.disputed_cents,
                        "credited_cents": amounts.credited_cents,
                        "paid_on": paid_on,
                        "method": updated.method, "reference": updated.transaction_id,
                        "payment_id": row.id, "via": "bank" }),
            )
            .await?;
            // The ledger follows the money: post (at payment, the bill
            // first) and then the bank reference. Recorded failures
            // never touch the bank facts above.
            super::ledger::on_payment_sent(cx, &updated, bill, paid_on).await?;
            let suppressed = store::payment_remittance_suppression(&mut cx.tx, row.id).await?;
            super::remittances::enqueue(
                cx,
                bill,
                "bank",
                row.id,
                Some(row.id),
                Some(&format!("Invoice {}", bill.invoice_number)),
                suppressed.as_deref(),
            )
            .await?;
        }
        Status::Returned if bill.state == State::Paid => {
            store::reopen_returned_bill(&mut cx.tx, bill.id).await?;
            super::ledger::on_payment_returned(cx, bill.id).await?;
            cx.emit(
                "bill.payment_returned",
                bill.id,
                json!({ "bill_id": bill.id, "payment_id": row.id, "failure": updated.failure }),
            )
            .await?;
        }
        s if s.did_not_pay() && bill.state == State::Open => {
            store::unrelease_bill(&mut cx.tx, bill.id).await?;
            cx.emit(
                "bill.payment_failed",
                bill.id,
                json!({ "bill_id": bill.id, "payment_id": row.id, "status": after,
                        "failure": updated.failure,
                        "next": "the bill waits for release again" }),
            )
            .await?;
        }
        _ => {}
    }
    Ok(updated)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refresh {
    payment_id: Uuid,
}

/// Asks the bank where a payment stands and records it. The payment checker
/// runs this for every open payment; anyone may run it to check now.
pub async fn refresh(cx: &mut Cx<'_>, input: Refresh) -> Result<Value, CommandError> {
    // A grouped payment locks its group before any member row.
    if let Some(group_id) = store::payment_group_id(&mut cx.tx, input.payment_id).await? {
        return refresh_group(cx, group_id, input.payment_id).await;
    }
    let row = store::get_payment(&mut cx.tx, input.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    if row.nacha_batch_id.is_some() {
        return Err(CommandError::Conflict(
            "NACHA batch payments have no bank API; mark the batch paid or record a return instead"
                .into(),
        ));
    }
    let bill = store::get_bill(&mut cx.tx, row.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if !is_live(&row.status) || cx.preview {
        return Ok(json!({ "payment": row, "changed": false }));
    }
    let c = store::get_connection(&mut cx.tx, row.connection_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("payment {} has no connection", row.id))?;
    provider::require(&c, Capability::PaymentStatus)?;
    let before = row.status.clone();
    let outcome = if row.status == "submitting" {
        let payee = store::get_payee(&mut cx.tx, row.payee_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("payment {} has no payee", row.id))?;
        send(cx, &c, &payee, &row, &bill).await?
    } else {
        // The payment exists at the bank. A lookup the bank refuses is not a
        // payment that failed: `apply` reads a refusal as "nothing was
        // created", which is true only of a submission, and would reopen a
        // bill whose money is on its way.
        observe(cx, &c, &row, &bill).await?.map_err(|e| match e {
            BankError::Refused(m) | BankError::Unauthorized(m) => BankError::Unclear(m),
            unclear => unclear,
        })
    };
    let updated = apply(cx, row, &bill, outcome).await?;
    let changed = updated.status != before;
    Ok(json!({ "payment": updated, "changed": changed }))
}

/// Refresh the group a member belongs to: the bank is asked once, and
/// the answer is applied to the group and all members together.
async fn refresh_group(
    cx: &mut Cx<'_>,
    group_id: Uuid,
    member_id: Uuid,
) -> Result<Value, CommandError> {
    let group = store::get_payment_group(&mut cx.tx, group_id)
        .await?
        .ok_or(CommandError::NotFound("payment group"))?;
    let members = group_members_with_bills(cx, group_id).await?;
    let member = members
        .iter()
        .find(|(r, _)| r.id == member_id)
        .map(|(r, _)| r.clone())
        .ok_or(CommandError::NotFound("payment"))?;
    if !is_live(&group.status) || cx.preview {
        return Ok(json!({ "payment": member, "group": group, "changed": false }));
    }
    let c = store::get_connection(&mut cx.tx, group.connection_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("payment group {} has no connection", group.id))?;
    let before = group.status.clone();
    let outcome = if group.status == "submitting" {
        let payee = store::get_payee(&mut cx.tx, group.payee_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("payment group {} has no payee", group.id))?;
        let bills: Vec<Bill> = members.iter().map(|(_, b)| b.clone()).collect();
        send_group(cx, &c, &payee, &group, &bills).await?
    } else {
        observe_group(cx, &c, &group).await?.map_err(|e| match e {
            BankError::Refused(m) | BankError::Unauthorized(m) => BankError::Unclear(m),
            unclear => unclear,
        })
    };
    let updated = apply_group(cx, group, members, outcome).await?;
    let fresh_member = store::get_payment(&mut cx.tx, member_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    Ok(json!({ "payment": fresh_member, "group": updated,
                "changed": updated.status != before }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recheck {
    payment_id: Uuid,
}

/// A person asks the bank again about a payment recorded as not having
/// gone. Payvy never looks at such a payment again on its own, so a record
/// that was wrong (a lookup the bank refused, a status the bank later
/// changed) stays wrong until someone asks. Only the bank's answer changes
/// anything, and only away from "did not pay".
pub async fn recheck(cx: &mut Cx<'_>, input: Recheck) -> Result<Value, CommandError> {
    // A grouped payment locks its group before any member row.
    if let Some(group_id) = store::payment_group_id(&mut cx.tx, input.payment_id).await? {
        return recheck_group(cx, group_id, input.payment_id).await;
    }
    let row = store::get_payment(&mut cx.tx, input.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    if row.nacha_batch_id.is_some() {
        return Err(CommandError::Conflict(
            "NACHA batch payments have no bank API to recheck".into(),
        ));
    }
    let bill = store::get_bill(&mut cx.tx, row.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if !matches!(row.status.as_str(), "failed" | "cancelled" | "rejected") {
        return Err(CommandError::Conflict(format!(
            "this payment is {}; only one recorded as failed, cancelled or rejected is checked again",
            row.status
        )));
    }
    if row.request_id.is_none() && row.transaction_id.is_none() {
        return Err(CommandError::Conflict(
            "the bank never created this payment, so there is nothing to check; release the bill to pay it"
                .into(),
        ));
    }
    if cx.preview {
        return Ok(json!({ "payment": row, "changed": false }));
    }
    let c = store::get_connection(&mut cx.tx, row.connection_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("payment {} has no connection", row.id))?;
    let observed = observe(cx, &c, &row, &bill).await?.map_err(|e| {
            let (BankError::Unauthorized(m) | BankError::Refused(m) | BankError::Unclear(m)) = e;
            CommandError::Conflict(format!(
                "the bank didn't answer the lookup, so nothing changed; the bank token may not be allowed to read this payment ({})",
            payvy_pay::redact_numbers(&m)
        ))
    })?;
    if observed.status.did_not_pay() {
        return Err(CommandError::Conflict(format!(
            "the bank still reports this payment as {}; nothing changed",
            observed.status.as_str()
        )));
    }
    // One live payment per bill. A second one the bank also reports as
    // going or gone is for a person to sort out in the bank.
    let others = store::bill_payments(&mut cx.tx, bill.id).await?;
    if let Some(live) = others.iter().find(|p| p.id != row.id && is_live(&p.status)) {
        return Err(CommandError::Conflict(format!(
            "the bank reports this payment as {}, and another payment for this bill ({}) is {}: the bill may have been paid twice; check both in the bank. Nothing changed",
            observed.status.as_str(),
            live.id,
            live.status
        )));
    }
    let before = row.status.clone();
    let updated = apply(cx, row, &bill, Ok(observed)).await?;
    Ok(json!({ "payment": updated, "changed": updated.status != before, "was": before }))
}

/// Recheck the group a member belongs to, as `recheck` does for one
/// payment: only away from "did not pay", and nothing changes while any
/// member bill has another live payment.
async fn recheck_group(
    cx: &mut Cx<'_>,
    group_id: Uuid,
    member_id: Uuid,
) -> Result<Value, CommandError> {
    let group = store::get_payment_group(&mut cx.tx, group_id)
        .await?
        .ok_or(CommandError::NotFound("payment group"))?;
    if !matches!(group.status.as_str(), "failed" | "cancelled" | "rejected") {
        return Err(CommandError::Conflict(format!(
            "this payment is {}; only one recorded as failed, cancelled or rejected is checked again",
            group.status
        )));
    }
    if group.request_id.is_none() && group.transaction_id.is_none() {
        return Err(CommandError::Conflict(
            "the bank never created this payment, so there is nothing to check; release the bills to pay them"
                .into(),
        ));
    }
    if cx.preview {
        let members = group_members_with_bills(cx, group_id).await?;
        let member = members
            .iter()
            .find(|(r, _)| r.id == member_id)
            .map(|(r, _)| r.clone())
            .ok_or(CommandError::NotFound("payment"))?;
        return Ok(json!({ "payment": member, "group": group, "changed": false }));
    }
    let c = store::get_connection(&mut cx.tx, group.connection_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("payment group {} has no connection", group.id))?;
    let observed = observe_group(cx, &c, &group).await?.map_err(|e| {
            let (BankError::Unauthorized(m) | BankError::Refused(m) | BankError::Unclear(m)) = e;
            CommandError::Conflict(format!(
                "the bank didn't answer the lookup, so nothing changed; the bank token may not be allowed to read this payment ({})",
            payvy_pay::redact_numbers(&m)
        ))
    })?;
    if observed.status.did_not_pay() {
        return Err(CommandError::Conflict(format!(
            "the bank still reports this payment as {}; nothing changed",
            observed.status.as_str()
        )));
    }
    let members = group_members_with_bills(cx, group_id).await?;
    for (_, bill) in &members {
        let others = store::bill_payments(&mut cx.tx, bill.id).await?;
        if let Some(live) = others
            .iter()
            .find(|p| p.group_id != Some(group_id) && is_live(&p.status))
        {
            return Err(CommandError::Conflict(format!(
                "the bank reports this payment as {}, and another payment for bill {} ({}) is {}: the bill may have been paid twice; check both in the bank. Nothing changed",
                observed.status.as_str(),
                bill.invoice_number,
                live.id,
                live.status
            )));
        }
    }
    let before = group.status.clone();
    let updated = apply_group(cx, group, members, Ok(observed)).await?;
    let fresh_member = store::get_payment(&mut cx.tx, member_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    Ok(json!({ "payment": fresh_member, "group": updated,
                "changed": updated.status != before, "was": before }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    #[serde(default)]
    open: bool,
    limit: Option<i64>,
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(100).clamp(1, 500);
    let rows = store::list_payments(&mut cx.tx, input.open, limit).await?;
    // A grouped payment shows once, for its total, with its bills.
    let mut out: Vec<Value> = Vec::new();
    let mut seen_groups: Vec<Uuid> = Vec::new();
    for row in &rows {
        match row.group_id {
            None => out.push(json!(row)),
            Some(group_id) => {
                if seen_groups.contains(&group_id) {
                    continue;
                }
                seen_groups.push(group_id);
                let group = store::read_payment_group(&mut cx.tx, group_id).await?;
                let members = store::payment_group_members(&mut cx.tx, group_id).await?;
                let mut value = json!(row);
                if let Some(group) = &group {
                    value["amount_cents"] = json!(group.amount_cents);
                    value["status"] = json!(group.status);
                }
                value["bills"] = json!(members.iter().map(|m| m.bill_id).collect::<Vec<_>>());
                out.push(value);
            }
        }
    }
    Ok(json!({ "payments": out }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_submission_refuses_an_applied_credit() {
        let amounts = store::payables::Payable {
            credited_cents: 200,
            payable_cents: 800,
            credit_number: Some("CM-17".into()),
            ..store::payables::Payable::invoiced(1000)
        };
        assert!(matches!(check_automatic_adjustments(&amounts),
            Err(CommandError::Conflict(reason)) if reason == super::super::bills::credit_release_reason("CM-17")));
    }
}
