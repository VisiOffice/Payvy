//! Payments: what Payvy asked the bank to do for a bill, and what the bank
//! did. A payment is sent once, under an idempotency key the bank honours,
//! so an unclear answer is resolved by asking again with the same key. The
//! bank's answer moves the bill: sent marks it paid; failed, cancelled or
//! rejected takes back the release so a person can look; an ACH return
//! reopens a paid bill.

use payvy_domain::bills::State;
use payvy_domain::workflow::AutoPayLimit;
use payvy_pay::{BankError, Method, Mode, Observed, Payment, Status};
use payvy_store::{self as store, Bill, NewPayment, Payee, PaymentRow, PaymentUpdate};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, bank};

/// Going or gone: at most one per bill.
pub(super) fn is_live(status: &str) -> bool {
    matches!(
        status,
        "submitting" | "awaiting_bank_approval" | "pending" | "sent"
    )
}

/// Still waiting on the bank.
pub(super) fn is_open(status: &str) -> bool {
    matches!(status, "submitting" | "awaiting_bank_approval" | "pending")
}

/// The plan for what will actually be sent: the payable amount.
pub(super) fn plan_for(
    c: &store::BankConnection,
    p: &Payee,
    payable_cents: payvy_domain::Cents,
) -> Value {
    json!({
        "bank": c.provider, "from_account": c.account_name, "mode": c.mode,
        "to": p.recipient_name, "destination": p.destination, "method": p.method,
        "amount_cents": payable_cents,
        "then": if c.mode == "request" {
            "waits in Mercury until a Mercury admin approves it"
        } else {
            "sent at once"
        },
    })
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
    let (company, vendor) =
        store::auto_pay_limits_for_payment(&mut cx.tx, cx.org, bill.vendor_id).await?;
    let limit = AutoPayLimit::effective(company, vendor);
    let (_, payable) = super::bills::payable(cx, bill).await?;
    if !limit.allows(payable) {
        return Err(CommandError::Conflict(format!(
            "{}: a person releases this bill; it isn't paid automatically",
            limit.reason()
        )));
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
    // The last word before the bank is asked: an automatic payment never
    // goes over the limit in force at this moment.
    if authority == Authority::Workflow {
        // A disputed bill is released by a person, never automatically:
        // second check here, under submit's own locks, whatever the
        // evaluated status said a moment ago.
        if super::bills::dispute_reason(cx, bill).await?.is_some() {
            return Err(CommandError::Conflict(
                "part of this bill is disputed: a person releases it; it isn't paid automatically"
                    .into(),
            ));
        }
        within_auto_pay_limit(cx, bill).await?;
    }
    // What is sent is the payable amount, re-read here.
    let (_, payable_cents) = super::bills::payable(cx, bill).await?;
    // Check under the advisory lock that no live outside-payment declaration
    // concerns this bill, so a concurrent po.declare_paid cannot race past.
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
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
        json!({ "payment_id": row.id, "bill_id": bill.id, "amount_cents": row.amount_cents,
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
    let client = bank::mercury(cx, c)?;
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

async fn send(
    cx: &Cx<'_>,
    c: &store::BankConnection,
    payee: &Payee,
    row: &PaymentRow,
    bill: &Bill,
) -> Result<Result<Observed, BankError>, CommandError> {
    let client = bank::mercury(cx, c)?;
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
            let paid_on = cx.now.date_naive();
            store::mark_paid(
                &mut cx.tx,
                bill.id,
                paid_on,
                &updated.method,
                updated.transaction_id.as_deref(),
            )
            .await?;
            // What the bank sent, from the payment itself.
            cx.emit(
                "bill.paid",
                bill.id,
                json!({ "bill_id": bill.id, "amount_cents": updated.amount_cents,
                        "invoiced_cents": bill.amount_cents,
                        "disputed_cents": bill.amount_cents - updated.amount_cents,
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
    let row = store::get_payment(&mut cx.tx, input.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    let bill = store::get_bill(&mut cx.tx, row.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if !is_live(&row.status) || cx.preview {
        return Ok(json!({ "payment": row, "changed": false }));
    }
    let c = store::get_connection(&mut cx.tx, row.connection_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("payment {} has no connection", row.id))?;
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
    let row = store::get_payment(&mut cx.tx, input.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    #[serde(default)]
    open: bool,
    limit: Option<i64>,
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(100).clamp(1, 500);
    Ok(json!({ "payments": store::list_payments(&mut cx.tx, input.open, limit).await? }))
}
